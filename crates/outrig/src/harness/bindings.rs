//! A session's bindings: gathered from its configuration and its owner, approved where a
//! repository declared them, installed, started before the interpreter, described to it and to
//! the agent, and stopped at shutdown (`plan/phase/0003-python/hosted-objects.md`).
//!
//! One process on the host holds every binding of a session, which `python::supervisor` starts
//! and stops. Its order -- the global config's, then the repository's, then the owner's, by name
//! within each -- is the order the agent is told of them in, the order their factories are
//! called in, and the order their package directories go on `sys.path`, which decides which
//! version of a shared package wins. Native installs stay on the host; default pure installs
//! also go on the container interpreter's path.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::approval::{self, Approver, Store};
use super::event::Payload;
use super::report::{BindingStop, HostedCall};
use crate::config::{Binding, Config};
use crate::error::{OutrigError, Result};
use crate::events::Events;
use crate::python::host::Interpreter;
use crate::python::hosted::Relay;
use crate::python::install::{self, Install};
use crate::python::payload::{self, BINDINGS_MOUNT};
use crate::python::supervisor::{self, Factory, STOP_GRACE, Spec};

/// What [`SessionBuilder::bind`](super::SessionBuilder::bind) takes: a binding, as a
/// `[bindings.<name>]` entry holds one.
#[derive(Debug, Clone)]
pub struct BindingSpec {
    binding: Binding,
}

impl BindingSpec {
    /// `binding`, held by the session's bindings process with the environment that process has
    /// (see [`SessionBuilder::bindings_env`](super::SessionBuilder::bindings_env)).
    pub fn new(binding: Binding) -> Self {
        Self { binding }
    }
}

impl From<Binding> for BindingSpec {
    fn from(binding: Binding) -> Self {
        Self::new(binding)
    }
}

/// A binding the session is to start, in the session's order.
#[derive(Debug, Clone)]
pub(crate) struct Declared {
    pub(crate) name: String,
    pub(crate) spec: BindingSpec,
}

/// The bindings `config` declares and the owner gave, in the session's order: the global
/// config's and those built in code, then the repository's, then the owner's, by name within
/// each. Each is held to the config's rules, and a name the owner gives twice, or that the config
/// already declares, is refused rather than either shadowing the other. A repository entry that
/// replaced a global one of the same name is the repository's, and is no collision.
pub(crate) fn gather(config: &Config, given: &[(String, BindingSpec)]) -> Result<Vec<Declared>> {
    let mut bindings = config.bindings.clone();
    bindings.extend(crate::config::plugin_bindings(config)?);
    let (repo, operator): (Vec<_>, Vec<_>) = bindings
        .iter()
        .partition(|(_, binding)| binding.repo_declared());
    let mut declared: Vec<Declared> = operator
        .into_iter()
        .chain(repo)
        .map(|(name, binding)| Declared {
            name: name.clone(),
            spec: BindingSpec::new(binding.clone()),
        })
        .collect();
    let mut owner: Vec<&(String, BindingSpec)> = given.iter().collect();
    owner.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, spec) in owner {
        if let Some(taken) = declared.iter().find(|d| &d.name == name) {
            let by = match taken.spec.binding.declared_in() {
                Some(file) => format!("declared in {}", file.display()),
                None if bindings.contains_key(name) => "declared in the configuration".into(),
                None => "given through `bind` already".into(),
            };
            return Err(OutrigError::Configuration(format!(
                "the binding `{name}` given through `bind` is {by}: a binding's name is a global \
                 in every kernel, so it names one binding"
            )));
        }
        declared.push(Declared {
            name: name.clone(),
            spec: spec.clone(),
        });
    }
    for binding in &declared {
        crate::config::validate_binding(&binding.name, &binding.spec.binding)?;
    }
    Ok(declared)
}

/// Where a session's bindings keep what outlives it: the requirement sets' installs, the
/// variables pip's environment gains for them, and the store of approvals.
#[derive(Debug, Clone)]
pub(crate) struct Places {
    pub(crate) packages_root: PathBuf,
    pub(crate) pip_env: Vec<(OsString, OsString)>,
    /// `None` remembers nothing.
    pub(crate) store: Option<Store>,
}

