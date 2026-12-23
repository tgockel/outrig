//! `outrig mcp` orchestrator: wire the shared `SessionSetup` bootstrap to a
//! [`ProxyServer`] served over rmcp's stdio transport by default, or
//! Streamable HTTP when `--listen` is set. Runs as a server (not a REPL):
//! the external stdio client speaks JSON-RPC on the binary's stdout, and
//! everything else (banner, tracing) goes to stderr.
//!
//! The exit triggers -- stdio stdin EOF (peer disconnect), SIGINT, SIGTERM,
//! SIGHUP, and attached-container stop -- all funnel through the same teardown order
//! as `outrig run`: cancel the rmcp service so its dispatcher quiesces ->
//! `McpClient::shutdown` per backing server -> `Container::stop` ->
//! `SessionStore::finalize`. Backing MCPs are `podman exec` processes whose
//! pipes ride through the container, so tearing the container down before
//! stopping the rmcp service races them.

#![deny(clippy::print_stdout)]

use std::fmt::Write as _;
use std::future::IntoFuture;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{ArgAction, Parser, Subcommand};
use rmcp::transport::streamable_http_server::{
    SessionManager, StreamableHttpServerConfig, StreamableHttpService,
    session::local::LocalSessionManager,
};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

use crate::cli::eprint_best_effort;
use crate::cli::env_arg::CliEnvEntries;
use crate::cli::session_setup::{
    self, SessionContainers, SessionRuntime, SessionSetup, SessionSetupArgs,
};
use crate::cli::signals::Signals;
use crate::cli::volume_arg::{CliVolume, parse_volume};
use crate::cli::watcher;
use crate::error::{OutrigError, Result};
use crate::paths::RepoConfig;
use outrig::McpClient;
use outrig::config::{McpServerSpec, NetworkMode};
use outrig::container::sidecar::{PlacedServer, Placement, SessionMcpPlan};
use outrig::error::IoPathExt;
use outrig::image::ImageTag;
use outrig::mcp_proxy::ProxyServer;

const ATTACH_MONITOR_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const HTTP_SERVER_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const HTTP_SESSION_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenAddr {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

#[derive(Debug, Parser)]
pub struct McpArgs {
    #[command(subcommand)]
    pub cmd: Option<McpCommand>,

    /// Pick a `[images.<name>]` block. Falls back to top-level
    /// `default-image` only -- `outrig mcp` has no agent, so there is no
    /// `agent.image` to consult. An explicit value that doesn't match config
    /// is used as a local Podman image ref, never pulled.
    #[arg(long, global = true, value_name = "NAME-OR-LOCAL-REF")]
    pub image: Option<String>,

    /// Write the session into this directory, which must be empty or not exist
    /// yet (it is created, with any missing parents). The session root gets a
    /// symlink at `<root>/<sid>` pointing at this path.
    #[arg(long = "session-dir", global = true, value_name = "PATH")]
    pub session_dir: Option<PathBuf>,

    /// Serve MCP over Streamable HTTP at a TCP address or Unix socket
    /// (`127.0.0.1:7331`, `0.0.0.0:7331`, or `unix:/tmp/outrig.sock`).
    #[arg(long, value_name = "ADDR", value_parser = parse_listen_addr)]
    pub listen: Option<ListenAddr>,

    /// Attach to an existing outrig session id or podman container name
    /// instead of starting a fresh container.
    #[arg(long, global = true, value_name = "SESSION_OR_CONTAINER")]
    pub attach: Option<String>,

    /// Add or override env vars for MCP servers. Repeatable.
    /// `KEY=VALUE` applies to every server; `SERVER:KEY=VALUE` targets one.
    #[arg(long = "env", global = true, value_name = "KEY=VALUE", action = ArgAction::Append)]
    pub env: Vec<String>,

    /// Override network monitoring for this session.
    #[arg(long = "network", global = true, value_name = "MODE", value_parser = parse_network_mode)]
    pub network: Option<NetworkMode>,

    /// Mount an extra host directory into the container. Repeatable. Format
    /// `HOST:CONTAINER[:ro|rw]` (default read-only; the host dir must exist).
    /// A relative host path resolves against the current directory.
    #[arg(long = "volume", global = true, value_name = "HOST:CONTAINER[:ro|rw]", action = ArgAction::Append, value_parser = parse_volume)]
    pub volume: Vec<CliVolume>,
}

#[derive(Debug, Subcommand)]
pub enum McpCommand {
    /// Serve OutRig's self-description tools over stdio.
    #[command(name = "self")]
    SelfDescription,
    /// Print the image/config merged MCP table and exit.
    ShowMerged,
}

impl McpArgs {
    pub fn is_self_description(&self) -> bool {
        matches!(self.cmd, Some(McpCommand::SelfDescription))
    }
}

/// Run one `outrig mcp` invocation end-to-end. Returns the process exit code.
pub async fn execute(
    repo: &RepoConfig,
    global_cfg_path: Option<&Path>,
    session_root_flag: Option<&Path>,
    args: &McpArgs,
    verbose: u8,
) -> Result<i32> {
    let cli_env =
        CliEnvEntries::parse(&args.env).map_err(|e| OutrigError::Configuration(e.to_string()))?;
    if matches!(args.cmd, Some(McpCommand::ShowMerged)) && args.listen.is_some() {
        return Err(OutrigError::Configuration(
            "`outrig mcp show-merged` does not serve MCP; remove --listen".to_string(),
        )
        .into());
    }

    let setup = session_setup::setup(SessionSetupArgs {
        repo,
        global_cfg_path,
        session_root_flag,
        image_flag: args.image.as_deref(),
        attach_target: args.attach.as_deref(),
        agent_flag: None,
        model_override: None,
        llm_session: false,
        explicit_session_dir: args.session_dir.as_deref(),
        network_mode_override: args.network,
        volumes: &args.volume,
        // show-merged plans placement (including label merges) without
        // launching sidecar containers.
        start_sidecars: !matches!(args.cmd, Some(McpCommand::ShowMerged)),
        cli_env: &cli_env,
        verbose,
    })
    .await?;

    match &args.cmd {
        Some(McpCommand::SelfDescription) => unreachable!("handled before repo context"),
        None => serve(setup, cli_env, args.listen.as_ref()).await,
        Some(McpCommand::ShowMerged) => show_merged(setup).await,
    }
}

async fn serve(
    setup: SessionSetup,
    cli_env: CliEnvEntries,
    listen: Option<&ListenAddr>,
) -> Result<i32> {
    let SessionSetup {
        config_banner,
        image_cfg_name,
        image_tag,
        containers,
        sid,
        log_dir,
        store,
        attached,
        network,
        mcp_plan,
        watcher,
        used_builtin_default,
        mut signals,
        session_lock,
        cfg,
        session: _,
        repo_root,
        pinned_mounts: _,
    } = setup;
    // Nothing between here and `teardown` may return early: `teardown` is
    // the only thing that finalizes the session record -- and the only thing
    // that releases the claim saying this session is live.
    let mut runtime = SessionRuntime::new(watcher, network, containers, session_lock);

    let primary_died = runtime.watcher.as_ref().map(|w| w.primary_died());
    let outcome: Result<i32> = serve_inner(
        &image_cfg_name,
        cfg.images.get(&image_cfg_name),
        &repo_root,
        used_builtin_default,
        &image_tag,
        &config_banner,
        &mut runtime.containers,
        &log_dir,
        sid.as_str(),
        &mut runtime.mcp_arcs,
        &mcp_plan,
        &cli_env,
        attached,
        primary_died,
        listen,
        &mut signals,
    )
    .await;

    session_setup::teardown(runtime, &store, &sid, &outcome).await;
    outcome
}

async fn show_merged(setup: SessionSetup) -> Result<i32> {
    let SessionSetup {
        containers,
        sid,
        store,
        attached: _,
        network,
        mcp_plan,
        watcher,
        session_lock,
        cfg: _,
        config_banner: _,
        image_cfg_name: _,
        image_tag: _,
        session: _,
        log_dir: _,
        repo_root: _,
        used_builtin_default: _,
        pinned_mounts: _,
        mut signals,
    } = setup;

    let outcome = signals.race(write_merged_mcp(&mcp_plan)).await.map(|()| 0);
    session_setup::teardown(
        SessionRuntime::new(watcher, network, containers, session_lock),
        &store,
        &sid,
        &outcome,
    )
    .await;
    outcome
}

fn parse_network_mode(s: &str) -> std::result::Result<NetworkMode, String> {
    s.parse()
}

fn parse_listen_addr(s: &str) -> std::result::Result<ListenAddr, String> {
    if let Some(path) = s.strip_prefix("unix:") {
        if path.is_empty() {
            return Err("unix listen address must include a socket path".to_string());
        }
        return Ok(ListenAddr::Unix(PathBuf::from(path)));
    }

    s.parse::<SocketAddr>().map(ListenAddr::Tcp).map_err(|_| {
        "listen address must be HOST:PORT, [IPv6]:PORT, or unix:/path/to/socket".to_string()
    })
}

#[allow(clippy::too_many_arguments)]
async fn serve_inner(
    image_cfg_name: &str,
    image_cfg: Option<&outrig::config::ImageConfig>,
    repo_root: &Path,
    used_builtin_default: bool,
    image_tag: &ImageTag,
    config_banner: &str,
    containers: &mut SessionContainers,
    log_dir: &Path,
    session_id: &str,
    mcp_arcs: &mut Vec<Arc<McpClient>>,
    mcp_plan: &SessionMcpPlan,
    cli_env: &CliEnvEntries,
    attached: bool,
    primary_died: Option<CancellationToken>,
    listen: Option<&ListenAddr>,
    signals: &mut Signals,
) -> Result<i32> {
    let connected = signals
        .race(session_setup::connect_mcp_clients(
            containers, mcp_plan, log_dir, cli_env,
        ))
        .await?;
    mcp_arcs.extend(connected);
    // URL servers have no container. Keep each live client in the runtime as it
    // connects so an error or signal on a later one still tears earlier ones down.
    for (name, placed) in &mcp_plan.servers {
        if placed.placement != Placement::Url {
            continue;
        }
        let image = image_cfg.ok_or_else(|| {
            OutrigError::Configuration("a URL server has no image configuration".to_string())
        })?;
        let span = session_setup::ProgressSpan::start(format!("MCP {name}: initializing"));
        let client = signals
            .race(outrig::mcp_proxy::connect_url_client(
                image,
                image_cfg_name,
                name,
                repo_root,
                Arc::new(super::run_new::approve::TerminalApprover),
            ))
            .await?;
        span.done(format!("MCP {name}: initialized"));
        mcp_arcs.push(Arc::new(
            client.with_call_timeout(mcp_plan.call_timeout(placed)),
        ));
    }
    if mcp_arcs.is_empty() {
        return Err(OutrigError::Configuration(
            "outrig mcp with no merged MCP entries has nothing to proxy".to_string(),
        )
        .into());
    }

    let proxy = signals.race(ProxyServer::build(mcp_arcs.clone())).await?;
    let per_server_counts: Vec<(String, usize)> = proxy
        .per_server_counts()
        .into_iter()
        .map(|(n, c)| (n.to_string(), c))
        .collect();
    let public_names: Vec<String> = proxy.iter_public_names().map(str::to_string).collect();

    let transport = match listen {
        None => "stdio",
        Some(ListenAddr::Tcp(_) | ListenAddr::Unix(_)) => "streamable-http",
    };

    print_banner(StartupBanner {
        container_name: image_cfg_name,
        builtin_default: used_builtin_default,
        image_tag,
        config_banner,
        workspace: (!attached).then(|| {
            (
                containers.primary.host_workspace(),
                containers.primary.container_workspace(),
            )
        }),
        container_pod_name: containers.primary.name(),
        per_server_counts: &per_server_counts,
        public_names: &public_names,
        session_id,
        attached,
        transport,
    });

    let monitor = if attached {
        SessionMonitor::AttachedContainer(containers.primary.name().to_string())
    } else if let Some(died) = primary_died {
        SessionMonitor::Watcher {
            primary: containers.primary.name().to_string(),
            died,
        }
    } else {
        SessionMonitor::None
    };

    match listen {
        None => serve_stdio_transport(proxy, monitor, signals).await,
        Some(addr) => serve_http_transport(proxy, addr, monitor, mcp_arcs, signals).await,
    }
}

/// What ends a serving session early, beyond signals and client EOF: the
/// borrowed container stopping (attach mode) or the watcher reporting the
/// primary died externally (sidecar sessions). Mutually exclusive by
/// construction -- attach mode cannot own sidecars.
#[derive(Debug, Clone)]
enum SessionMonitor {
    None,
    AttachedContainer(String),
    Watcher {
        primary: String,
        died: CancellationToken,
    },
}

/// Resolve when the monitored condition fires (never for
/// [`SessionMonitor::None`]). Always an `Err` describing what happened.
async fn monitor_session(monitor: SessionMonitor) -> Result<()> {
    match monitor {
        SessionMonitor::None => std::future::pending().await,
        SessionMonitor::AttachedContainer(name) => wait_for_attached_container_stop(name).await,
        SessionMonitor::Watcher { primary, died } => {
            died.cancelled().await;
            Err(watcher::primary_death_error(&primary))
        }
    }
}

async fn serve_stdio_transport(
    proxy: ProxyServer,
    monitor: SessionMonitor,
    signals: &mut Signals,
) -> Result<i32> {
    // `serve_server_with_ct` lets us hold the cancellation token outside the
    // service, which is otherwise consumed by `waiting()`. Cancel-on-signal
    // -> dispatcher quiesces -> `waiting()` returns -> teardown runs.
    let ct = CancellationToken::new();
    // The handshake waits on the client, which may never send `initialize`.
    let service = signals
        .race(rmcp::service::serve_server_with_ct(
            proxy,
            rmcp::transport::stdio(),
            ct.clone(),
        ))
        .await?;
    eprint_best_effort(format_args!("[outrig] mcp server ready\n"));

    let mut waiter = tokio::spawn(service.waiting());
    let mut monitor = Box::pin(monitor_session(monitor));

    tokio::select! {
        biased;
        sig = signals.any() => {
            tracing::info!(target: "outrig::cli::mcp", "received {sig}; shutting down");
            ct.cancel();
        }
        result = &mut waiter => {
            log_waiter_result(result);
            return Ok(0);
        }
        result = &mut monitor => {
            ct.cancel();
            match tokio::time::timeout(ATTACH_MONITOR_SHUTDOWN_GRACE, &mut waiter).await {
                Ok(waiter_result) => log_waiter_result(waiter_result),
                Err(_) => {
                    waiter.abort();
                    tracing::warn!(
                        target: "outrig::cli::mcp",
                        "rmcp service did not stop after the monitored container disappeared"
                    );
                }
            }
            return match result {
                Ok(()) => Err(OutrigError::Configuration(
                    "session container monitor ended unexpectedly".to_string(),
                ).into()),
                Err(e) => Err(e),
            };
        }
    }

    // Signal path: wait for the service to wind down after cancellation.
    let result = waiter.await;
    log_waiter_result(result);
    Ok(0)
}

async fn serve_http_transport(
    proxy: ProxyServer,
    listen: &ListenAddr,
    monitor: SessionMonitor,
    backing_clients: &[Arc<McpClient>],
    signals: &mut Signals,
) -> Result<i32> {
    let ct = CancellationToken::new();
    let session_manager = Arc::new(LocalSessionManager::default());

    let outcome = match listen {
        ListenAddr::Tcp(addr) => {
            // Bind before the router is built: the config pins its allowed
            // Origins to the port this ends up on, which `--listen 127.0.0.1:0`
            // does not know until the kernel has picked one.
            let listener = tokio::net::TcpListener::bind(addr).await?;
            let bound = ListenAddr::Tcp(listener.local_addr()?);
            if let Some(warning) = listen_exposure_warning(&bound) {
                eprint_best_effort(format_args!("{warning}\n"));
            }
            eprint_best_effort(format_args!("[outrig] listen: {}\n", listen_endpoint(&bound)));
            let router =
                streamable_http_router(proxy, &bound, ct.child_token(), session_manager.clone());
            let shutdown = http_shutdown(ct.clone());
            let server = axum::serve(listener, router).with_graceful_shutdown(shutdown);
            wait_for_http_shutdown(server, ct, monitor, signals).await
        }
        ListenAddr::Unix(path) => {
            let router =
                streamable_http_router(proxy, listen, ct.child_token(), session_manager.clone());
            serve_unix_http_transport(router, path, ct, monitor, signals).await
        }
    };
    close_http_sessions(&session_manager).await;
    wait_for_http_session_refs(backing_clients).await;
    outcome
}

#[cfg(unix)]
async fn serve_unix_http_transport(
    router: axum::Router,
    path: &Path,
    ct: CancellationToken,
    monitor: SessionMonitor,
    signals: &mut Signals,
) -> Result<i32> {
    let listener = signals
        .race(start_unix_listener(path, Duration::from_secs(5)))
        .await?;
    eprint_best_effort(format_args!("[outrig] listen: unix:{}\n", path.display()));
    let shutdown = http_shutdown(ct.clone());
    let server = axum::serve(listener, router).with_graceful_shutdown(shutdown);
    wait_for_http_shutdown(server, ct, monitor, signals).await
}

#[cfg(not(unix))]
async fn serve_unix_http_transport(
    _router: axum::Router,
    _path: &Path,
    _ct: CancellationToken,
    _monitor: SessionMonitor,
    _signals: &mut Signals,
) -> Result<i32> {
    Err(
        OutrigError::Configuration("unix listen addresses require a Unix platform".to_string())
            .into(),
    )
}

/// Mount the MCP service at `/mcp`.
///
/// Generic over the handler so a test can drive the same router -- the same
/// `Host`/`Origin` gate in front of it -- without a container behind it.
/// Production always passes a [`ProxyServer`].
fn streamable_http_router<S>(
    handler: S,
    listen: &ListenAddr,
    ct: CancellationToken,
    session_manager: Arc<LocalSessionManager>,
) -> axum::Router
where
    S: rmcp::ServerHandler + Clone + Send + 'static,
{
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        session_manager,
        streamable_http_config(listen, ct),
    );
    axum::Router::new().nest_service("/mcp", service)
}

