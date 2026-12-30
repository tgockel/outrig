//! Shared test helpers across integration tests. Cargo treats files in
//! `tests/` as test binaries; subdirectories with `mod.rs` are
//! conventional shared modules (no phantom `common` test binary).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};

use outrig::config::ImageConfig;
use outrig_cli::init::prompt::TerminalPrompt;
use outrig_cli::session::{Session, SessionId};

/// Build-source `ImageConfig` for a fixture directory that holds a
/// `Dockerfile` -- the shape nearly every `ensure_image` test wants.
///
/// Shared so this crate's gated test binaries name the shape once. Since
/// `ImageConfig` is `#[non_exhaustive]`, `tests/` cannot spell the literal at
/// all; the constructor is the whole construction path from out here.
#[allow(dead_code)]
pub fn fixture_build_config() -> ImageConfig {
    ImageConfig::from_dockerfile("Dockerfile", ".")
}

/// Install a best-effort tracing subscriber for integration tests that
/// surface process output under `--nocapture`.
#[allow(dead_code)]
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

/// Scaffolding selected primary-view servers requires an embedded launcher.
/// Keep these integration tests honest on supported builds without one;
/// the refusal path has separate coverage rather than an expected success.
#[allow(dead_code)]
pub fn has_enter() -> bool {
    let available = outrig::container::enter::is_available();
    if !available {
        eprintln!("skipping launcher-dependent case: this build has no outrig-enter");
    }
    available
}

/// `TerminalPrompt` wired to in-memory `tokio::io::duplex` streams so
/// tests can replay scripted stdin and inspect stderr.
#[allow(dead_code)]
pub type ScriptedPrompt = TerminalPrompt<BufReader<DuplexStream>, DuplexStream>;

/// Build a `TerminalPrompt` whose stdin replays `script` (closed
/// immediately afterwards so EOF surfaces correctly) and whose stderr
/// is captured into the returned `DuplexStream`.
#[allow(dead_code)]
pub async fn scripted_prompt(script: &[u8]) -> (ScriptedPrompt, DuplexStream) {
    const BUF: usize = 4096;
    let (mut stdin_w, stdin_r) = duplex(BUF);
    let (stderr_w, stderr_r) = duplex(BUF);
    stdin_w.write_all(script).await.unwrap();
    drop(stdin_w);
    (
        TerminalPrompt::new(BufReader::new(stdin_r), stderr_w),
        stderr_r,
    )
}

/// Build a `Session` with sane defaults suitable for both the in-flight
/// (`ended_at: None`) and finished (`ended_at: Some`) cases. Callers
/// override fields as needed.
#[allow(dead_code)]
pub fn sample_session(id: &SessionId) -> Session {
    Session {
        id: id.clone(),
        started_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        ended_at: None,
        container_name: format!("outrig-{}", id.as_str()),
        sidecar_container_names: Vec::new(),
        image_tag: "outrig/test:abc123".to_string(),
        image_config_name: Some("coding".to_string()),
        agent_name: Some("default".to_string()),
        working_dir: PathBuf::from("/some/repo"),
        session_dir: PathBuf::new(),
        exit_code: None,
        link_target: None,
    }
}

/// What a session writes into its directory beside `session.json`: a log
/// under `logs/`, and the `outrig-enter` launcher a `view = "primary"` sidecar
/// runs.
#[allow(dead_code)]
pub fn write_outrig_entries(dir: &Path) {
    std::fs::create_dir_all(dir.join("logs")).expect("mkdir logs");
    std::fs::write(dir.join("logs/fs.stderr"), b"server stderr\n").expect("write log");
    std::fs::write(dir.join("outrig-enter"), b"\x7fELF").expect("write launcher");
}