impl Places {
    /// The user's: installs in the cache directory, pip as the user configured it, and
    /// approvals in the state directory.
    pub(crate) fn user() -> Result<Self> {
        Ok(Self {
            packages_root: install::bindings_dir()?,
            pip_env: Vec::new(),
            store: Store::user(),
        })
    }
}

/// What starting a session's bindings needs from outside.
pub(crate) struct Setup<'a> {
    /// What the session runs on, for the variables an inherited environment loses.
    pub(crate) config: &'a Config,
    /// What every relative `{ path }` resolves against.
    pub(crate) repo_root: &'a Path,
    /// Where the bindings process starts: the workspace's host directory.
    pub(crate) cwd: &'a Path,
    /// Exactly the bindings process's environment, as the owner gave it; `None` inherits the
    /// owner's, less the config's secrets.
    pub(crate) env: Option<&'a [(OsString, OsString)]>,
    pub(crate) approver: Option<Arc<dyn Approver>>,
    pub(crate) places: Places,
    pub(crate) events: &'a Events,
}

/// `declared`, less each binding a repository declared that is not approved. One whose exact
/// declaration was approved before in this repository is kept without asking; any other is put
/// to the approver, on a thread where it may block, and an approval is remembered. A binding that
/// is refused, or that nobody could be asked about, is dropped, and the session says which and
/// why in a `binding.refused` event.
pub(crate) async fn approve(declared: Vec<Declared>, setup: &Setup<'_>) -> Vec<Declared> {
    let store = setup.places.store.as_ref();
    let mut kept = Vec::with_capacity(declared.len());
    for binding in declared {
        if !binding.spec.binding.repo_declared() {
            kept.push(binding);
            continue;
        }
        let asked = approval::request(&binding.name, &binding.spec.binding, setup.repo_root);
        let reason = match approval::ask(&asked, store, setup.approver.as_ref()).await {
            Ok(()) => {
                kept.push(binding);
                continue;
            }
            Err(reason) => reason,
        };
        let reason = format!(
            "{reason}; approve it in a session started at a terminal, or move \
             [bindings.{}] to the global config",
            binding.name
        );
        tracing::warn!(target: "outrig::harness", "the binding `{}` does not start: {reason}", binding.name);
        setup.events.emit(Payload::BindingRefused {
            binding: binding.name.clone(),
            declared_in: asked.request.declared_in,
            reason,
        });
    }
    kept
}

/// The packages in declaration order and the checked interpreter that installed them.
pub(crate) struct Installed {
    python: crate::python::host_python::Python,
    packages: Vec<PathBuf>,
}

/// Select and check the interpreter once, then install distinct requirement sets concurrently.
pub(crate) async fn install(declared: &[Declared], setup: &Setup<'_>) -> Result<Installed> {
    let python = crate::python::host_python::select(setup.config.host.python(), setup.cwd).await?;
    let root = &setup.places.packages_root;
    tokio::fs::create_dir_all(root)
        .await
        .map_err(|e| OutrigError::Configuration(format!("create {}: {e}", root.display())))?;
    let installs = declared.iter().map(|binding| async {
        install::install(
            root,
            Install {
                native: python.native.as_deref(),
                python: &python.path,
                requires: &binding.spec.binding.requires,
                env: &setup.places.pip_env,
            },
        )
        .await
        .map_err(|e| {
            OutrigError::Configuration(format!(
                "the packages of the binding `{}` could not be installed: {e}",
                binding.name
            ))
        })
    });
    // Two bindings with one set wait on its lock, and the second finds the first's install.
    let packages = futures_util::future::try_join_all(installs).await?;
    Ok(Installed { python, packages })
}

/// What the process holding `declared` is told of it: its factory, called with every `{ path }`
/// in its arguments made an absolute host path against `repo_root`.
pub(crate) fn lower(declared: &Declared, repo_root: &Path) -> Result<Factory> {
    let binding = &declared.spec.binding;
    let (args, kwargs) = binding.arguments(repo_root).map_err(|e| {
        OutrigError::Configuration(format!("the binding `{}`'s arguments: {e}", declared.name))
    })?;
    Ok(Factory {
        name: declared.name.clone(),
        factory: binding.factory.clone(),
        args,
        kwargs,
        serialize: binding.serialize,
    })
}