/// The transport's browser defenses for one listen address.
///
/// Two headers, two jobs. `Host` is what stops DNS rebinding: a name that
/// resolves to the loopback address only carries a request this far if the
/// name is one of ours, so a loopback bind keeps rmcp's loopback allowlist and
/// anything else -- a public bind, a Unix socket, both reached under names
/// outrig cannot enumerate -- turns it off.
///
/// `Origin` is what stops a page in a browser from driving the listener, and
/// the MCP transport spec says a local server MUST check it. rmcp's default is
/// an empty allowlist, which means *no* validation, so every `Origin` passed.
/// Nothing today turns that into a drive-by tool call: rmcp demands
/// `Content-Type: application/json` on POST, which puts a CORS preflight in
/// front of the request that the service answers with 405. But that is one
/// rmcp change away from being false, and the header is free to check, so it
/// is checked here (#372).
///
/// Validation is enforced on every address, including the ones whose allowlist
/// is empty: an empty *enforced* list rejects every request that carries an
/// `Origin` at all. A request without the header still passes, which is what
/// every non-browser MCP client sends -- `Origin` is a browser's word for the
/// page that asked, and rmcp's own HTTP client does not set one. So the rule
/// costs nothing to an editor, a CLI, or a script, and a page is refused.
///
/// A loopback listener allows exactly the origins that name itself, port and
/// all, so a same-origin fetch to its own endpoint works. Every other origin,
/// loopback or not, is not ours: a page on `http://localhost:3000` is a
/// different origin from this endpoint, and allowing it would mean allowing
/// whatever else answers on a port we do not serve.
fn streamable_http_config(
    listen: &ListenAddr,
    ct: CancellationToken,
) -> StreamableHttpServerConfig {
    let config = StreamableHttpServerConfig::default()
        .with_cancellation_token(ct)
        .with_allowed_origins(self_origins(listen))
        .enforce_origin_validation();
    match listen {
        ListenAddr::Tcp(addr) if addr.ip().is_loopback() => config,
        ListenAddr::Tcp(_) | ListenAddr::Unix(_) => config.disable_allowed_hosts(),
    }
}

/// The browser origins that name this listener itself.
///
/// Only a loopback TCP bind has any: the three spellings rmcp's `Host`
/// allowlist accepts, each carrying the port actually bound -- an entry
/// without a port would match the same host on *any* port, which is a
/// different server. The address must therefore be the bound one, not the
/// requested one, or `--listen 127.0.0.1:0` would pin port 0.
///
/// A public bind and a Unix socket get none. Their endpoint is reached under a
/// name outrig never learns -- whatever a reverse proxy publishes, or no URL
/// at all -- so there is no origin to recognize, and the empty list means
/// "refuse every `Origin`". A proxy that fronts browser traffic validates the
/// header itself; forwarding it here is asking to be refused.
fn self_origins(listen: &ListenAddr) -> Vec<String> {
    match listen {
        ListenAddr::Tcp(addr) if addr.ip().is_loopback() => {
            let port = addr.port();
            vec![
                format!("http://localhost:{port}"),
                format!("http://127.0.0.1:{port}"),
                format!("http://[::1]:{port}"),
            ]
        }
        ListenAddr::Tcp(_) | ListenAddr::Unix(_) => Vec::new(),
    }
}

