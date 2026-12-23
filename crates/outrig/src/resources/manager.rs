//! Serialized controller. Typed entry points carry transport-derived authority.
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use nix::libc;
use tokio::sync::watch;

use super::audit::{Audit, Record, Writer};
use super::daemon::{Bootstrap, Command, MAX_SLOTS, Reply};
use super::health::Probe;
use super::protocol::{BUDGET, Channel};
use super::{
    AdmittedSource, RequesterClass, ResourceSpec, SourceAdmission, SourceCatalog, SourceId,
};
use crate::proc_pin::ProcPin;

/// What a failed mutation can honestly say about its effect. Never automatically replay one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceEffect {
    NotApplied,
    PossiblyApplied,
}

/// A refusal or incomplete operation; `effect` is independent of its diagnostic.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct ResourceFailure {
    pub effect: ResourceEffect,
    pub message: String,
}
fn failure(effect: ResourceEffect, message: impl ToString) -> ResourceFailure {
    ResourceFailure {
        effect,
        message: message.to_string(),
    }
}

/// Success is returned only after a durable outcome, and after invalidation for a removal.
#[derive(Clone, Debug)]
pub struct ResourceChange {
    /// False only for an authorized removal of an already-revoked grant.
    pub changed: bool,
    pub source_id: SourceId,
    pub revision: u64,
}

/// Explicit trusted host programs. Neither path is discovered from an agent's cwd or PATH.
#[derive(Clone, Debug)]
pub struct ResourceLauncher {
    executable: PathBuf,
    podman: PathBuf,
}
impl ResourceLauncher {
    pub fn new(executable: PathBuf, podman: PathBuf) -> io::Result<Self> {
        if !executable.is_absolute() || !podman.is_absolute() {
            return Err(io::Error::other("resource launcher paths must be absolute"));
        }
        Ok(Self { executable, podman })
    }
}

/// Protected paths must already exist and be the same paths pinned by `SourceAdmission`.
/// The owner creates `mount_dir/<slot>` and journals cleanup ownership before calling `start`.
#[derive(Clone, Debug)]
pub struct ResourceServiceConfig {
    pub session_id: String,
    pub resources: Vec<ResourceSpec>,
    pub session_dir: PathBuf,
    pub log_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub mount_dir: PathBuf,
}

/// Recovery/session integration identity, available BEFORE mount authorization.
#[derive(Clone, Debug)]
pub struct ResourceDaemonIdentity {
    pub nonce: String,
    pub pid: u32,
    pub boot_id: String,
    pub start_time_ticks: u64,
    pub user_namespace: (u64, u64),
    pub mount_namespace: (u64, u64),
    pub mountpoints: Vec<PathBuf>,
}

/// A source view. Agent views omit all host paths, including operator grants.
#[derive(Clone, Debug)]
pub struct ResourceSourceView {
    pub source_id: SourceId,
    pub slot: String,
    pub path: Option<PathBuf>,
    /// None means a lost/invalid reply left the daemon effect unknown.
    pub active: Option<bool>,
}

pub(super) trait Backend: Send {
    fn apply(
        &mut self,
        command: Command,
        source: Option<&AdmittedSource>,
    ) -> Result<u64, ResourceFailure>;
    fn health(&mut self) -> io::Result<()>;
    fn disconnect(&mut self);
    #[cfg(all(test, feature = "e2e"))]
    fn set_test_supervisor(&mut self, _supervisor: File) {
        panic!("not a process backend");
    }
    #[cfg(all(test, feature = "e2e"))]
    fn set_test_budget(&mut self, _budget: Duration) {
        panic!("not a process backend");
    }
}