/// The owner's environment less every variable `config` names through `${VAR}`, or `None` --
/// inherit it whole -- when it names none.
fn inherited_env(config: &Config) -> Option<Vec<(OsString, OsString)>> {
    let secrets: BTreeSet<OsString> = config.env_refs().into_iter().map(OsString::from).collect();
    (!secrets.is_empty()).then(|| {
        std::env::vars_os()
            .filter(|(name, _)| !secrets.contains(name))
            .collect()
    })
}

/// Start the process holding `declared`, whose packages are in `packages`, and wait for every
/// factory to return, in order. A factory that raises fails the start, naming the binding and
/// what it raised, and nothing of the process is left running.
pub(crate) async fn start(
    declared: Vec<Declared>,
    installed: Installed,
    setup: &Setup<'_>,
) -> Result<Bindings> {
    if declared.is_empty() {
        return Ok(Bindings::default());
    }
    let Installed { python, packages } = installed;
    let factories = declared
        .iter()
        .map(|declared| lower(declared, setup.repo_root))
        .collect::<Result<Vec<_>>>()?;
    let mut bindings = Bindings {
        packages: declared
            .iter()
            .zip(packages)
            .map(|(declared, dir)| (!declared.spec.binding.requires.is_empty()).then_some(dir))
            .collect(),
        declared,
        host_only: python.native.is_some(),
        ..Bindings::default()
    };
    let rpyc_dir = payload::rpyc_dir().await?;
    let inherited = inherited_env(setup.config);
    let process = supervisor::start(Spec {
        python: &python.path,
        rpyc_dir: &rpyc_dir,
        paths: bindings.host_package_dirs(),
        bindings: factories,
        cwd: Some(setup.cwd),
        env: setup.env.or(inherited.as_deref()),
        #[cfg(test)]
        probe: None,
    })
    .await?;
    bindings.process = Some(process);
    bindings.rpyc_dir = Some(rpyc_dir);
    Ok(bindings)
}

/// How long the shutdown waits, once the bindings process is stopped, for the relay to handle the
/// last lines it wrote: what accounts for each request it was running.
const FINISH_WAIT: Duration = Duration::from_secs(5);

/// A session's bindings, in the session's order, and the process holding them.
#[derive(Debug, Default)]
pub(crate) struct Bindings {
    declared: Vec<Declared>,
    /// Native installs are host-only, even when their wheels happen to be pure.
    host_only: bool,
    /// Each binding's package directory on the host, or `None` when it requires nothing.
    packages: Vec<Option<PathBuf>>,
    /// The vendored RPyC's directory on the host, which the interpreter imports too.
    rpyc_dir: Option<PathBuf>,
    /// `None` once stopped, and for a session with no binding.
    process: Option<supervisor::Process>,
    /// What carries the interpreter's hosted calls to the process, once connected.
    relay: Option<Relay>,
    /// Whether a host program may inject live objects into the session.
    injectable: bool,
    /// What carries the interpreter's hosted calls to the live objects, once connected.
    live: Option<Relay>,
}

/// What the agent is told of one binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Brief {
    pub(crate) name: String,
    pub(crate) description: String,
    /// The qualified name of the type of the object its factory returned.
    pub(crate) type_name: String,
    pub(crate) serialize: bool,
}

impl Bindings {
    pub(crate) fn is_empty(&self) -> bool {
        self.declared.is_empty()
    }

    /// What the agent is told of each binding, in order.
    pub(crate) fn briefs(&self) -> Vec<Brief> {
        self.declared
            .iter()
            .map(|declared| {
                let detail = self
                    .process
                    .as_ref()
                    .map_or("", |p| p.description(&declared.name));
                let mut description = declared.spec.binding.description.clone();
                if !detail.is_empty() {
                    description.push('\n');
                    description.push_str(detail);
                }
                if self.host_only {
                    description.push_str(
                        "\nThis binding uses the operator's host Python. Its packages are not \
                        mounted in the container, even if pure Python. Use help() on proxies; \
                        do not rely on importing its classes for isinstance or except. Catch \
                        unavailable library exceptions with rpyc.core.vinegar.GenericException \
                        (or Exception); built-in exceptions retain their built-in types.",
                    );
                }
                Brief {
                    name: declared.name.clone(),
                    description,
                    type_name: self
                        .process
                        .as_ref()
                        .map_or("", |process| process.type_name(&declared.name))
                        .to_string(),
                    serialize: declared.spec.binding.serialize,
                }
            })
            .collect()
    }