async fn http_shutdown(ct: CancellationToken) {
    ct.cancelled_owned().await;
}

async fn wait_for_http_shutdown<F>(
    server: F,
    ct: CancellationToken,
    monitor: SessionMonitor,
    signals: &mut Signals,
) -> Result<i32>
where
    F: IntoFuture<Output = std::io::Result<()>>,
{
    eprint_best_effort(format_args!("[outrig] mcp server ready\n"));
    let mut server = Box::pin(server.into_future());
    let mut monitor = Box::pin(monitor_session(monitor));

    tokio::select! {
        biased;
        sig = signals.any() => {
            tracing::info!(target: "outrig::cli::mcp", "received {sig}; shutting down");
            ct.cancel();
        }
        result = &mut server => {
            result?;
            return Ok(0);
        }
        result = &mut monitor => {
            ct.cancel();
            match tokio::time::timeout(ATTACH_MONITOR_SHUTDOWN_GRACE, &mut server).await {
                Ok(server_result) => server_result?,
                Err(_) => {
                    tracing::warn!(
                        target: "outrig::cli::mcp",
                        "HTTP MCP service did not stop after the monitored container disappeared"
                    );
                }
            }
            return match result {
                Ok(()) => Err(OutrigError::Configuration(
                    "session container monitor ended unexpectedly".to_string(),
                ).into()),
                Err(e) => Err(e),
            };
        }
    }

    // A request still reading its body never observes `ct`, so graceful shutdown can wait on
    // it forever. Bound the wait; a second signal cuts it short. Dropping `server` abandons
    // whatever has not finished so teardown still runs.
    let stopped = tokio::select! {
        result = tokio::time::timeout(HTTP_SERVER_SHUTDOWN_GRACE, &mut server) => result.ok(),
        sig = signals.any() => {
            tracing::info!(target: "outrig::cli::mcp", "received {sig}; abandoning open requests");
            None
        }
    };
    match stopped {
        Some(result) => result?,
        None => tracing::warn!(
            target: "outrig::cli::mcp",
            "abandoning HTTP requests still open at shutdown"
        ),
    }
    Ok(0)
}

async fn close_http_sessions(session_manager: &LocalSessionManager) {
    let session_ids = session_manager
        .sessions
        .read()
        .await
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    for session_id in session_ids {
        if let Err(e) = session_manager.close_session(&session_id).await {
            tracing::warn!(
                target: "outrig::cli::mcp",
                "failed to close HTTP MCP session {session_id}: {e}"
            );
        }
    }
}

async fn wait_for_http_session_refs(backing_clients: &[Arc<McpClient>]) {
    let released = tokio::time::timeout(HTTP_SESSION_SHUTDOWN_GRACE, async {
        while backing_clients
            .iter()
            .any(|client| Arc::strong_count(client) > 1)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    if released.is_err() {
        let counts = backing_clients
            .iter()
            .map(|client| format!("{}={}", client.name(), Arc::strong_count(client)))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            target: "outrig::cli::mcp",
            "HTTP MCP sessions still hold backing clients after shutdown grace: {counts}"
        );
    }
}

fn listen_endpoint(listen: &ListenAddr) -> String {
    match listen {
        ListenAddr::Tcp(addr) => format!("http://{addr}/mcp"),
        ListenAddr::Unix(path) => format!("unix:{}", path.display()),
    }
}

fn listen_exposure_warning(listen: &ListenAddr) -> Option<String> {
    match listen {
        ListenAddr::Tcp(addr) if !addr.ip().is_loopback() => Some(format!(
            "[outrig] WARNING: listening on {addr} exposes this container's MCP tool surface \
             to anything that can reach the port; v1 has no built-in auth"
        )),
        _ => None,
    }
}

/// Mode the listening socket is published with: owner-only, because the
/// socket's filesystem permissions are the whole access boundary for a
/// `unix:` listener -- everything that connects reaches the container's tool
/// surface, and v1 has no authentication behind it.
#[cfg(unix)]
const UNIX_SOCKET_MODE: u32 = 0o600;

/// Serialize probing, stale removal, binding, claiming, listening, and mode repair.
/// Release before serving: subsequent starts can then probe the live listener.
#[cfg(unix)]
async fn start_unix_listener(path: &Path, lock_timeout: Duration) -> Result<OwnedUnixListener> {
    let _lock = lock_unix_startup(path, lock_timeout).await?;
    prepare_unix_socket(path)?;
    bind_unix_listener(path)
}

/// Cooperating starts must always lock the same inode, so leave this sibling
/// file in place even on failure. Never fall back to running without a lock.
/// Like the socket itself, it belongs in a directory only the user can write.
#[cfg(unix)]
async fn lock_unix_startup(
    path: &Path,
    timeout: Duration,
) -> Result<nix::fcntl::Flock<std::fs::File>> {
    use std::os::unix::fs::MetadataExt as _;

    use nix::errno::Errno;
    use nix::fcntl::{Flock, FlockArg};

    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    let lock_path = PathBuf::from(name);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut file = open_unix_startup_lock(&lock_path)?;
    let meta = file.metadata().path_ctx("stat", &lock_path)?;
    if !meta.is_file() {
        return Err(OutrigError::Configuration(format!(
            "unix listen startup lock is not a regular file: {}",
            lock_path.display()
        ))
        .into());
    }
    // An existing pathname is not ours to chmod. In particular, a hard link
    // may name an unrelated file. Accept only the shape we publish, without
    // changing it; the directory must still be writable only by this user.
    if meta.uid() != nix::unistd::geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.len() != 0
    {
        return Err(OutrigError::Configuration(format!(
            "unix listen startup lock {} must be an empty, singly linked file owned by \
             this user with mode 0600; outrig will not modify it",
            lock_path.display()
        ))
        .into());
    }

    loop {
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => return Ok(lock),
            Err((unlocked, Errno::EWOULDBLOCK)) => file = unlocked,
            Err((_, e)) => return errno_ctx(Err(e), "lock", &lock_path),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(OutrigError::Configuration(format!(
                "timed out waiting for unix listen startup lock: {}\n  \
                 another process may still be starting; wait for it, or use another --listen path",
                lock_path.display()
            ))
            .into());
        }
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(10)),
        )
        .await;
    }
}

/// Open an established lock, or publish a fully initialized private inode.
/// Neither the final name nor an existing inode ever receives a chmod.
#[cfg(unix)]
fn open_unix_startup_lock(lock_path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    use nix::errno::Errno;
    use nix::fcntl::{AT_FDCWD, OFlag, RenameFlags, renameat2};

    loop {
        // std opens close-on-exec. NOFOLLOW refuses a substituted symlink;
        // NONBLOCK lets us reject a FIFO rather than hanging while opening it.
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(lock_path)
        {
            Ok(file) => return Ok(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).path_ctx("open", lock_path).map_err(Into::into),
        }
        let parent = lock_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let candidate = prepare_unix_startup_lock(parent)?;
        // No overwrite and no hard-link interval: observers see either no
        // final name or the complete, singly linked lock. Fail closed if the
        // filesystem cannot provide atomic no-replace publication.
        match renameat2(
            AT_FDCWD,
            candidate.path(),
            AT_FDCWD,
            lock_path,
            RenameFlags::RENAME_NOREPLACE,
        ) {
            Ok(()) => return Ok(candidate.into_file()),
            Err(Errno::EEXIST) => continue,
            Err(e) => return errno_ctx(Err(e), "publish startup lock", lock_path),
        }
    }
}

/// Complete all initialization before the persistent pathname can exist.
#[cfg(unix)]
fn prepare_unix_startup_lock(parent: &Path) -> Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::PermissionsExt as _;

    let candidate = tempfile::Builder::new()
        .prefix(".outrig-mcp-lock-")
        .tempfile_in(parent)
        .path_ctx("create startup lock in", parent)?;
    // umask can remove all owner bits. Only this creation descriptor is
    // safe to repair, and a crash here leaves at most a private temp file,
    // never an unopenable persistent lock that prevents future starts.
    candidate
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .path_ctx("chmod", candidate.path())?;
    Ok(candidate)
}

/// Clear the listen path, refusing rather than displacing a listener that is
/// still serving it.
///
/// `bind(2)` fails on an existing path, so a socket left by a process that
/// died has to be removed before a new one can take the name. A socket a live
/// process is still accepting on looks exactly the same on disk, and removing
/// that one does not stop it: it keeps running, holding its container, reached
/// by nothing, while this process answers under the name its clients hold.
/// Only a connection tells the two apart.
#[cfg(unix)]
fn prepare_unix_socket(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(OutrigError::Configuration(format!(
            "unix listen socket parent directory does not exist: {}",
            parent.display()
        ))
        .into());
    }

    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => clear_stale_unix_socket(path),
        Ok(_) => Err(OutrigError::Configuration(format!(
            "unix listen path exists and is not a socket: {}",
            path.display()
        ))
        .into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).path_ctx("stat", path).map_err(Into::into),
    }
}

/// Remove a socket file nothing is listening on, and refuse every other
/// answer.
///
/// The probe is a connection, which is what a client would have done anyway,
/// and only one of its outcomes clears the path: `ECONNREFUSED`, the kernel's
/// answer for a socket whose listener is gone. A connect that succeeds proves
/// someone is accepting -- the peer sees a connection that opens and closes
/// with no request on it, which its HTTP server drops.
///
/// Every other outcome leaves the question open and is refused, because the
/// cost of guessing wrong is a running instance silently cut off from its
/// clients, where the cost of refusing is a message. `EAGAIN` is the sharp
/// one: a live listener whose backlog is full answers with it, so it means
/// *more* likely to be serving, not less. The path going missing between the
/// stat and the probe is the one benign case -- there is nothing left to
/// remove.
///
/// The socket is deliberately nonblocking. A blocking `connect(2)` to a
/// listener that has stopped accepting with a full backlog waits forever, and
/// it would wait here on the runtime thread, after the container and backing
/// MCPs are already up and before anything is watching for a signal -- so
/// SIGINT could not advance teardown, the installed handlers restarting the
/// syscall rather than interrupting it. A timeout around a blocking connect
/// would not help: the thread stays in the syscall regardless. For a Unix
/// socket a nonblocking `connect(2)` resolves in the same call, so this
/// returns an answer without ever waiting.
///
/// The caller must hold the startup lock through binding and listening.
/// A bound socket not yet listening also answers `ECONNREFUSED`; without
/// serialization, a concurrent start could clear that name or remove a fresh
/// listener while both starts are clearing the same stale entry (#928).
#[cfg(unix)]
fn clear_stale_unix_socket(path: &Path) -> Result<()> {
    use nix::errno::Errno;
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, socket};

    let addr = errno_ctx(UnixAddr::new(path), "address", path)?;
    let probe = errno_ctx(
        socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        ),
        "socket",
        path,
    )?;

    match connect(std::os::fd::AsRawFd::as_raw_fd(&probe), &addr) {
        Ok(()) => Err(OutrigError::Configuration(format!(
            "unix listen socket is already served by a running process: {}\n  \
             stop it, or pass --listen with another path",
            path.display()
        ))
        .into()),
        Err(Errno::ECONNREFUSED) => {
            std::fs::remove_file(path).path_ctx("remove", path)?;
            Ok(())
        }
        Err(Errno::ENOENT) => Ok(()),
        // `EAGAIN`/`EINPROGRESS` mean a listener is there and not taking this
        // connection now; everything else (`EACCES`, `EPERM`, ...) means the
        // probe never got an answer at all.
        Err(e) => Err(OutrigError::Configuration(format!(
            "unix listen path {} holds a socket that could not be reached ({}), so whether a \
             process is still serving it is unknown; outrig will not replace it",
            path.display(),
            std::io::Error::from(e)
        ))
        .into()),
    }
}