struct ProcessBackend {
    channel: Channel,
    sequence: u64,
    child: Option<Child>,
    pidfd: OwnedFd,
    supervisor: File,
    probe: Probe,
    budget: Duration,
}
impl ProcessBackend {
    fn signal_stop(&self) -> io::Result<()> {
        self.channel.close();
        // Target the authenticated process, never the wrapper or a reused numerical PID.
        if unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } < 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }
    fn terminate_failed_operation(&self) -> io::Result<()> {
        self.signal_stop()?;
        // A retained failed manager must not leave bootstrap free to resume after cleanup.
        // If kernel I/O prevents exit, say so; a timeout never proves absence of late effects.
        super::protocol::wait(
            self.pidfd.as_raw_fd(),
            libc::POLLIN,
            Instant::now() + Duration::from_secs(1),
        )
    }
}
impl Backend for ProcessBackend {
    fn apply(
        &mut self,
        command: Command,
        source: Option<&AdmittedSource>,
    ) -> Result<u64, ResourceFailure> {
        let deadline = Instant::now() + self.budget;
        let result = (|| {
            let descriptor = if matches!(command, Command::Mount(_)) {
                Some(&self.supervisor)
            } else {
                source.map(AdmittedSource::descriptor)
            };
            self.channel
                .send(self.sequence, &command, descriptor, deadline)?;
            let (reply, file): (Reply, _) = self.channel.receive(self.sequence, deadline)?;
            if file.is_some() {
                return Err(io::Error::other("unexpected resource reply descriptor"));
            }
            self.sequence += 1;
            if let Some(error) = reply.error {
                return Err(io::Error::other(error));
            }
            Ok(reply.revision)
        })();
        result.map_err(|e| {
            let message = match self.terminate_failed_operation() {
                Ok(()) => e.to_string(),
                Err(stop) => format!(
                    "{e}; daemon termination unconfirmed ({stop}); retain mount cleanup ownership"
                ),
            };
            failure(ResourceEffect::PossiblyApplied, message)
        })
    }
    fn health(&mut self) -> io::Result<()> {
        self.probe.check()
    }
    fn disconnect(&mut self) {
        self.channel.close();
    }
    #[cfg(all(test, feature = "e2e"))]
    fn set_test_supervisor(&mut self, supervisor: File) {
        self.supervisor = supervisor;
    }
    #[cfg(all(test, feature = "e2e"))]
    fn set_test_budget(&mut self, budget: Duration) {
        self.budget = budget;
    }
}
impl Drop for ProcessBackend {
    fn drop(&mut self) {
        let _ = self.signal_stop(); // No wait and no unmount in Drop.
        if let Some(mut child) = self.child.take() {
            // A stuck kernel operation cannot turn Drop into an unbounded shutdown wait.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

struct GrantView {
    identity: (u64, u64),
    slot: String,
    path: PathBuf,
    active: Option<bool>,
}

/// One controller per session. `&mut self` serializes requests: there is no unbounded queue.
/// Run blocking control calls on the owner's resource-control worker, not a Tokio executor.
/// A failed or dropped controller never unmounts; the explicit cleanup owner must stop consumers
/// and verify mount identity first. Ordinary Outrig launches do not use this seam yet.
pub struct ResourceManager {
    config: ResourceServiceConfig,
    identity: ResourceDaemonIdentity,
    admission: SourceAdmission,
    catalog: SourceCatalog,
    sources: BTreeMap<SourceId, GrantView>,
    audit: Box<dyn Audit>,
    backend: Box<dyn Backend>,
    sequence: u64,
    request_id: u64,
    frozen: bool,
    started: bool,
    notices: watch::Sender<Option<ResourceFailure>>,
}

impl ResourceManager {
    /// Launch and authenticate the helper, but authorize NO mounts or sources. The caller must
    /// retain/journal `identity()` and own cleanup even if `start()` later fails partway through.
    pub fn prepare(
        config: ResourceServiceConfig,
        admission: SourceAdmission,
        launcher: &ResourceLauncher,
    ) -> Result<Self, ResourceFailure> {
        Self::prepare_inner(config, admission, launcher)
            .map_err(|e| failure(ResourceEffect::NotApplied, e))
    }
    fn prepare_inner(
        config: ResourceServiceConfig,
        admission: SourceAdmission,
        launcher: &ResourceLauncher,
    ) -> io::Result<Self> {
        if config.resources.is_empty()
            || config.resources.len() > MAX_SLOTS
            || config.session_id.is_empty()
            || config.session_id.len() > 256
        {
            return Err(io::Error::other(
                "invalid resource session or slot count (1..=32)",
            ));
        }
        if unsafe { libc::geteuid() } == 0 {
            return Err(io::Error::other("resources require local rootless Podman"));
        }
        for path in [
            &config.session_dir,
            &config.log_dir,
            &config.runtime_dir,
            &config.mount_dir,
        ] {
            if !path.is_absolute() || path.as_os_str().len() > 4096 {
                return Err(io::Error::other("invalid resource service path"));
            }
        }
        admission.check_service_paths(&config.session_dir, &config.log_dir, &config.runtime_dir)?;
        if !config.mount_dir.starts_with(&config.session_dir) {
            return Err(io::Error::other(
                "resource mountpoints must be within protected session state",
            ));
        }
        let catalog = SourceCatalog::new(&config.resources)?;
        let (file, parent) = admission.audit_file()?;
        let audit = Box::new(Writer::new(file, parent)?);
        let nonce = format!("{:032x}", rand::random::<u128>());
        let mountpoints = config
            .resources
            .iter()
            .map(|s| config.mount_dir.join(s.name()))
            .collect::<Vec<_>>();
        for path in &mountpoints {
            super::admission::pin(path)?;
        }
        // A forked helper can temporarily inherit the channel despite CLOEXEC. Also pass
        // a pidfd lease so supervisor death cannot be hidden by such an inherited copy.
        let supervisor = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id(), 0) };
        if supervisor < 0 {
            return Err(io::Error::last_os_error());
        }
        let supervisor = unsafe { File::from_raw_fd(supervisor as i32) };
        let (channel, endpoint) = Channel::pair(&nonce)?;
        let mut child = ProcessCommand::new(&launcher.podman)
            .arg("unshare")
            .arg(&launcher.executable)
            .arg("__resource-daemon")
            .arg(&nonce)
            .current_dir("/")
            .stdin(Stdio::from(endpoint))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        let setup = (|| {
            let (reply, directory): (Reply, _) = channel.receive(0, Instant::now() + BUDGET)?;
            if reply.error.is_some() || reply.revision != 0 {
                return Err(io::Error::other("invalid resource hello"));
            }
            let pin = ProcPin::from_directory(
                reply.pid,
                directory.ok_or_else(|| io::Error::other("missing daemon process capability"))?,
            )?;
            let probe = Probe::new(&pin, &mountpoints)?;
            let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pin.pid(), 0) };
            if pidfd < 0 {
                return Err(io::Error::last_os_error());
            }
            let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd as i32) };
            pin.ensure_live()?; // Recheck the transferred process, not the numerical PID.
            let stat = pin.stat()?;
            let after_name = stat
                .iter()
                .rposition(|b| *b == b')')
                .ok_or_else(|| io::Error::other("invalid daemon process stat"))?
                + 1;
            let start_time_ticks = std::str::from_utf8(&stat[after_name..])
                .map_err(io::Error::other)?
                .split_whitespace()
                .nth(19)
                .ok_or_else(|| io::Error::other("missing daemon start time"))?
                .parse()
                .map_err(io::Error::other)?;
            let user = pin.open_file("ns/user")?.metadata()?;
            let mount = pin.open_file("ns/mnt")?.metadata()?;
            let identity = ResourceDaemonIdentity {
                nonce: nonce.clone(),
                pid: reply.pid,
                boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                    .trim()
                    .into(),
                start_time_ticks,
                user_namespace: (user.dev(), user.ino()),
                mount_namespace: (mount.dev(), mount.ino()),
                mountpoints: mountpoints.clone(),
            };
            Ok((identity, probe, pidfd))
        })();
        let (identity, probe, pidfd) = match setup {
            Ok(ready) => ready,
            Err(error) => {
                channel.close(); // No mount authorization was sent.
                let _ = child.kill();
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Err(error);
            }
        };
        let backend = Box::new(ProcessBackend {
            channel,
            sequence: 1,
            child: Some(child),
            pidfd,
            supervisor,
            probe,
            budget: BUDGET,
        });
        Ok(Self::with_parts(
            config, identity, admission, catalog, audit, backend,
        ))
    }
    fn with_parts(
        config: ResourceServiceConfig,
        identity: ResourceDaemonIdentity,
        admission: SourceAdmission,
        catalog: SourceCatalog,
        audit: Box<dyn Audit>,
        backend: Box<dyn Backend>,
    ) -> Self {
        let (notices, _) = watch::channel(None);
        Self {
            config,
            identity,
            admission,
            catalog,
            sources: BTreeMap::new(),
            audit,
            backend,
            sequence: 0,
            request_id: 0,
            frozen: false,
            started: false,
            notices,
        }
    }
    pub fn identity(&self) -> &ResourceDaemonIdentity {
        &self.identity
    }
    /// Mandatory owner notification, separate from generic best-effort event subscribers.
    pub fn subscribe_failures(&self) -> watch::Receiver<Option<ResourceFailure>> {
        self.notices.subscribe()
    }

    /// Authorize mounts, probe from the daemon's namespaces, then audit and publish seeds.
    /// Failure is a launch error. No container may bind these filesystems before success.
    pub fn start(&mut self) -> Result<(), ResourceFailure> {
        if self.started || self.frozen {
            return Err(failure(
                ResourceEffect::NotApplied,
                "resource start is not repeatable",
            ));
        }
        self.started = true;
        let bootstrap = Bootstrap {
            session_dir: self.config.session_dir.clone(),
            log_dir: self.config.log_dir.clone(),
            runtime_dir: self.config.runtime_dir.clone(),
            mount_dir: self.config.mount_dir.clone(),
            slots: self
                .config
                .resources
                .iter()
                .map(|s| s.name().into())
                .collect(),
            host_uid: unsafe { libc::geteuid() },
            host_gid: unsafe { libc::getegid() },
            uid: 0,
            gid: 0,
        };
        let result: Result<(), ResourceFailure> = (|| {
            self.backend.apply(Command::Mount(bootstrap), None)?;
            self.health()?;
            let specs = self.config.resources.clone();
            for spec in &specs {
                for (index, path) in spec.sources().iter().enumerate() {
                    let source = self.admission.admit_seed(spec, index);
                    self.add(
                        RequesterClass::Seed,
                        "configuration",
                        spec.name(),
                        path,
                        source,
                    )?;
                }
            }
            Ok(())
        })();
        if let Err(e) = &result {
            self.freeze(e.clone());
            self.backend.disconnect();
            let mut record = self.record(RequesterClass::Human, "supervisor", "start");
            record.outcome = "failed_mounts_retained";
            record.reason = Some(e.message.clone());
            self.persist(&mut record, ResourceEffect::PossiblyApplied)?;
        }
        result
    }

    pub fn add_human(
        &mut self,
        identity: &str,
        slot: &str,
        path: &Path,
    ) -> Result<ResourceChange, ResourceFailure> {
        let source = self.ready().and_then(|()| self.admission.admit_human(path));
        self.add(RequesterClass::Human, identity, slot, path, source)
    }
    /// Call only for interpreter requests. The identity is CLAIMED, never authenticated.
    pub fn add_agent(
        &mut self,
        claimed_agent: &str,
        slot: &str,
        path: &Path,
    ) -> Result<ResourceChange, ResourceFailure> {
        let source = self.ready().and_then(|()| self.admission.admit_agent(path));
        self.add(RequesterClass::Agent, claimed_agent, slot, path, source)
    }
    pub fn remove_human(
        &mut self,
        identity: &str,
        id: SourceId,
    ) -> Result<ResourceChange, ResourceFailure> {
        self.remove(RequesterClass::Human, identity, id)
    }
    pub fn remove_agent(
        &mut self,
        claimed_agent: &str,
        id: SourceId,
    ) -> Result<ResourceChange, ResourceFailure> {
        self.remove(RequesterClass::Agent, claimed_agent, id)
    }

    fn record(&mut self, class: RequesterClass, identity: &str, operation: &'static str) -> Record {
        self.request_id += 1;
        Record {
            schema: 1,
            sequence: 0,
            timestamp: jiff::Timestamp::now().to_string(),
            session: self.config.session_id.clone(),
            request_id: self.request_id,
            requester_class: match class {
                RequesterClass::Seed => "seed",
                RequesterClass::Human => "human",
                RequesterClass::Agent => "agent",
            },
            requester_identity: identity.chars().take(256).collect(),
            identity_is_claimed: class == RequesterClass::Agent,
            slot: None,
            source_id: None,
            requested_path: None,
            admitted_identity: None,
            operation,
            revision: self.catalog.revision().get(),
            outcome: "intent",
            reason: None,
        }
    }
    fn persist(
        &mut self,
        record: &mut Record,
        effect: ResourceEffect,
    ) -> Result<(), ResourceFailure> {
        self.sequence += 1;
        record.sequence = self.sequence;
        record.timestamp = jiff::Timestamp::now().to_string();
        self.audit.persist(record).map_err(|e| {
            let error = failure(
                effect,
                format!("resource audit incomplete; mutations disabled: {e}"),
            );
            self.freeze(error.clone());
            error
        })
    }
    fn freeze(&mut self, error: ResourceFailure) {
        self.frozen = true;
        self.notices.send_replace(Some(error));
    }
    fn refuse(&mut self, mut record: Record, error: impl ToString) -> ResourceFailure {
        record.outcome = "refused";
        record.reason = Some(error.to_string().chars().take(4096).collect());
        match self.persist(&mut record, ResourceEffect::NotApplied) {
            Ok(()) => failure(ResourceEffect::NotApplied, record.reason.unwrap()),
            Err(e) => e,
        }
    }
    fn ready(&self) -> io::Result<()> {
        if !self.started || self.frozen {
            Err(io::Error::other("resource mutation admission is closed"))
        } else {
            Ok(())
        }
    }
    fn add(
        &mut self,
        class: RequesterClass,
        identity: &str,
        slot: &str,
        path: &Path,
        source: io::Result<AdmittedSource>,
    ) -> Result<ResourceChange, ResourceFailure> {
        let mut record = self.record(class, identity, "add");
        record.slot = Some(slot.chars().take(64).collect());
        record.requested_path = Some(path.to_string_lossy().chars().take(4096).collect());
        let checked = (|| {
            self.ready()?;
            if identity.len() > 256
                || slot.len() > 64
                || path.as_os_str().len() > 4096
                || path.to_str().is_none()
            {
                return Err(io::Error::other("oversized or non-UTF-8 resource request"));
            }
            let source = source?;
            self.catalog.validate_add(slot, &source)?;
            record.admitted_identity = Some(source.identity()?);
            Ok(source)
        })();
        let source = match checked {
            Ok(s) => s,
            Err(e) => return Err(self.refuse(record, e)),
        };
        let id = self.catalog.next_id();
        record.source_id = Some(id.get());
        self.persist(&mut record, ResourceEffect::NotApplied)?; // BEFORE publication, even locally.
        let (id, generation) = match self.catalog.add(slot, source) {
            Ok(result) => result,
            Err(e) => return Err(self.refuse(record, e)),
        };
        let revision = self.catalog.revision().get();
        let source = self
            .catalog
            .pinned_source(id, generation)
            .expect("just added");
        let result = self.backend.apply(
            Command::Add {
                slot: slot.into(),
                id: id.get(),
                revision,
                class: match class {
                    RequesterClass::Seed => 0,
                    RequesterClass::Human => 1,
                    RequesterClass::Agent => 2,
                },
            },
            Some(&source),
        );
        record.revision = revision;
        self.sources.insert(
            id,
            GrantView {
                identity: record.admitted_identity.expect("admitted identity"),
                slot: slot.into(),
                path: path.into(),
                active: match &result {
                    Ok(_) => Some(true),
                    Err(e) if e.effect == ResourceEffect::NotApplied => Some(false),
                    Err(_) => None,
                },
            },
        );
        self.finish(record, result, Some(id), true)?;
        Ok(ResourceChange {
            changed: true,
            source_id: id,
            revision,
        })
    }
    fn remove(
        &mut self,
        class: RequesterClass,
        identity: &str,
        id: SourceId,
    ) -> Result<ResourceChange, ResourceFailure> {
        let mut record = self.record(class, identity, "remove");
        record.source_id = Some(id.get());
        record.slot = self.sources.get(&id).map(|g| g.slot.clone());
        record.admitted_identity = self.sources.get(&id).map(|g| g.identity);
        if identity.len() > 256 {
            return Err(self.refuse(record, "oversized resource requester identity"));
        }
        if let Err(e) = self
            .ready()
            .and_then(|()| self.catalog.validate_remove(id, class))
        {
            return Err(self.refuse(record, e));
        }
        self.persist(&mut record, ResourceEffect::NotApplied)?;
        let changed = matches!(
            self.catalog.remove(id, class).expect("validated removal"),
            super::RemovalResult::Revoked { .. }
        );
        record.revision = self.catalog.revision().get();
        let result = self.backend.apply(Command::Remove { id: id.get() }, None);
        let grant = self.sources.get_mut(&id).expect("known grant");
        grant.active = match &result {
            Ok(_) => Some(false),
            Err(e) if e.effect == ResourceEffect::NotApplied => grant.active,
            Err(_) => None,
        };
        let revision = self.finish(record, result, None, changed)?;
        Ok(ResourceChange {
            changed,
            source_id: id,
            revision,
        })
    }
    fn finish(
        &mut self,
        mut record: Record,
        result: Result<u64, ResourceFailure>,
        addition: Option<SourceId>,
        changed: bool,
    ) -> Result<u64, ResourceFailure> {
        let result = result.and_then(|revision| {
            if revision == record.revision {
                Ok(revision)
            } else {
                Err(failure(
                    ResourceEffect::PossiblyApplied,
                    "resource catalog revision mismatch",
                ))
            }
        });
        match &result {
            Ok(_) => record.outcome = if changed { "applied" } else { "unchanged" },
            Err(e) => {
                record.outcome = match e.effect {
                    ResourceEffect::NotApplied => "not_applied",
                    ResourceEffect::PossiblyApplied => "possibly_applied",
                };
                record.reason = Some(e.message.chars().take(4096).collect());
                self.freeze(e.clone());
            }
        }
        if let Err(error) = self.persist(&mut record, ResourceEffect::PossiblyApplied) {
            if let Some(id) = addition {
                // Compensating revocation, NOT an add retry. If it cannot be confirmed,
                // disconnect fail-closed rather than leave an unaudited grant serving.
                let _ = self.catalog.remove(id, RequesterClass::Human);
                if result
                    .as_ref()
                    .is_err_and(|e| e.effect == ResourceEffect::NotApplied)
                {
                    self.sources.get_mut(&id).expect("added grant").active = Some(false);
                    return Err(error);
                }
                self.sources.get_mut(&id).expect("added grant").active = None;
                match self.backend.apply(Command::Remove { id: id.get() }, None) {
                    Ok(revision) if revision == self.catalog.revision().get() => {
                        self.sources.get_mut(&id).expect("added grant").active = Some(false);
                    }
                    _ => self.backend.disconnect(),
                }
            }
            return Err(error);
        }
        result
    }
    pub fn view_human(&self) -> Vec<ResourceSourceView> {
        self.view(true)
    }
    pub fn view_agent(&self) -> Vec<ResourceSourceView> {
        self.view(false)
    }
    fn view(&self, paths: bool) -> Vec<ResourceSourceView> {
        self.sources
            .iter()
            .map(|(id, g)| ResourceSourceView {
                source_id: *id,
                slot: g.slot.clone(),
                path: paths.then(|| g.path.clone()),
                active: g.active,
            })
            .collect()
    }
    pub fn health(&mut self) -> Result<(), ResourceFailure> {
        if !self.started {
            return Err(failure(
                ResourceEffect::NotApplied,
                "resource service has not been started",
            ));
        }
        let result = self
            .backend
            .apply(Command::Ping, None)
            .map(|_| ())
            .and_then(|()| {
                self.backend.health().map_err(|e| {
                    failure(
                        ResourceEffect::PossiblyApplied,
                        format!("resource namespace health probe failed: {e}"),
                    )
                })
            });
        if let Err(error) = &result {
            self.freeze(error.clone());
            let mut record = self.record(RequesterClass::Human, "supervisor", "health");
            record.outcome = "failed";
            record.reason = Some(error.message.clone());
            self.persist(&mut record, ResourceEffect::PossiblyApplied)?;
        }
        result
    }
    /// Stop serving without unmounting. Call only after consumers stopped, or on a fatal
    /// service failure. Mount cleanup stays explicitly owned even when this returns success.
    pub fn shutdown(&mut self) -> Result<(), ResourceFailure> {
        self.frozen = true;
        let prior = self.notices.borrow().clone();
        if let Some(failure) = &prior {
            self.notices.send_replace(Some(failure.clone()));
        }
        let result = self.backend.apply(Command::Stop, None).map(|_| ());
        self.backend.disconnect();
        let mut record = self.record(RequesterClass::Human, "supervisor", "shutdown");
        record.outcome = if result.is_ok() {
            "stopped_mounts_retained"
        } else {
            "failed_mounts_retained"
        };
        record.reason = result
            .as_ref()
            .err()
            .or(prior.as_ref())
            .map(|e| e.message.clone());
        self.persist(&mut record, ResourceEffect::PossiblyApplied)?;
        result
    }
}

#[cfg(test)]
mod tests;