    /// Package directories safe to mount and import in the static container interpreter.
    /// Native installs are never exported, including sets consisting only of pure wheels.
    pub(crate) fn package_dirs(&self) -> Vec<&Path> {
        if self.host_only {
            Vec::new()
        } else {
            self.host_package_dirs()
        }
    }

    fn host_package_dirs(&self) -> Vec<&Path> {
        let mut dirs: Vec<&Path> = Vec::new();
        for dir in self.packages.iter().filter_map(Option::as_deref) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// The vendored RPyC's directory on the host, when there are bindings, or there may be.
    pub(crate) fn rpyc_dir(&self) -> Option<&Path> {
        self.rpyc_dir.as_deref()
    }

    /// Let a host program inject live objects into the session, which the interpreter reaches
    /// through RPyC: none can be, in a build that carries no RPyC.
    pub(crate) async fn allow_live(&mut self) {
        if self.rpyc_dir.is_none() {
            self.rpyc_dir = payload::rpyc_dir().await.ok();
        }
        self.injectable = self.rpyc_dir.is_some();
    }

    /// What carries hosted calls to a host program's live objects, when it may inject any.
    pub(crate) fn live(&self) -> Option<&Relay> {
        self.live.as_ref()
    }

    /// Carry `interpreter`'s hosted calls to the process from now on, recording them to `events`.
    /// Before [`Bindings::declare`], so the relay is in place before agent code can know a
    /// binding to call.
    pub(crate) fn connect(&mut self, interpreter: &Interpreter, events: &Events) {
        if let Some(process) = &mut self.process {
            let names = self.declared.iter().map(|d| d.name.clone()).collect();
            let relay = Relay::new(interpreter.relay_line(), events.clone(), names);
            relay.attach(process);
            interpreter.attach_relay(relay.clone());
            self.relay = Some(relay);
        }
        if self.injectable {
            let live = match &self.relay {
                Some(relay) => relay.beside(),
                None => Relay::new(interpreter.relay_line(), events.clone(), Vec::new()),
            };
            interpreter.attach_relay(live.clone());
            self.live = Some(live);
        }
    }

    /// Pause every attached relay, each with the sequence its endpoint acknowledges. An empty
    /// live relay is paused too: the owner can inject its first object while the cut is held, and
    /// a call to it must wait for the release like any other.
    pub(crate) fn pause(&self) -> Vec<(Relay, u64)> {
        self.relays()
            .map(|relay| {
                let sequence = relay.pause();
                (relay.clone(), sequence)
            })
            .collect()
    }

    /// Resolves once no hosted request an endpoint was sent is still to end.
    pub(crate) fn drained(&self) -> impl Future<Output = ()> + Send + 'static {
        let drained: Vec<_> = self.relays().map(Relay::drained).collect();
        async move {
            futures_util::future::join_all(drained).await;
        }
    }

    /// Every live object the host program has injected as a binding, even when idle.
    pub(crate) fn live_objects(&self) -> Vec<String> {
        self.live.as_ref().map(Relay::bindings).unwrap_or_default()
    }

    /// Calls currently open at the bindings process and at the host program's live objects.
    pub(crate) fn open_calls(&self) -> Vec<super::HostedInFlight> {
        self.relay
            .iter()
            .flat_map(|relay| relay.open_calls(false))
            .chain(self.live.iter().flat_map(|relay| relay.open_calls(true)))
            .collect()
    }

    /// Unfinished hosted and live-object call receipts, excluding post-pause deferred work.
    pub(crate) fn cut_uncertainty(&self) -> Vec<serde_json::Value> {
        let mut calls: Vec<_> = self
            .relay
            .iter()
            .flat_map(|relay| relay.cut_uncertainty(false))
            .chain(
                self.live
                    .iter()
                    .flat_map(|relay| relay.cut_uncertainty(true)),
            )
            .collect();
        calls.sort_by_key(|call| call["id"].as_u64());
        calls
    }