/// Bind and listen on `path` with a socket only this user can connect to.
///
/// The mode is set on the socket before it is given a name, so the name never
/// exists under a wider one: `bind(2)` publishes the socket's own mode minus
/// the process umask, where `tokio::net::UnixListener::bind` -- which creates
/// the socket itself, mode `0777` -- publishes whatever the umask happens to
/// leave, `0775` under the common `002`.
///
/// Under any ordinary umask that lands exactly on [`UNIX_SOCKET_MODE`] and
/// nothing further is done. A umask masking an owner bit (`0200`, `0400`)
/// leaves a socket this user cannot connect to, and only that case is
/// repaired, by [`restore_socket_mode`].
#[cfg(unix)]
fn bind_unix_listener(path: &Path) -> Result<OwnedUnixListener> {
    use std::os::fd::{AsFd as _, AsRawFd as _};

    use nix::sys::socket::{
        AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
    };
    use nix::sys::stat::{Mode, fchmod};

    let addr = errno_ctx(UnixAddr::new(path), "address", path)?;
    // `SOCK_NONBLOCK` is what `UnixListener::from_std` requires of the socket
    // it adopts; `SOCK_CLOEXEC` keeps the listener out of the `podman exec`
    // children the backing MCP servers run as.
    let sock = errno_ctx(
        socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        ),
        "socket",
        path,
    )?;
    errno_ctx(
        fchmod(sock.as_fd(), Mode::from_bits_truncate(UNIX_SOCKET_MODE)),
        "chmod",
        path,
    )?;

    errno_ctx(bind(sock.as_raw_fd(), &addr), "bind", path)?;
    // The name exists from here on, so own its removal before anything else
    // can fail. The caller holds the startup lock, so another cooperating
    // start cannot clear this entry while it is bound but not yet listening.
    let cleanup = UnixSocketCleanup::claim(path)?;
    errno_ctx(listen(&sock, Backlog::MAXCONN), "listen", path)?;
    restore_socket_mode(path)?;

    let listener = tokio::net::UnixListener::from_std(std::os::unix::net::UnixListener::from(sock))
        .path_ctx("listen", path)?;
    Ok(OwnedUnixListener {
        _cleanup: cleanup,
        listener,
    })
}

/// Put back owner bits the umask took off the socket just bound at `path`,
/// touching nothing that is not still that socket.
///
/// The entry cannot be chmod'd by name. `chmod(2)` follows symlinks and
/// re-resolves the path, so in a directory another user can write -- `/tmp`
/// without its sticky bit, a shared runtime directory -- they can swap the
/// entry between `bind(2)` and this call and have outrig apply `0600` to a
/// file of their choosing, stripping the execute and search bits off a
/// binary or a directory for good. The socket's own mode does not prevent
/// that: what is replaced is the directory entry, not the inode.
///
/// So the inode is pinned first, with `O_PATH | O_NOFOLLOW`, which resolves
/// the entry once and refuses to walk a symlink, and the mode is applied
/// through that handle via `/proc/self/fd`. A swap is then visible rather
/// than exploitable -- the pinned inode is a symlink or a regular file
/// instead of a socket -- and is refused. (`fchmod` on the listening
/// descriptor is not the same operation: a Unix socket's fd and its directory
/// entry are different inodes, so it would change the mode nothing consults.)
///
/// The common case does no work at all: under any umask leaving the owner
/// bits alone the socket is already [`UNIX_SOCKET_MODE`] and this returns
/// after the stat. Nothing here ever widens a mode.
#[cfg(unix)]
fn restore_socket_mode(path: &Path) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::PermissionsExt as _;

    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::{Mode, fstat};

    let pinned = errno_ctx(
        open(
            path,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ),
        "open",
        path,
    )?;
    let stat = errno_ctx(fstat(&pinned), "stat", path)?;

    if !matches!(
        nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode) & nix::sys::stat::SFlag::S_IFMT,
        nix::sys::stat::SFlag::S_IFSOCK
    ) {
        return Err(OutrigError::Configuration(format!(
            "unix listen path {} stopped being the socket outrig just bound there; \
             something else is writing that directory, so outrig will not touch it",
            path.display()
        ))
        .into());
    }

    if stat.st_mode & 0o777 == UNIX_SOCKET_MODE {
        return Ok(());
    }

    // The pinned inode, not the name: a second swap cannot redirect this.
    let by_fd = PathBuf::from(format!("/proc/self/fd/{}", pinned.as_raw_fd()));
    std::fs::set_permissions(&by_fd, std::fs::Permissions::from_mode(UNIX_SOCKET_MODE))
        .path_ctx("chmod", path)
        .map_err(Into::into)
}

/// A raw `errno` rendered the way every other filesystem failure here is: the
/// operation and the path it was operating on.
#[cfg(unix)]
fn errno_ctx<T>(result: nix::Result<T>, op: &'static str, path: &Path) -> Result<T> {
    result
        .map_err(std::io::Error::from)
        .path_ctx(op, path)
        .map_err(Into::into)
}

/// A Unix listener that takes its socket's name with it when it closes.
///
/// The name goes *before* the listening socket does, and that order is the
/// point (#911). axum drops its listener the moment graceful shutdown starts,
/// then drains open requests for up to [`HTTP_SERVER_SHUTDOWN_GRACE`]. Were
/// the name to outlive the listener through that drain, a second `outrig mcp`
/// started for the same path would find a socket refusing connections, clear
/// it as stale, and bind its own -- which this process would then unlink on
/// its way out, leaving the new server running and unreachable. While this
/// listener is open, a probe of the path connects rather than being refused,
/// so no other `outrig mcp` clears it before it is gone.
///
/// Fields drop in declaration order: `_cleanup` before `listener`.
#[cfg(unix)]
struct OwnedUnixListener {
    _cleanup: UnixSocketCleanup,
    listener: tokio::net::UnixListener,
}

#[cfg(unix)]
impl axum::serve::Listener for OwnedUnixListener {
    type Io = <tokio::net::UnixListener as axum::serve::Listener>::Io;
    type Addr = <tokio::net::UnixListener as axum::serve::Listener>::Addr;

    fn accept(&mut self) -> impl Future<Output = (Self::Io, Self::Addr)> + Send {
        axum::serve::Listener::accept(&mut self.listener)
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        axum::serve::Listener::local_addr(&self.listener)
    }
}