/// Files a session directory holds beside what outrig itself writes there:
/// the page `scripts/render-session.py` renders, and a directory of anything
/// else put there after the session started.
#[allow(dead_code)]
pub fn write_other_files(dir: &Path) {
    std::fs::write(dir.join("report.html"), b"<!doctype html>\n").expect("write report");
    std::fs::create_dir_all(dir.join("notes")).expect("mkdir notes");
    std::fs::write(dir.join("notes/todo.md"), b"- look at this\n").expect("write note");
}

/// The mcp-fs fixture: a `Dockerfile` whose image carries
/// `mcp-server-filesystem`, the server the e2e tests drive.
#[allow(dead_code)]
pub fn fixture_mcp_fs_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("outrig-cli is under crates/")
        .join("outrig/tests/fixtures/mcp-fs")
}

/// Ceiling for an e2e wait on a live `outrig` process or on podman.
#[allow(dead_code)]
pub const E2E_TIMEOUT: Duration = Duration::from_secs(120);

/// Wait for a stderr line starting with `prefix`, and return the rest of it,
/// trimmed.
#[allow(dead_code)]
pub async fn wait_for_stderr_value(stderr: Arc<Mutex<String>>, prefix: &str) -> String {
    tokio::time::timeout(E2E_TIMEOUT, async {
        loop {
            {
                let snapshot = stderr.lock().unwrap().clone();
                if let Some(value) = snapshot
                    .lines()
                    .find_map(|line| line.strip_prefix(prefix).map(str::trim))
                {
                    return value.to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stderr lacked {prefix:?}: {}", stderr.lock().unwrap()))
}

/// The names of every container, running or not, that `filter` selects.
#[allow(dead_code)]
pub async fn podman_names(filter: &str) -> Vec<String> {
    let out = tokio::process::Command::new("podman")
        .args(["ps", "-a", "--filter", filter, "--format", "{{.Names}}"])
        .output()
        .await
        .expect("podman ps");
    parse_podman_names(&out)
}

/// Interpret a `podman ps` result only when the query succeeded.
#[allow(dead_code)]
pub fn parse_podman_names(out: &Output) -> Vec<String> {
    assert!(
        out.status.success(),
        "podman ps failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .filter(|l| !l.is_empty())
        .collect()
}

/// Wait until no container by any of `names` exists.
#[allow(dead_code)]
pub async fn wait_until_gone(names: &[String]) {
    tokio::time::timeout(E2E_TIMEOUT, async {
        loop {
            let mut alive = Vec::new();
            for name in names {
                let found = podman_names(&format!("name={name}")).await;
                alive.extend(found);
            }
            if alive.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("containers {names:?} were not reaped within {E2E_TIMEOUT:?}"));
}

/// Drain `reader` line-by-line, mirroring each line to the test runner's
/// stderr (so a hang dumps everything-so-far) and into the shared `sink`
/// buffer for later assertions. `label` distinguishes which stream a line
/// came from in the mirrored output.
#[allow(dead_code)]
pub async fn stream_lines<R>(reader: R, sink: Arc<Mutex<String>>, label: &'static str)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                eprintln!("[child {label}] {}", line.trim_end_matches('\n'));
                sink.lock().unwrap().push_str(&line);
            }
            Err(_) => break,
        }
    }
}

// ---- scripted HTTP mock ---------------------------------------------------
//
// A local stand-in for an LLM provider's HTTP endpoint: bind an ephemeral
// loopback port, answer a scripted list of canned responses in order, and
// record what each request actually carried. Enough HTTP/1.1 to satisfy
// `reqwest`, and no more.
//
// Shared because asserting on the *request* is how a provider integration
// proves it speaks the right wire format without a paid account. The e2e
// smoke tests still carry their own older copies of this shape.

/// One request as the mock saw it, before any client library is asked to
/// interpret it.
#[allow(dead_code)]
#[derive(Debug)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    /// Header names lowercased. HTTP header names are case-insensitive, so
    /// pinning a particular casing would pin the wrong thing.
    pub headers: Vec<(String, String)>,
    pub body: serde_json::Value,
}

impl RecordedRequest {
    /// The value of `name` (lowercase), or `None` if the request had no such
    /// header -- which is itself worth asserting.
    #[allow(dead_code)]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The conversation the request carried. OpenAI's chat completions and
    /// Anthropic's messages both send it as a top-level `messages` array.
    #[allow(dead_code)]
    pub fn messages(&self) -> &[serde_json::Value] {
        self.body["messages"].as_array().expect("a messages array")
    }

    /// The role of each of [`Self::messages`], in order: what an endpoint that
    /// requires alternating roles checks.
    #[allow(dead_code)]
    pub fn roles(&self) -> Vec<&str> {
        self.messages()
            .iter()
            .map(|message| message["role"].as_str().unwrap_or_default())
            .collect()
    }
}

/// One canned response. Status is separate from body so a script can put a
/// transient failure ahead of a success, and `headers` carries the response
/// headers that drive client behavior -- `Retry-After`, most usefully.
#[allow(dead_code)]
#[derive(Clone)]
pub struct CannedResponse {
    pub status: u16,
    pub body: serde_json::Value,
    /// Extra response headers, emitted verbatim. `Content-Type`,
    /// `Content-Length`, and `Connection` are always sent and are not listed
    /// here.
    pub headers: Vec<(String, String)>,
    /// Answer nothing at all; see [`Self::held`].
    pub held: bool,
}

impl CannedResponse {
    #[allow(dead_code)]
    pub fn ok(body: serde_json::Value) -> Self {
        Self::status(200, body)
    }

    #[allow(dead_code)]
    pub fn status(status: u16, body: serde_json::Value) -> Self {
        Self {
            status,
            body,
            headers: Vec::new(),
            held: false,
        }
    }

    /// A request the mock records and never answers, holding the connection
    /// open until the client gives up on it: a model call still in flight,
    /// which is where a test drops a turn to do what Ctrl-C does.
    #[allow(dead_code)]
    pub fn held() -> Self {
        Self {
            held: true,
            ..Self::status(0, serde_json::Value::Null)
        }
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// Start a mock HTTP server on an ephemeral loopback port. Returns its
/// address and the channel on which every request arrives.
///
/// The server answers `script` in order, one response per connection. Past
/// the end of the script it repeats the last entry rather than hanging, so an
/// unexpected extra request fails a count assertion instead of a timeout. A
/// `GET` -- the probe for a model's context window, which a session with no
/// `context-window` makes before its first call -- is answered 404 on its
/// own, neither recorded nor counted against the script, so the script is the
/// session's calls alone.
#[allow(dead_code)]
pub async fn start_mock_http(
    script: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock local_addr");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(serve_mock_http(listener, script, tx));
    (addr, rx)
}

async fn serve_mock_http(
    listener: tokio::net::TcpListener,
    script: Vec<CannedResponse>,
    tx: tokio::sync::mpsc::UnboundedSender<RecordedRequest>,
) {
    let mut served = 0usize;
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let Some(recorded) = read_http_request(&mut sock).await else {
            continue;
        };
        if recorded.method == "GET" {
            answer(sock, CannedResponse::status(404, serde_json::json!({}))).await;
            continue;
        }
        if tx.send(recorded).is_err() {
            return;
        }
        let Some(canned) = script.get(served).or(script.last()).cloned() else {
            return;
        };
        served += 1;

        if canned.held {
            // Off the accept loop, so later requests are still served.
            tokio::spawn(answer(sock, canned));
            continue;
        }
        answer(sock, canned).await;
    }
}

/// Answer the request read from `sock` with `canned`; one that is held is
/// read until the client hangs up, which is what notices it dropped the
/// request.
async fn answer(mut sock: tokio::net::TcpStream, canned: CannedResponse) {
    if canned.held {
        use tokio::io::AsyncReadExt;
        let _ = sock.read_to_end(&mut Vec::new()).await;
        return;
    }
    let body = serde_json::to_string(&canned.body).expect("canned body serializes");
    let extra: String = canned
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    let response = format!(
        "HTTP/1.1 {} MOCK\r\nContent-Type: application/json\r\n{}\
         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        canned.status,
        extra,
        body.len(),
        body,
    );
    let _ = sock.write_all(response.as_bytes()).await;
    let _ = sock.flush().await;
    let _ = sock.shutdown().await;
}

/// What the routed mock answers one request with.
#[allow(dead_code)]
pub type Responder = Arc<dyn Fn(&RecordedRequest) -> CannedResponse + Send + Sync>;

/// The system prompt `body` carries, whether as one string or as blocks.
#[allow(dead_code)]
pub fn system_text(body: &serde_json::Value) -> String {
    match &body["system"] {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// A mock several agents share: each request goes to the responder of the
/// first route whose marker its system prompt holds -- `""` holds in any --
/// and is answered on a task of its own, so the requests of agents working at
/// once overlap. Every request but a `GET` (the context-window probe, answered
/// 404 and left out) arrives on the returned channel.
#[allow(dead_code)]
pub async fn start_routed_mock_http(
    routes: Vec<(&'static str, Responder)>,
) -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock local_addr");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (routes, tx) = (Arc::clone(&routes), tx.clone());
            tokio::spawn(async move {
                let Some(recorded) = read_http_request(&mut sock).await else {
                    return;
                };
                // The context-window probe: answered 404 on its own, as
                // `start_mock_http` does, so no route counts it as a call.
                if recorded.method == "GET" {
                    answer(sock, CannedResponse::status(404, serde_json::json!({}))).await;
                    return;
                }
                let system = system_text(&recorded.body);
                let canned = routes
                    .iter()
                    .find(|(marker, _)| system.contains(marker))
                    .map(|(_, respond)| respond(&recorded))
                    .expect("a route for every request: end the routes with \"\"");
                if tx.send(recorded).is_err() {
                    return;
                }
                answer(sock, canned).await;
            });
        }
    });
    (addr, rx)
}

/// Read one HTTP/1.1 request: the request line, its headers, and a
/// `Content-Length`-delimited JSON body.
async fn read_http_request(sock: &mut tokio::net::TcpStream) -> Option<RecordedRequest> {
    use tokio::io::AsyncReadExt;

    let mut buf = vec![0u8; 8192];
    let mut total = Vec::new();

    let header_end = loop {
        let n = sock.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        total.extend_from_slice(&buf[..n]);
        if let Some(idx) = total.windows(4).position(|w| w == b"\r\n\r\n") {
            break idx + 4;
        }
        if total.len() > 1 << 20 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&total[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }

    while total.len() < header_end + content_length {
        let n = sock.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        total.extend_from_slice(&buf[..n]);
    }
    let body = serde_json::from_slice(&total[header_end..]).unwrap_or(serde_json::Value::Null);

    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

/// Everything the mock has recorded so far. Call after the exchange under
/// test finishes; the count is itself an assertion worth making.
#[allow(dead_code)]
pub fn drain_recorded(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) -> Vec<RecordedRequest> {
    let mut out = Vec::new();
    while let Ok(recorded) = rx.try_recv() {
        out.push(recorded);
    }
    out
}

/// The next request the mock records, waited for: [`drain_recorded`] for a
/// test that has to know a request arrived before it acts -- a held model
/// call it is about to interrupt, most usefully.
#[allow(dead_code)]
pub async fn next_recorded(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) -> RecordedRequest {
    tokio::time::timeout(E2E_TIMEOUT, rx.recv())
        .await
        .expect("the mock received a request in time")
        .expect("the mock is serving")
}

/// Set an environment variable for a test.
///
/// SAFETY: edition 2024 marks `env::set_var` unsafe because of multi-thread
/// races. Callers must use a variable name unique to the test, so no two
/// tests in a binary race on one key.
#[allow(dead_code)]
pub fn set_test_env(var: &str, value: &str) {
    unsafe { std::env::set_var(var, value) }
}

/// Clear a variable set by [`set_test_env`]. Same uniqueness requirement.
#[allow(dead_code)]
pub fn unset_test_env(var: &str) {
    unsafe { std::env::remove_var(var) }
}

/// Build `cfg`'s `[agents.coding]` through the real `resolve_agent` ->
/// `build_agent` path, for a test whose providers point at
/// [`start_mock_http`] mocks.
///
/// `vars` are the test's own env-var names for its fake keys, each set to `key`
/// -- unique per test, which is what makes the `set_test_env` calls safe. A
/// slice rather than one name because a failover chain has a key per
/// candidate, and candidate selection drops any row whose key is unset -- so a
/// chain that set only the head's var would resolve to a chain of one.
#[allow(dead_code)]
pub async fn build_mock_agent(
    cfg: &outrig::config::Config,
    key: &str,
    vars: &[&str],
    tools: Vec<outrig_cli::session_tool::SessionTool>,
) -> outrig_cli::llm::RigAgent {
    for var in vars {
        set_test_env(var, key);
    }
    let resolved = outrig_cli::llm::resolve_agent(cfg, Some("coding")).expect("resolves");
    for var in vars {
        unset_test_env(var);
    }

    outrig_cli::llm::build_agent(&resolved, tools)
        .await
        .expect("agent builds")
}

/// The name [`FixedTool`] registers under.
#[allow(dead_code)]
pub const FIXED_TOOL: &str = "outrig_test_fixed";

/// A tool that returns `output` whatever it is called with, so a test can put
/// exact text in a tool result and look for it in the request that follows.
#[allow(dead_code)]
pub struct FixedTool {
    pub output: &'static str,
}

impl outrig_cli::session_tool::OutrigTool for FixedTool {
    fn name(&self) -> String {
        FIXED_TOOL.to_string()
    }

    fn description(&self) -> String {
        "Return a fixed text.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        _args: serde_json::Value,
    ) -> std::result::Result<rig::tool::ToolOutput, rig::tool::ToolExecutionError> {
        Ok(rig::tool::ToolOutput::text(self.output))
    }
}

/// Tool results that are JSON in a shape a reader could take for structure
/// (#253): rig 0.40 re-parsed each one and reshaped it on the wire, and a tool's
/// text is never meant that way. Kept to pin that a result reaches the model
/// as the tool returned it, whatever it looks like.
///
/// * A WireMock stub mapping, as a file read returns it, with a top-level
///   `response` key.
/// * A `response` beside image `parts`.
/// * An object shaped as an image.
#[allow(dead_code)]
pub const RESULTS_RIG_RESHAPES: [&str; 3] = [
    r#"{
  "request": { "method": "GET", "url": "/api/health" },
  "response": { "status": 200, "body": "ok" }
}
"#,
    r#"{"response": "Rendered the chart.", "parts": [{"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}]}"#,
    r#"{"type": "image", "data": "https://example.com/x.png", "mimeType": "image/png"}"#,
];

/// Materialize `<root>/<sid>/session.json` from [`sample_session`], letting
/// `mutate` reshape the JSON first. Tests on-disk shapes the current code
/// wouldn't write itself -- legacy key names, dropped fields, corruption --
/// without hand-writing a whole record. Returns the session directory.
#[allow(dead_code)]
pub fn write_raw_session(
    root: &std::path::Path,
    sid: &SessionId,
    mutate: impl FnOnce(&mut serde_json::Value),
) -> PathBuf {
    let dir = root.join(sid.as_str());
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut session = sample_session(sid);
    session.session_dir = dir.clone();
    let mut value = serde_json::to_value(&session).expect("to_value");
    mutate(&mut value);
    std::fs::write(dir.join("session.json"), value.to_string()).expect("write");
    dir
}

/// Mutator for [`write_raw_session`]: rewrite the record the way versions
/// before the 2026-06-01 `container` -> `image` rename did.
#[allow(dead_code)]
pub fn as_legacy_image_key(value: &mut serde_json::Value) {
    let obj = value.as_object_mut().expect("object");
    let name = obj.remove("image_config_name").expect("image_config_name");
    obj.insert("container_config_name".into(), name);
}

/// Mutator for [`write_raw_session`]: drop a field that is still required,
/// standing in for whatever the next unaliased rename breaks.
#[allow(dead_code)]
pub fn drop_image_tag(value: &mut serde_json::Value) {
    value.as_object_mut().expect("object").remove("image_tag");
}

#[allow(dead_code)]
const RUN_OUTRIG_TIMEOUT: Duration = Duration::from_secs(60);

/// A global config that resolves a model, so a run gets past model wiring and
/// into the image cascade. The provider is never contacted.
#[allow(dead_code)]
pub const GLOBAL_WITH_MODEL: &str = r#"
default-model = "fast"

[providers.openai]
style    = "chat-completions"
base-url = "http://127.0.0.1:1/v1"
api-key  = "${OUTRIG_TEST_KEY}"

[models.fast]
provider   = "openai"
identifier = "test-model"
"#;

/// An image no registry holds, so the stubbed podman fails on it at once.
#[allow(dead_code)]
pub const ABSENT_IMAGE: &str = "localhost/outrig-test-absent:latest";

/// A fixture repo at `<tmp>/repo`, with the rest of `<tmp>` for what a session
/// must not be able to rewrite. The repo is the workspace outrig mounts
/// read-write by default, so a global config inside it would let the agent
/// rewrite what the next session loads, and `run` and `mcp` refuse that layout
/// (#609). Keep the global config beside the repo, as an operator's is.
#[allow(dead_code)]
pub struct RepoDir {
    tmp: tempfile::TempDir,
    repo: PathBuf,
}

#[allow(dead_code)]
impl RepoDir {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir repo");
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).expect("mkdir repo");
        Self { tmp, repo }
    }

    /// The repo: the session's working directory and workspace.
    pub fn path(&self) -> &Path {
        &self.repo
    }

    /// `name` in the directory holding the repo, outside the workspace.
    pub fn beside(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }
}

/// `path` as the `&str` an argument list wants.
#[allow(dead_code)]
pub fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8")
}

/// An empty global config in a tempdir of its own, removed on drop.
///
/// A spawned `outrig` given no `--global-config` reads
/// `<XDG_CONFIG_HOME>/outrig/config.toml`, else `~/.outrig/config.toml`, so the
/// test passes or fails with whatever the developer's own file holds (#446,
/// #479). Pass [`path`](Self::path) as `--global-config`, and keep the guard
/// until the child exits.
///
/// Pointing `XDG_CONFIG_HOME` at a tempdir instead would also move Podman's
/// `storage.conf` and `containers.conf`, so outrig's containers could land in a
/// different store than the one the harness's own `podman` calls query (#840).
/// The file has a directory to itself so it is never inside the repo a test
/// mounts read-write, which `run` and `mcp` refuse (#609).
#[allow(dead_code)]
pub struct EmptyGlobalConfig {
    path: PathBuf,
    _dir: tempfile::TempDir,
}

#[allow(dead_code)]
impl EmptyGlobalConfig {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir global config");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").expect("write empty global config");
        Self { path, _dir: dir }
    }

    /// The file, for `--global-config`.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A `PATH` whose `podman` and `buildah` exit non-zero immediately, so image
/// probes and pulls fail instantly instead of hitting the network. Each call
/// is appended to `<dir>/runtime.log`, so a test can say none was made.
/// Container inspect reports explicit absence, rather than an indeterminate
/// engine error.
#[allow(dead_code)]
pub fn stub_runtime_path(dir: &Path) -> std::ffi::OsString {
    let log = dir.join("runtime.log");
    for name in ["podman", "buildah"] {
        let stub = dir.join(name);
        let absent = if name == "podman" {
            r#"if [ "$1" = container ] && [ "$2" = inspect ]; then
    for arg do container=$arg; done
    printf 'Error: no such container "%s"\n' "$container" >&2
    exit 125
fi
"#
        } else {
            ""
        };
        let script = format!(
            "#!/bin/sh\necho \"{name} $*\" >> '{}'\n{absent}exit 1\n",
            log.display()
        );
        std::fs::write(&stub, script).expect("write runtime stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
            .expect("chmod runtime stub");
    }
    let mut path = std::ffi::OsString::from(dir);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

/// Run `outrig` in `cwd` and return whether it succeeded, plus its stderr.
/// `podman` and `buildah` are stubs that fail at once (see
/// `builtin_default.rs`), and `XDG_CACHE_HOME` is a tempdir, so nothing
/// reaches the network or the developer's real cache.
#[allow(dead_code)]
pub async fn run_outrig(cwd: &Path, args: &[&str]) -> (bool, String) {
    run_outrig_with_env(cwd, args, &[]).await
}

/// [`run_outrig`] with extra environment variables, set last so they win.
#[allow(dead_code)]
pub async fn run_outrig_with_env(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &Path)],
) -> (bool, String) {
    let output = run_outrig_output(cwd, args, env).await;
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// [`run_outrig_with_env`], returning the whole `Output` for a test that reads
/// stdout as well.
#[allow(dead_code)]
pub async fn run_outrig_output(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &Path)],
) -> std::process::Output {
    let stubs = tempfile::tempdir().expect("tempdir stubs");
    let cache = tempfile::tempdir().expect("tempdir cache");

    tokio::time::timeout(
        RUN_OUTRIG_TIMEOUT,
        tokio::process::Command::new(env!("CARGO_BIN_EXE_outrig"))
            .args(args)
            .current_dir(cwd)
            .env("OUTRIG_TEST_KEY", "test-key")
            .env("PATH", stub_runtime_path(stubs.path()))
            .env("XDG_CACHE_HOME", cache.path())
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("outrig timed out")
    .expect("spawn outrig")
}

/// The startup progress lines `outrig run` prints on stderr, in order, from
/// the first one to the one that opens the REPL, each as far as it is the same
/// from one run to the next. `run_smoke` holds the binary to it and
/// `doc_contracts` holds the transcript on `doc/usage/run.md` to it, so
/// neither can lose a step the other still shows.
#[allow(dead_code)]
pub const STARTUP_PHASES: &[&str] = &[
    "[outrig] loading config",
    "[outrig] config loaded",
    "[outrig] workspace:",
    "[outrig] resolving agent and container",
    "[outrig] agent/container resolved",
    "[outrig] computing image tag",
    "[outrig] image tag computed",
    "[outrig] ensuring image",
    "[outrig] image ready:",
    "[outrig] starting container",
    "[outrig] container ready:",
    "[outrig] bootstrapping container user",
    "[outrig] container user ready",
    "[outrig] reading and merging MCP configuration",
    "[outrig] MCP configuration ready:",
    "[outrig] MCP fs: initializing",
    "[outrig] MCP fs: initialized",
    "[outrig] MCP fs: listing tools",
    "[outrig] MCP fs: tools ready",
    "[outrig] building agent",
    "[outrig] agent ready",
    "[outrig] agent:",
    "[outrig] base-url:",
    "[outrig] entering REPL",
];

/// Panics unless every needle occurs in `text`, each after the one before it.
#[allow(dead_code)]
pub fn assert_lines_in_order(text: &str, needles: &[&str]) {
    let mut offset = 0;
    for needle in needles {
        let haystack = &text[offset..];
        let Some(pos) = haystack.find(needle) else {
            panic!("text lacked ordered startup line {needle:?}: {text}");
        };
        offset += pos + needle.len();
    }
}