    /// Each hosted request whose outcome came after admission closed, and that outcome. Read
    /// last: nothing hosted is published after.
    pub(crate) fn report(&self) -> Vec<HostedCall> {
        self.relays().flat_map(Relay::report).collect()
    }

    /// Each call the host program is still running, which the session's terminating leaves it:
    /// sealed `unknown`, and named.
    pub(crate) fn seal_live(&self) -> Vec<String> {
        self.live
            .as_ref()
            .map(Relay::seal_running)
            .unwrap_or_default()
    }

    fn relays(&self) -> impl Iterator<Item = &Relay> {
        self.relay.iter().chain(&self.live)
    }

    /// Tell `interpreter` the bindings, with each package directory as `path` names it where the
    /// interpreter runs: in the container, or as itself for one on the host. Nothing, when there
    /// are none.
    pub(crate) fn declare(&self, interpreter: &Interpreter, path: impl Fn(&Path) -> PathBuf) {
        if self.is_empty() {
            return;
        }
        let paths = self
            .package_dirs()
            .into_iter()
            .map(|dir| path(dir).to_string_lossy().into_owned());
        interpreter.declare_bindings(&crate::python::host::bindings_message(
            &self.briefs(),
            paths,
        ));
    }

    /// Stop the bindings process -- `SIGTERM` to its group, `grace`, `SIGKILL` to the group --
    /// and say how it stopped; `None` when there was none, or it was already stopped.
    pub(crate) async fn stop(&mut self, grace: Duration) -> Option<BindingStop> {
        let process = self.process.take()?;
        if let Some(relay) = &self.relay {
            relay.stopping();
        }
        let stopped = process.stop(grace).await;
        if let Some(relay) = &self.relay {
            // The process's output closes with it, unless a program it started into a session
            // of its own holds the pipe: the relay then takes the process as gone all the same.
            let _ = tokio::time::timeout(FINISH_WAIT, relay.finished()).await;
            relay.abandon();
        }
        Some(BindingStop {
            names: self.declared.iter().map(|d| d.name.clone()).collect(),
            group_empty: stopped.group_empty,
            killed: stopped.killed,
            survivors: stopped.survivors.iter().map(ToString::to_string).collect(),
            exited: self.relay.as_ref().and_then(Relay::exited),
        })
    }

    /// Stop the bindings process of a session that failed to start, warning when its group could
    /// not be proven empty, since no report will.
    pub(crate) async fn stop_after_failed_start(&mut self) {
        if let Some(stopped) = self.stop(STOP_GRACE).await
            && !stopped.group_empty
        {
            tracing::warn!(
                target: "outrig::harness",
                "stopping a session that failed to start: the bindings process's group is not \
                 proven empty: {}",
                stopped.survivors.join(", ")
            );
        }
    }

    /// The bindings process's pid, which is its process group's id.
    pub(crate) fn pid(&self) -> Option<nix::unistd::Pid> {
        self.process.as_ref().map(supervisor::Process::pid)
    }
}

/// Where a package directory on the host appears in the container.
pub(crate) fn container_path(dir: &Path) -> PathBuf {
    Path::new(BINDINGS_MOUNT).join(dir.file_name().expect("an install directory has a name"))
}

#[cfg(test)]
mod plugin_tests {
    use super::*;

    #[test]
    fn plugins_and_bindings_share_name_order_and_collision_checks() {
        let mut config = Config::load_from_str("[plugins.fixture]").unwrap();
        config
            .bindings
            .insert("aaa".into(), Binding::new("m:f", "first"));
        config
            .bindings
            .insert("zzz".into(), Binding::new("m:f", "last"));
        let gathered = gather(&config, &[]).unwrap();
        assert_eq!(
            gathered.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["aaa", "fixture", "zzz"]
        );
        let error = gather(
            &config,
            &[(
                "fixture".into(),
                crate::plugins::binding("fixture").unwrap().into(),
            )],
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("fixture") && error.contains("`bind`"),
            "{error}"
        );
        config
            .bindings
            .insert("fixture".into(), Binding::new("m:f", "duplicate"));
        let error = gather(&config, &[]).unwrap_err().to_string();
        assert!(
            error.contains("[plugins.fixture]") && error.contains("[bindings.fixture]"),
            "{error}"
        );
    }
}