/// Removes the socket bound at `path` -- and only that socket.
///
/// The path is checked against the device and inode recorded at bind time,
/// so an entry someone else has put there since is left alone. The check is
/// exact only while the socket it recorded still exists: once the listener
/// closes and the entry is unlinked, the filesystem may hand the same inode
/// number to the next socket bound there. [`OwnedUnixListener`] runs this
/// while its listener is still open, which keeps that inode allocated.
#[cfg(unix)]
struct UnixSocketCleanup {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl UnixSocketCleanup {
    /// Take ownership of the socket that `path` names now.
    fn claim(path: &Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt as _;

        let meta = std::fs::symlink_metadata(path).path_ctx("stat", path)?;
        Ok(Self {
            path: path.to_path_buf(),
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

#[cfg(unix)]
impl Drop for UnixSocketCleanup {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt as _;

        match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.dev() == self.dev && meta.ino() == self.ino => {
                let _ = std::fs::remove_file(&self.path);
            }
            Ok(_) => tracing::warn!(
                target: "outrig::cli::mcp",
                "unix listen path {} no longer names this server's socket; leaving it",
                self.path.display()
            ),
            Err(_) => {}
        }
    }
}

async fn wait_for_attached_container_stop(container_name: String) -> Result<()> {
    watcher::wait_for_container_exit(&container_name).await;
    Err(crate::error::CliError::SessionMonitorStopped(format!(
        "attached container {container_name:?} stopped while `outrig mcp` was attached"
    )))
}

/// Written through tokio's stdout, which writes from its blocking pool: a
/// reader that stops draining the pipe then holds that thread rather than the
/// runtime, and a signal can still end the session around it.
async fn write_merged_mcp(plan: &SessionMcpPlan) -> Result<()> {
    let mut stdout = tokio::io::stdout();
    stdout.write_all(render_merged_mcp(plan).as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

/// Render the merged plan as a `[mcp]` TOML document -- copy-pasteable as
/// config -- with a comment per server naming its placement and provenance.
fn render_merged_mcp(plan: &SessionMcpPlan) -> String {
    let mut out = String::from("[mcp]\n");
    for (name, placed) in &plan.servers {
        let _ = writeln!(
            out,
            "# {name}: {} ({})",
            describe_placement(plan, placed),
            placed.source.description()
        );
        let key = toml_edit::Key::new(name);
        let _ = writeln!(out, "{key} = {}", spec_to_toml_value(&placed.spec));
    }
    out
}

/// Placement text for one server: `primary`, `sidecar "<sc>"` (with a
/// `manual, not started` qualifier when applicable), or
/// `anonymous sidecar (image <ref>)`.
fn describe_placement(plan: &SessionMcpPlan, placed: &PlacedServer) -> String {
    if let Placement::Sidecar(sc) = &placed.placement {
        match plan.sidecars.get(sc) {
            Some(sidecar) if sidecar.anonymous => {
                return format!("anonymous sidecar (image {})", sidecar.image);
            }
            Some(sidecar) if sidecar.start == outrig::config::SidecarStart::Manual => {
                return format!("{} (manual, not started)", placed.placement.description());
            }
            _ => {}
        }
    }
    placed.placement.description()
}

/// One spec as a TOML *value* (array or inline table), so every server stays
/// a single `name = ...` line under `[mcp]`. `toml::to_string` would emit
/// `[mcp.<name>]` sections instead, which comments cannot interleave with.
fn spec_to_toml_value(spec: &McpServerSpec) -> toml_edit::Value {
    fn string_array<'a>(items: impl IntoIterator<Item = &'a String>) -> toml_edit::Value {
        toml_edit::Value::Array(items.into_iter().map(String::as_str).collect())
    }

    /// `values` as an inline table, each value as declared: `${VAR}` stays a reference.
    fn raw_table(
        values: &std::collections::BTreeMap<String, outrig::config::EnvValue>,
    ) -> toml_edit::Value {
        let mut table = toml_edit::InlineTable::new();
        for (key, value) in values {
            table.insert(key, value.to_raw().into());
        }
        toml_edit::Value::InlineTable(table)
    }

    // The table arm reads through the accessors rather than destructuring
    // `Full`, so it needs no dead catch-all and borrows instead of cloning.
    // Each key's elision still has to track the matching `skip_serializing_if`
    // on the spec; a field added to the variant needs one more `if` here.
    match spec {
        McpServerSpec::Short(command) => string_array(command),
        spec => {
            let mut table = toml_edit::InlineTable::new();
            if let Some(command) = spec.command() {
                table.insert("command", string_array(command));
            }
            if !spec.env().is_empty() {
                table.insert("env", raw_table(spec.env()));
            }
            if let Some(sidecar) = spec.sidecar() {
                table.insert("sidecar", sidecar.into());
            }
            if let Some(image) = spec.image() {
                table.insert("image", image.into());
            }
            let args = spec.args();
            if !args.is_empty() {
                table.insert("args", string_array(args));
            }
            let view = spec.view();
            if !view.is_none() {
                table.insert("view", view.as_str().into());
            }
            if let Some(secs) = spec.call_timeout_secs() {
                // In range by validation, so well inside an `i64`.
                table.insert("call-timeout-secs", (secs as i64).into());
            }
            if let Some(url) = spec.url() {
                table.insert("url", url.into());
            }
            if !spec.headers().is_empty() {
                table.insert("headers", raw_table(spec.headers()));
            }
            if let Some(anchor) = spec.trust_anchor() {
                table.insert("trust-anchor", anchor.to_string_lossy().as_ref().into());
            }
            if !spec.trust().is_default() {
                table.insert("trust", spec.trust().as_str().into());
            }
            if let Some(allow) = spec.allow_stateless() {
                table.insert("allow-stateless", allow.into());
            }
            toml_edit::Value::InlineTable(table)
        }
    }
}

fn log_waiter_result(
    result: std::result::Result<
        std::result::Result<rmcp::service::QuitReason, tokio::task::JoinError>,
        tokio::task::JoinError,
    >,
) {
    match result {
        Ok(Ok(reason)) => {
            tracing::debug!(
                target: "outrig::cli::mcp",
                "rmcp service exited: {reason:?}"
            );
        }
        Ok(Err(join_err)) => {
            tracing::warn!(
                target: "outrig::cli::mcp",
                "rmcp dispatcher join error: {join_err}"
            );
        }
        Err(join_err) => {
            tracing::warn!(
                target: "outrig::cli::mcp",
                "rmcp waiter join error: {join_err}"
            );
        }
    }
}

struct StartupBanner<'a> {
    container_name: &'a str,
    /// The session fell through to outrig's built-in default image-config.
    builtin_default: bool,
    image_tag: &'a ImageTag,
    config_banner: &'a str,
    workspace: Option<(&'a Path, &'a Path)>,
    container_pod_name: &'a str,
    per_server_counts: &'a [(String, usize)],
    public_names: &'a [String],
    session_id: &'a str,
    attached: bool,
    transport: &'a str,
}

fn print_banner(banner: StartupBanner<'_>) {
    eprint_best_effort(format_args!("{}", render_banner(banner)));
}

/// Split from `print_banner` for the same reason as `run`'s: the built-in
/// default marker is a claim `doc/usage/mcp.md` makes, and a banner that only
/// reaches stderr cannot be asserted on.
fn render_banner(banner: StartupBanner<'_>) -> String {
    let mut buf = String::new();
    let _ = writeln!(
        buf,
        "{}",
        crate::builtin_image::banner_image_config_row(
            banner.container_name,
            banner.builtin_default
        )
    );
    let _ = writeln!(buf, "[outrig] image:             {}", banner.image_tag);
    buf.push_str(banner.config_banner);
    buf.push_str(&super::startup_banner::workspace_row(banner.workspace));
    let container_action = if banner.attached {
        "attached"
    } else {
        "started"
    };
    let _ = writeln!(
        buf,
        "[outrig] container {container_action}: {}",
        banner.container_pod_name
    );
    for (name, count) in banner.per_server_counts {
        let plural = if *count == 1 { "tool" } else { "tools" };
        let _ = writeln!(buf, "[outrig] mcp {name}: initialized ({count} {plural})");
    }
    let names_joined = banner
        .public_names
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(buf, "[outrig] tools available: {names_joined}");
    let _ = writeln!(buf, "[outrig] session id: {}", banner.session_id);
    let _ = writeln!(buf, "[outrig] transport: {}", banner.transport);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_banner_names_config_and_workspace_between_image_and_container() {
        let banner = render_test_banner("rust-dev", false);
        assert!(banner.contains(concat!(
            "[outrig] image:             outrig/session:abc123\n",
            "[outrig] config:            /repo/.agents/outrig/config.toml (+ /home/me/.outrig/config.toml)\n",
            "[outrig] workspace:         /host/project -> /src (rw)\n",
            "[outrig] container started: outrig-session-abc123\n",
        )), "{banner}");
    }

    fn render_test_banner(container_name: &str, builtin_default: bool) -> String {
        let image_tag = ImageTag::new("outrig/session:abc123");
        render_banner(StartupBanner {
            container_name,
            builtin_default,
            image_tag: &image_tag,
            config_banner: "[outrig] config:            /repo/.agents/outrig/config.toml (+ /home/me/.outrig/config.toml)\n",
            workspace: Some((Path::new("/host/project"), Path::new("/src"))),
            container_pod_name: "outrig-session-abc123",
            per_server_counts: &[("fs".to_string(), 3)],
            public_names: &["fs__read_file".to_string()],
            session_id: "20260921T101112-abc1",
            attached: false,
            transport: "stdio",
        })
    }

    /// `doc/usage/mcp.md` promises that `outrig mcp` with no image named falls
    /// through to the built-in default rather than failing, and marks it. The
    /// page said the opposite until the claim got a test.
    #[test]
    fn the_banner_marks_only_an_outrig_supplied_image_config() {
        let supplied = render_test_banner("outrig-default", true);
        assert!(
            supplied.contains("[outrig] image-config:  outrig-default (built-in default)\n"),
            "banner should mark the built-in default: {supplied}"
        );

        let configured = render_test_banner("rust-dev", false);
        assert!(
            !configured.contains("built-in default"),
            "a configured image-config is not the built-in default: {configured}"
        );
    }

    #[test]
    fn the_attached_banner_does_not_claim_a_read_write_mount() {
        let banner = render_banner(StartupBanner {
            container_name: "rust-dev",
            builtin_default: false,
            image_tag: &ImageTag::new("outrig/session:abc123"),
            config_banner: "[outrig] config:            none\n",
            workspace: None,
            container_pod_name: "existing",
            per_server_counts: &[],
            public_names: &[],
            session_id: "test",
            attached: true,
            transport: "stdio",
        });
        assert!(
            banner.contains(concat!(
                "[outrig] config:            none\n",
                "[outrig] workspace:         not inspected (attached container)\n",
                "[outrig] container attached: existing\n",
            )),
            "{banner}"
        );
        assert!(!banner.contains("(rw)"), "{banner}");
    }

    #[test]
    fn parse_listen_addr_accepts_tcp_socket_addr() {
        let parsed = parse_listen_addr("127.0.0.1:7331").expect("parse listen addr");
        assert_eq!(
            parsed,
            ListenAddr::Tcp("127.0.0.1:7331".parse().expect("socket addr"))
        );
    }

    #[test]
    fn parse_listen_addr_accepts_unix_prefix() {
        let parsed = parse_listen_addr("unix:/tmp/outrig.sock").expect("parse listen addr");
        assert_eq!(parsed, ListenAddr::Unix(PathBuf::from("/tmp/outrig.sock")));
    }

    #[test]
    fn parse_listen_addr_rejects_missing_port() {
        let err = parse_listen_addr("127.0.0.1").expect_err("missing port should fail");
        assert!(
            err.contains("HOST:PORT"),
            "error should explain accepted forms: {err}"
        );
    }

    #[test]
    fn mcp_args_parse_listen_flag() {
        let args =
            McpArgs::try_parse_from(["mcp", "--listen", "127.0.0.1:7331"]).expect("arg parses");
        assert_eq!(
            args.listen,
            Some(ListenAddr::Tcp(
                "127.0.0.1:7331".parse().expect("socket addr")
            ))
        );
    }

    #[test]
    fn mcp_args_parse_volume_flag() {
        let args = McpArgs::try_parse_from(["mcp", "--volume", "/h:/c:rw"]).expect("arg parses");
        assert_eq!(args.volume.len(), 1);
        assert_eq!(args.volume[0].container, std::path::PathBuf::from("/c"));
    }

    #[test]
    fn show_merged_includes_url_servers() {
        let plan = plan_from_toml(
            r#"
[images.x.mcp]
docs = { url = "https://docs.example.com/mcp", headers = { X-Token = "${TOKEN}" } }
"#,
        );
        let rendered = render_merged_mcp(&plan);
        assert!(rendered.contains("# docs: url (config.toml)"), "{rendered}");
        assert!(rendered.contains("https://docs.example.com/mcp"));
        assert!(rendered.contains("${TOKEN}"));
    }

    #[test]
    fn show_merged_serializes_view_primary_and_elides_default() {
        let with_view = McpServerSpec::entrypoint("docker.io/mcp/filesystem:latest")
            .with_args(["/workspace"])
            .with_view(outrig::config::SidecarView::Primary);
        let rendered = spec_to_toml_value(&with_view).to_string();
        assert!(
            rendered.contains("view = \"primary\""),
            "view=primary should serialize: {rendered}"
        );

        let default_view = McpServerSpec::entrypoint("img");
        let rendered = spec_to_toml_value(&default_view).to_string();
        assert!(
            !rendered.contains("view"),
            "default view should be elided: {rendered}"
        );
    }

    /// A server's own deadline is an override, so a copied-out entry has to
    /// keep it -- and one that declares none must not gain a value it never
    /// set, or it would stop following the session's.
    #[test]
    fn show_merged_carries_a_declared_call_timeout_and_elides_an_unset_one() {
        let plan = plan_from_toml(
            r#"
[images.x.mcp]
build = { command = ["cargo-mcp"], call-timeout-secs = 1800 }
fs    = { command = ["mcp-fs"] }
"#,
        );

        let rendered = render_merged_mcp(&plan);
        assert!(
            rendered.contains(r#"build = { command = ["cargo-mcp"], call-timeout-secs = 1800 }"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"fs = { command = ["mcp-fs"] }"#),
            "{rendered}"
        );
        let reparsed: std::collections::BTreeMap<
            String,
            std::collections::BTreeMap<String, McpServerSpec>,
        > = toml::from_str(&rendered).expect("rendered output parses as config");
        assert_eq!(reparsed["mcp"]["build"].call_timeout_secs(), Some(1800));
        assert_eq!(reparsed["mcp"]["fs"].call_timeout_secs(), None);
    }

    /// A plan built exactly the way production builds it: parse a whole
    /// config (sidecar blocks are top-level) and run `plan_from_config` on
    /// its `x` image-config.
    fn plan_from_toml(image_block_body: &str) -> SessionMcpPlan {
        let cfg: outrig::config::Config = toml::from_str(&format!(
            "[images.x]\ndockerfile = \"D\"\ncontext = \".\"\n{image_block_body}"
        ))
        .expect("config parses");
        outrig::container::sidecar::plan_from_config(&cfg, &cfg.images["x"])
    }

    #[test]
    fn render_merged_mcp_shows_placement_comments_and_inline_specs() {
        let plan = plan_from_toml(
            r#"
[sidecars.tools]
image = "mcp-tools"

[images.x.mcp]
fs     = ["mcp-fs", "/w"]
search = { command = ["mcp-search"], sidecar = "tools" }
"#,
        );

        let rendered = render_merged_mcp(&plan);
        let expected = concat!(
            "[mcp]\n",
            "# fs: primary (config.toml)\n",
            "fs = [\"mcp-fs\", \"/w\"]\n",
            "# search: sidecar \"tools\" (config.toml)\n",
            "search = { command = [\"mcp-search\"], sidecar = \"tools\" }\n",
        );
        assert_eq!(rendered, expected);
        // The document (comments stripped by the parser) is valid config TOML.
        toml::from_str::<toml::Value>(&rendered).expect("rendered output parses as TOML");
    }

    #[test]
    fn render_merged_mcp_marks_manual_and_anonymous_sidecars() {
        let plan = plan_from_toml(
            r#"
[sidecars.lint]
image = "mcp-lint-img"
start = "manual"

[images.x.mcp]
lint = { command = ["mcp-lint"], env = { TOKEN = "${LINT_TOKEN}" }, sidecar = "lint" }
"#,
        );
        let rendered = render_merged_mcp(&plan);
        assert!(
            rendered.contains("# lint: sidecar \"lint\" (manual, not started) (config.toml)"),
            "manual sidecars should be marked: {rendered}"
        );
        assert!(
            rendered.contains("env = { TOKEN = \"${LINT_TOKEN}\" }"),
            "env refs should render in ${{VAR}} form: {rendered}"
        );

        // Anonymous placement comes from an inline `image` key.
        let plan = plan_from_toml(
            r#"
[images.x.mcp]
grep = { command = ["mcp-grep"], image = "ghcr.io/example/mcp-grep:1" }
"#,
        );
        let rendered = render_merged_mcp(&plan);
        assert!(
            rendered.contains("# grep: anonymous sidecar (image ghcr.io/example/mcp-grep:1)"),
            "anonymous sidecars should name their image: {rendered}"
        );
    }

    /// `args` survives the render as an inline table, so a `Full` entry never
    /// collapses into the bare-array `Short` shape that means "primary".
    #[test]
    fn render_merged_mcp_carries_entrypoint_args() {
        let plan = plan_from_toml(
            r#"
[sidecars.serve]
image = "docker.io/mcp/filesystem:latest"
args  = ["/from-block"]

[images.x.mcp]
inline = { image = "ghcr.io/example/mcp-fetch:2", args = ["/from-entry"] }
named  = { sidecar = "serve" }
"#,
        );

        let rendered = render_merged_mcp(&plan);
        let expected = concat!(
            "[mcp]\n",
            "# inline: anonymous sidecar (image ghcr.io/example/mcp-fetch:2) (config.toml)\n",
            "inline = { image = \"ghcr.io/example/mcp-fetch:2\", args = [\"/from-entry\"] }\n",
            "# named: sidecar \"serve\" (config.toml)\n",
            "named = { sidecar = \"serve\" }\n",
        );
        assert_eq!(rendered, expected);
        toml::from_str::<toml::Value>(&rendered).expect("rendered output parses as TOML");
    }

    #[test]
    fn render_merged_mcp_empty_plan_is_bare_header() {
        assert_eq!(render_merged_mcp(&SessionMcpPlan::default()), "[mcp]\n");
    }

    /// A handler with nothing behind it: every method is rmcp's default. The
    /// `Origin` gate runs in the transport, ahead of any dispatch, so what the
    /// handler would answer does not enter into it -- and a test that reaches
    /// the handler at all has proven the request was let through.
    #[derive(Clone)]
    struct BareHandler;

    impl rmcp::ServerHandler for BareHandler {}

    /// The bound endpoint of an `outrig mcp --listen 127.0.0.1:0` server,
    /// configured exactly as production configures it. The server is a task;
    /// it stops when `ct` is cancelled.
    async fn serve_loopback(ct: CancellationToken) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let bound = ListenAddr::Tcp(listener.local_addr().expect("local addr"));
        let endpoint = listen_endpoint(&bound);
        let router = streamable_http_router(
            BareHandler,
            &bound,
            ct.child_token(),
            Arc::new(LocalSessionManager::default()),
        );
        let shutdown = http_shutdown(ct);
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        endpoint
    }

    /// An `initialize` POST, carrying `origin` when one is given.
    async fn post_initialize(
        client: &reqwest::Client,
        endpoint: &str,
        origin: Option<&str>,
    ) -> reqwest::StatusCode {
        let mut request = client
            .post(endpoint)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": { "name": "outrig-test", "version": "1.0.0" }
                    }
                })
                .to_string(),
            );
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        request.send().await.expect("POST initialize").status()
    }

    /// The MCP transport spec says a local HTTP server MUST validate `Origin`.
    /// rmcp's default allowlist is empty, which disables the check rather than
    /// failing it closed, so every origin reached the proxy -- a page's
    /// included, the moment anything upstream relaxes the content-type rule
    /// that currently forces a preflight. A page claiming an origin that is
    /// not this endpoint is now refused before dispatch (#372).
    #[tokio::test]
    async fn a_listener_refuses_a_cross_origin_page_and_serves_a_client_that_sends_no_origin() {
        let ct = CancellationToken::new();
        let endpoint = serve_loopback(ct.clone()).await;
        let client = reqwest::Client::new();

        // Every non-browser MCP client -- an editor, a CLI, rmcp's own HTTP
        // transport -- sends no `Origin` at all, and must go on working.
        assert!(
            post_initialize(&client, &endpoint, None).await.is_success(),
            "a request with no Origin is not a browser's and must be served"
        );

        // Same-origin: the page is this endpoint's own.
        let self_origin = endpoint
            .strip_suffix("/mcp")
            .expect("endpoint ends in /mcp")
            .to_string();
        assert!(
            post_initialize(&client, &endpoint, Some(&self_origin))
                .await
                .is_success(),
            "a page served by this listener is same-origin: {self_origin}"
        );

        for origin in [
            "http://evil.example",
            "https://evil.example",
            // Loopback is not a trust boundary: a page on another local port
            // is as cross-origin as one on the internet.
            "http://localhost:3000",
            "null",
        ] {
            assert_eq!(
                post_initialize(&client, &endpoint, Some(origin)).await,
                reqwest::StatusCode::FORBIDDEN,
                "cross-origin {origin} should be refused"
            );
        }

        ct.cancel();
    }

    /// A listener whose endpoint outrig cannot name -- a public bind behind
    /// whatever a reverse proxy publishes, a Unix socket with no URL at all --
    /// has no origin of its own, and the empty allowlist is enforced rather
    /// than waved through: every `Origin` is refused, while the header-free
    /// requests real clients send still pass.
    #[tokio::test]
    async fn a_public_bind_refuses_every_origin_and_still_serves_header_free_clients() {
        let ct = CancellationToken::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        // Configured as a public bind (no `Host` allowlist, no self origin)
        // but bound on loopback, which is what the test can reach.
        let public = ListenAddr::Tcp(format!("0.0.0.0:{port}").parse().expect("socket addr"));
        let router = streamable_http_router(
            BareHandler,
            &public,
            ct.child_token(),
            Arc::new(LocalSessionManager::default()),
        );
        let shutdown = http_shutdown(ct.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        let endpoint = format!("http://127.0.0.1:{port}/mcp");

        let client = reqwest::Client::new();
        assert!(
            post_initialize(&client, &endpoint, None).await.is_success(),
            "a request with no Origin must be served"
        );
        let own_address = format!("http://127.0.0.1:{port}");
        assert_eq!(
            post_initialize(&client, &endpoint, Some(&own_address)).await,
            reqwest::StatusCode::FORBIDDEN,
            "a listener outrig cannot name recognizes no origin as its own"
        );

        ct.cancel();
    }

    /// The origins a loopback listener recognizes as itself carry the port it
    /// is actually on. `--listen 127.0.0.1:0` asks the kernel for a port, so
    /// the list has to be derived from the bound address: derived from the
    /// requested one it would name port 0, which is no endpoint at all.
    #[test]
    fn a_loopback_listeners_self_origins_name_its_bound_port() {
        let bound = ListenAddr::Tcp("127.0.0.1:7331".parse().expect("socket addr"));
        assert_eq!(
            self_origins(&bound),
            vec![
                "http://localhost:7331".to_string(),
                "http://127.0.0.1:7331".to_string(),
                "http://[::1]:7331".to_string(),
            ]
        );
    }

    /// A public bind and a Unix socket are reached under names outrig never
    /// learns, so neither has an origin of its own to allow. The empty list is
    /// enforced rather than ignored, which is the whole point: it refuses
    /// every `Origin` instead of passing every one.
    #[test]
    fn a_listener_outrig_cannot_name_has_no_self_origin() {
        assert!(
            self_origins(&ListenAddr::Tcp(
                "0.0.0.0:7331".parse().expect("socket addr")
            ))
            .is_empty()
        );
        assert!(self_origins(&ListenAddr::Unix(PathBuf::from("/tmp/outrig.sock"))).is_empty());
    }

    #[test]
    fn listen_exposure_warning_only_for_non_loopback_tcp() {
        let loopback = ListenAddr::Tcp("127.0.0.1:7331".parse().expect("socket addr"));
        assert!(listen_exposure_warning(&loopback).is_none());

        let public = ListenAddr::Tcp("0.0.0.0:7331".parse().expect("socket addr"));
        let warning = listen_exposure_warning(&public).expect("warning");
        assert!(warning.contains("WARNING"));
        assert!(warning.contains("no built-in auth"));
        assert!(warning.contains("MCP tool surface"));

        let unix = ListenAddr::Unix(PathBuf::from("/tmp/outrig.sock"));
        assert!(listen_exposure_warning(&unix).is_none());
    }

    /// A's bind/listen gap must not look stale to B (#928). On a single-thread
    /// runtime the timed wait also proves contention does not block the executor.
    #[tokio::test]
    async fn unix_startup_preserves_a_bound_but_not_listening_socket() {
        use nix::sys::socket::{
            AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
        };
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::MetadataExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");
        let lock = lock_unix_startup(&path, Duration::ZERO)
            .await
            .expect("A locks");
        let sock = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .expect("socket");
        bind(sock.as_raw_fd(), &UnixAddr::new(&path).expect("addr")).expect("bind");
        let inode = std::fs::symlink_metadata(&path).expect("stat").ino();
        let err = start_unix_listener(&path, Duration::from_millis(20))
            .await
            .err()
            .expect("B must wait rather than clear A");
        assert!(
            err.to_string()
                .contains("timed out waiting for unix listen startup lock"),
            "{err}"
        );
        assert_eq!(std::fs::symlink_metadata(&path).expect("stat").ino(), inode);

        // A different socket does not wait for this one's startup.
        let other = start_unix_listener(&dir.path().join("other.sock"), Duration::ZERO)
            .await
            .expect("independent path");
        drop(other);
        listen(&sock, Backlog::MAXCONN).expect("listen");
        drop(lock);
        let err = start_unix_listener(&path, Duration::ZERO)
            .await
            .err()
            .expect("B must now see a live listener");
        assert!(
            err.to_string()
                .contains("already served by a running process"),
            "{err}"
        );
        assert_eq!(std::fs::symlink_metadata(&path).expect("stat").ino(), inode);
        let _client = std::os::unix::net::UnixStream::connect(&path).expect("A remains reachable");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_unix_starts_have_one_reachable_winner() {
        use std::os::unix::fs::MetadataExt as _;

        for stale in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("outrig.sock");
            if stale {
                drop(std::os::unix::net::UnixListener::bind(&path).expect("stale socket"));
            }
            let barrier = Arc::new(tokio::sync::Barrier::new(8));
            let mut starts = tokio::task::JoinSet::new();
            for _ in 0..8 {
                let (path, barrier) = (path.clone(), barrier.clone());
                starts.spawn(async move {
                    barrier.wait().await;
                    start_unix_listener(&path, Duration::from_secs(5)).await
                });
            }
            let mut winners = Vec::new();
            while let Some(result) = starts.join_next().await {
                match result.expect("startup task") {
                    Ok(listener) => winners.push(listener),
                    Err(err) => assert!(
                        err.to_string()
                            .contains("already served by a running process"),
                        "{err}"
                    ),
                }
            }
            assert_eq!(winners.len(), 1);
            let _client =
                std::os::unix::net::UnixStream::connect(&path).expect("connect to winner");
            tokio::time::timeout(Duration::from_secs(1), winners[0].listener.accept())
                .await
                .expect("reachable")
                .expect("accept");
            let lock_path = dir.path().join("outrig.sock.lock");
            let lock_inode = std::fs::metadata(&lock_path).expect("lock remains").ino();
            drop(winners);
            assert!(!path.exists(), "winner removes its own socket");
            // The persistent lock is reusable, including after refused starts.
            let next = start_unix_listener(&path, Duration::ZERO)
                .await
                .expect("restart");
            assert_eq!(
                std::fs::metadata(&lock_path).expect("lock remains").ino(),
                lock_inode
            );
            drop(next);
        }
    }

    #[tokio::test]
    async fn unix_startup_lock_refuses_symlinks_and_non_regular_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");
        let lock_path = dir.path().join("outrig.sock.lock");
        let target = dir.path().join("target");
        std::fs::write(&target, "untouched").expect("target");
        std::os::unix::fs::symlink(&target, &lock_path).expect("symlink");
        assert!(start_unix_listener(&path, Duration::ZERO).await.is_err());
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "untouched");
        std::fs::remove_file(&lock_path).expect("unlink");
        nix::unistd::mkfifo(
            &lock_path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .expect("fifo");
        let err = start_unix_listener(&path, Duration::ZERO)
            .await
            .err()
            .expect("refuse fifo");
        assert!(err.to_string().contains("not a regular file"), "{err}");
        assert!(!path.exists());
    }

    /// Run tests that change umask or raise signals alone in a fresh process;
    /// both are process-wide and must not affect the rest of the unit suite.
    fn isolated_unix_startup_test(name: &str) -> bool {
        const CHILD: &str = "OUTRIG_TEST_UNIX_STARTUP_CHILD";
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &format!("cli::mcp::tests::{name}"),
                "--nocapture",
            ])
            .env(CHILD, name)
            .output()
            .expect("isolated test");
        assert!(
            output.status.success(),
            "isolated test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[test]
    fn unix_startup_restarts_after_a_restrictive_umask() {
        if isolated_unix_startup_test("unix_startup_restarts_after_a_restrictive_umask") {
            return;
        }
        use nix::sys::stat::{Mode, umask};
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                for mask in [0o200, 0o400, 0o600, 0o777] {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let path = dir.path().join("outrig.sock");
                    let lock_path = dir.path().join("outrig.sock.lock");
                    let previous = umask(Mode::from_bits_truncate(mask));
                    let first = start_unix_listener(&path, Duration::from_secs(1)).await;
                    umask(previous);
                    let first = first.expect("first start under restrictive umask");
                    let inode = std::fs::metadata(&lock_path).expect("lock").ino();
                    assert_eq!(
                        std::fs::metadata(&lock_path)
                            .expect("lock")
                            .permissions()
                            .mode()
                            & 0o777,
                        0o600
                    );
                    drop(first);
                    // Reopen the persistent inode, both after changing the umask
                    // and with the original restrictive mask still in effect.
                    for restart_mask in [0o022, mask] {
                        let previous = umask(Mode::from_bits_truncate(restart_mask));
                        let next = start_unix_listener(&path, Duration::from_secs(1)).await;
                        umask(previous);
                        let next = next.expect("restart");
                        assert_eq!(std::fs::metadata(&lock_path).expect("lock").ino(), inode);
                        let _client =
                            std::os::unix::net::UnixStream::connect(&path).expect("reachable");
                        next.listener.accept().await.expect("accept");
                        drop(next);
                    }
                }
            });
    }

    #[test]
    fn unix_startup_ignores_an_unpublished_lock_left_by_a_crash() {
        if isolated_unix_startup_test("unix_startup_ignores_an_unpublished_lock_left_by_a_crash") {
            return;
        }
        use nix::sys::stat::{Mode, umask};
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let dir = tempfile::tempdir().expect("tempdir");
                let path = dir.path().join("outrig.sock");
                let lock_path = dir.path().join("outrig.sock.lock");
                let previous = umask(Mode::from_bits_truncate(0o777));
                // The state left if a creator dies before repairing its private
                // file: no destructor removes it, and it has no owner bits.
                let (orphan, orphan_path) = tempfile::Builder::new()
                    .prefix(".outrig-mcp-lock-")
                    .tempfile_in(dir.path())
                    .expect("private file")
                    .keep()
                    .expect("leave private file behind");
                assert_eq!(
                    orphan.metadata().expect("orphan").permissions().mode() & 0o777,
                    0
                );
                assert!(!lock_path.exists(), "an unfinished lock is not published");
                // The production initializer also leaves the final name
                // absent after permission repair. A crash on either side of
                // that repair cannot publish an inaccessible lock.
                let prepared = prepare_unix_startup_lock(dir.path()).expect("prepared candidate");
                assert_eq!(
                    prepared.as_file().metadata().expect("prepared").mode() & 0o777,
                    0o600
                );
                assert!(!lock_path.exists());
                let (_prepared_file, _prepared_path) =
                    prepared.keep().expect("abandon prepared file");
                let first = start_unix_listener(&path, Duration::from_secs(1)).await;
                umask(previous);
                drop(first.expect("the abandoned private inode cannot block startup"));
                let meta = std::fs::metadata(&lock_path).expect("published lock");
                assert_eq!(meta.permissions().mode() & 0o777, 0o600);
                assert_eq!(meta.nlink(), 1);
                assert_ne!(meta.ino(), orphan.metadata().expect("orphan").ino());
                assert_eq!(
                    std::fs::metadata(&orphan_path)
                        .expect("orphan unchanged")
                        .permissions()
                        .mode()
                        & 0o777,
                    0
                );
                drop(
                    start_unix_listener(&path, Duration::ZERO)
                        .await
                        .expect("restart"),
                );
            });
    }

    #[tokio::test]
    async fn unix_startup_refuses_existing_lock_collisions_without_modifying_them() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        for (hard_link, mode, contents) in [
            (true, 0o755, "unrelated executable"),
            (true, 0o600, ""),
            (false, 0o755, ""),
            (false, 0o600, "unrelated data"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("outrig.sock");
            let lock_path = dir.path().join("outrig.sock.lock");
            let target = if hard_link {
                dir.path().join("victim")
            } else {
                lock_path.clone()
            };
            std::fs::write(&target, contents).expect("victim");
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).expect("mode");
            if hard_link {
                std::fs::hard_link(&target, &lock_path).expect("hard link");
            }
            std::fs::write(&path, "socket path must not be prepared").expect("sentinel");
            let before = std::fs::metadata(&target).expect("before");
            let err = start_unix_listener(&path, Duration::ZERO)
                .await
                .err()
                .expect("collision refused");
            assert!(
                err.to_string().contains("outrig will not modify it"),
                "{err}"
            );
            let after = std::fs::metadata(&target).expect("after");
            assert_eq!(
                after.mode(),
                before.mode(),
                "collision must not chmod the victim"
            );
            assert_eq!(after.ino(), before.ino());
            assert_eq!(after.nlink(), before.nlink());
            assert_eq!(std::fs::read_to_string(&target).expect("victim"), contents);
            assert_eq!(
                std::fs::read_to_string(&path).expect("sentinel"),
                "socket path must not be prepared"
            );
        }
    }

    #[test]
    fn unix_startup_contention_is_interrupted_by_signals() {
        if isolated_unix_startup_test("unix_startup_contention_is_interrupted_by_signals") {
            return;
        }
        use crate::cli::signals::EndSignal;
        use crate::error::CliError;
        use nix::sys::signal::{Signal, raise};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                for (raised, expected) in [
                    (Signal::SIGINT, EndSignal::Interrupt),
                    (Signal::SIGTERM, EndSignal::Terminate),
                ] {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let path = dir.path().join("outrig.sock");
                    let held = lock_unix_startup(&path, Duration::ZERO)
                        .await
                        .expect("holder");
                    let mut signals = Signals::install().expect("signals");
                    let send = async {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        raise(raised).expect("raise");
                    };
                    let serving = serve_unix_http_transport(
                        axum::Router::new(),
                        &path,
                        CancellationToken::new(),
                        SessionMonitor::None,
                        &mut signals,
                    );
                    let (result, ()) =
                        tokio::join!(tokio::time::timeout(Duration::from_secs(1), serving), send,);
                    let err = result
                        .expect("signal cancels startup promptly")
                        .expect_err("interrupted");
                    assert!(
                        matches!(err, CliError::Interrupted(sig) if sig == expected),
                        "{err}"
                    );
                    assert_eq!(err.exit_code(), expected.exit_code());
                    assert!(!path.exists(), "cancelled startup did not bind");
                    drop(held);
                    drop(
                        start_unix_listener(&path, Duration::ZERO)
                            .await
                            .expect("lock remains reusable"),
                    );
                }
            });
    }

    /// A path whose socket nothing answers on is the ordinary case -- a prior
    /// `outrig mcp` that was killed -- and the new listener takes the name.
    #[tokio::test]
    async fn a_socket_nothing_listens_on_is_cleared() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");

        // Bound, never listened on, and the listener dropped: the file stays,
        // and connecting to it is refused exactly as it is for a socket whose
        // process is gone.
        drop(std::os::unix::net::UnixListener::bind(&path).expect("bind"));
        assert!(path.exists(), "the socket file outlives its listener");

        prepare_unix_socket(&path).expect("a socket with no listener is cleared");
        assert!(!path.exists(), "the stale socket should have been removed");
    }

    /// A listener that has stopped accepting and filled its backlog answers a
    /// connect with `EAGAIN` rather than refusing it. A blocking probe waits
    /// for that one forever, on the runtime thread, with the container and
    /// backing MCPs already up and no signal handler yet able to advance
    /// teardown -- so the probe is nonblocking, and `EAGAIN` is read as the
    /// evidence of a live server that it is.
    #[tokio::test]
    async fn a_listener_with_a_full_backlog_is_refused_rather_than_waited_on() {
        use nix::sys::socket::{
            AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
        };
        use std::os::fd::AsRawFd as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");

        // The smallest backlog the kernel will take, and nothing ever accepts.
        let addr = UnixAddr::new(&path).expect("addr");
        let server = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .expect("socket");
        bind(server.as_raw_fd(), &addr).expect("bind");
        listen(&server, Backlog::new(0).expect("backlog")).expect("listen");

        // Fill it: one queued connection is enough to make the next `EAGAIN`.
        // These are nonblocking for the same reason the probe is -- a blocking
        // connect here would hang this test on the very syscall it is about.
        let _queued: Vec<_> = (0..2)
            .map(|_| {
                let client = socket(
                    AddressFamily::Unix,
                    SockType::Stream,
                    SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
                    None,
                )
                .expect("client socket");
                let _ = nix::sys::socket::connect(client.as_raw_fd(), &addr);
                client
            })
            .collect();

        // The assertion is as much that this returns at all as what it says.
        let probe = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking({
                let path = path.clone();
                move || prepare_unix_socket(&path)
            }),
        )
        .await
        .expect("the probe must not block on a listener that never accepts")
        .expect("probe task");

        let err = probe.expect_err("a listener that is not accepting still holds the path");
        assert!(
            err.to_string().contains("outrig will not replace it"),
            "an unanswered probe must refuse rather than clear: {err}"
        );
        assert!(
            path.exists(),
            "the live listener's socket must still be there"
        );
    }

    /// The fault from #374: a second `outrig mcp --listen unix:<same path>`
    /// used to unlink the first one's socket and bind its own. The first kept
    /// running -- container and backing MCPs alive -- reachable by nothing,
    /// and its clients were silently rehomed onto the second.
    #[tokio::test]
    async fn a_socket_a_live_process_serves_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");

        let err = prepare_unix_socket(&path).expect_err("a served socket must not be displaced");
        let rendered = err.to_string();
        assert!(
            rendered.contains("already served by a running process"),
            "error should name the cause: {rendered}"
        );
        assert!(
            rendered.contains("--listen"),
            "error should say what to do instead: {rendered}"
        );
        assert!(
            path.exists(),
            "the live listener's socket must still be there"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn a_listen_path_that_is_not_a_socket_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("regular-file");
        std::fs::write(&path, b"not a socket").expect("write");

        let err = prepare_unix_socket(&path).expect_err("a regular file must be refused");
        assert!(
            err.to_string().contains("is not a socket"),
            "{}",
            err.to_string()
        );
        assert!(path.exists(), "the file must be left alone");
    }

    #[tokio::test]
    async fn a_free_listen_path_needs_no_clearing() {
        let dir = tempfile::tempdir().expect("tempdir");
        prepare_unix_socket(&dir.path().join("outrig.sock")).expect("an unused path is ready");

        let missing = dir.path().join("nope").join("outrig.sock");
        let err = prepare_unix_socket(&missing).expect_err("a missing parent must be refused");
        assert!(
            err.to_string().contains("parent directory does not exist"),
            "{}",
            err.to_string()
        );
    }

    /// The socket's permissions are the only thing standing between a
    /// `unix:` listener and the container's tool surface, so they do not get
    /// to follow the umask. `UnixListener::bind` creates the socket `0777`
    /// and publishes `0777 & !umask` -- `0775` under the common `002`, which
    /// hands every group member the tools (#374).
    #[tokio::test]
    async fn the_listen_socket_is_owner_only_whatever_the_umask_is() {
        use std::os::unix::fs::PermissionsExt as _;

        use nix::sys::stat::{Mode, umask};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");

        // Process-global, so it is restored before anything is asserted.
        let previous = umask(Mode::empty());
        let bound = bind_unix_listener(&path);
        umask(previous);
        let listener = bound.expect("bind");

        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, UNIX_SOCKET_MODE, "socket mode is {mode:o}, want 0600");

        // Owner-only is not the same as unusable: this user still connects.
        let client = std::os::unix::net::UnixStream::connect(&path).expect("connect");
        listener.listener.accept().await.expect("accept");
        drop(client);
    }

    /// `chmod(2)` by name re-resolves the path and follows symlinks. In a
    /// directory another user can write -- `/tmp` without its sticky bit --
    /// they can swap the entry between `bind(2)` and the chmod and have
    /// outrig apply `0600` to a file of their choosing, stripping the search
    /// bits off a directory or the execute bit off a binary for good. The
    /// mode goes through a handle pinned with `O_NOFOLLOW` instead, so a swap
    /// is refused rather than followed.
    #[tokio::test]
    async fn a_swapped_listen_entry_is_refused_rather_than_chmodded() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");

        // The file an attacker would be aiming at: a directory nothing should
        // take the search bits off.
        let victim = dir.path().join("victim");
        std::fs::create_dir(&victim).expect("victim dir");
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        // Stand where `bind` leaves the path, then swap the entry for a link
        // at the victim -- what a writable parent directory allows.
        std::os::unix::net::UnixListener::bind(&path).expect("bind");
        std::fs::remove_file(&path).expect("unlink");
        std::os::unix::fs::symlink(&victim, &path).expect("symlink");

        let err = restore_socket_mode(&path).expect_err("a swapped entry must be refused");
        assert!(
            err.to_string().contains("stopped being the socket"),
            "error should name what happened: {err}"
        );

        let mode = std::fs::metadata(&victim)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o755,
            "the victim's mode must be untouched, is {mode:o}"
        );
    }

    /// The listener owns the name it bound: dropping it takes the socket file
    /// with it, so the next run finds a free path rather than a stale one.
    #[tokio::test]
    async fn dropping_the_listener_removes_its_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");

        let listener = bind_unix_listener(&path).expect("bind");
        assert!(path.exists());
        drop(listener);
        assert!(!path.exists(), "the socket file should be gone");
    }

    /// A socket bound at the same path after this one was removed belongs to
    /// someone else, and closing this listener must not take it (#911).
    #[tokio::test]
    async fn dropping_the_listener_leaves_a_socket_that_replaced_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");

        let listener = bind_unix_listener(&path).expect("bind");
        std::fs::remove_file(&path).expect("unlink");
        let replacement = std::os::unix::net::UnixListener::bind(&path).expect("rebind");

        drop(listener);
        assert!(path.exists(), "the replacement's socket must survive");
        std::os::unix::net::UnixStream::connect(&path).expect("the replacement is reachable");
        drop(replacement);
    }

    /// The race in #911, end to end: a server draining a request after
    /// shutdown has already given up its name, so a second server can take
    /// the path, and the first one finishing does not cut the second off.
    #[tokio::test]
    async fn a_draining_server_gives_up_its_socket_to_the_next_one() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outrig.sock");

        let release = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let router = axum::Router::new().route(
            "/slow",
            axum::routing::get({
                let release = release.clone();
                let entered = entered.clone();
                move || async move {
                    entered.notify_one();
                    release.notified().await;
                    "done"
                }
            }),
        );

        let ct = CancellationToken::new();
        let listener = bind_unix_listener(&path).expect("bind");
        let first = tokio::spawn(
            axum::serve(listener, router)
                .with_graceful_shutdown(http_shutdown(ct.clone()))
                .into_future(),
        );

        // Hold a request open so the shutdown has something to drain.
        let mut client = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect");
        client
            .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");
        entered.notified().await;

        ct.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a stopping server should give up its name before draining");
        assert!(!first.is_finished(), "the first server is still draining");

        // The second server starts in the drain window.
        prepare_unix_socket(&path).expect("the path is free");
        let second = bind_unix_listener(&path).expect("second bind");

        release.notify_one();
        let mut response = Vec::new();
        client
            .read_to_end(&mut response)
            .await
            .expect("read response");
        assert!(
            String::from_utf8_lossy(&response).contains("done"),
            "the drained request still completes"
        );
        first.await.expect("join").expect("first server");

        assert!(
            path.exists(),
            "the second server's socket must survive the first"
        );
        let _client = std::os::unix::net::UnixStream::connect(&path).expect("connect to second");
        second
            .listener
            .accept()
            .await
            .expect("the second server is reachable");
    }
}
