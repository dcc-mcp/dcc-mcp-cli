use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context;
use fs4::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const CUA_BINARY_ENV: &str = "DCC_MCP_CUA_BINARY";
const CUA_BINARY_NAME: &str = "dcc-cua";
const CUA_INSTALL_DIR_ENV: &str = "DCC_MCP_INSTALL_DIR";
const CUA_MCP_DISCOVERY_ENV: &str = "DCC_CUA_MCP_DISCOVERY_PATH";
/// Environment override for the logical session reused across CLI invocations.
pub(crate) const CUA_SESSION_ENV: &str = "DCC_MCP_CUA_SESSION_ID";
/// Environment override for the file that persists the default CUA session id
/// when the caller supplies no explicit session identifier.
const CUA_SESSION_FILE_ENV: &str = "DCC_MCP_CUA_SESSION_FILE";
/// Minimum dcc-cua release whose resident host exposes the Streamable HTTP
/// `/mcp` endpoint. The stable v1.25.0 binary does not provide it yet.
const MIN_MCP_HTTP_VERSION: &str = "1.26.0";
const MCP_HOST_START_TIMEOUT: Duration = Duration::from_secs(4);
const MCP_HEALTH_TIMEOUT: Duration = Duration::from_millis(350);
const MCP_SESSION_TEARDOWN_TIMEOUT: Duration = Duration::from_millis(250);
pub(crate) const CUA_INSTALL_GUIDANCE_CMD: &str = "dccmcp components ensure dcc-cua --yes";

/// Discovery record written by `dcc-cua host` for its embedded Streamable HTTP `/mcp` server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CuaMcpDiscovery {
    pub service: String,
    pub version: String,
    pub pid: u32,
    pub host: String,
    pub port: u16,
    pub url: String,
    pub health_url: String,
    pub endpoint: String,
}

/// Result of a CUA tool call through the shared-host route.
///
/// `Unsupported` means the installed dcc-cua cannot serve the HTTP `/mcp`
/// endpoint, so the CLI should fall back to the normal gateway control-plane
/// route instead of failing after a readiness timeout.
#[derive(Debug)]
pub enum CuaCall {
    Handled(Value),
    Unsupported(String),
}

/// Resolve and execute the independently released dcc-cua runtime.
///
/// When `dcc-cua` is missing on an interactive terminal (and `non_interactive`
/// is `false`), prompts the user for confirmation and installs it automatically
/// via `ComponentService::for_current_process("dcc-cua")`.
pub async fn run_async(args: &[OsString], non_interactive: bool) -> anyhow::Result<i32> {
    run_with_actor(args, non_interactive, None).await
}

pub(crate) async fn run_with_actor(
    args: &[OsString],
    non_interactive: bool,
    session: Option<&str>,
) -> anyhow::Result<i32> {
    let executable = resolve_or_guide_install(non_interactive).await?;
    let mut command = Command::new(&executable);
    if let Some(session) = session {
        command.env("DCC_MCP_AGENT_SESSION_ID", session);
    }
    let status = command
        .args(args)
        .status()
        .with_context(|| format!("failed to start {}", executable.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Synchronous wrapper kept for callers without an async runtime.
#[allow(dead_code)]
pub fn run(args: &[OsString]) -> anyhow::Result<i32> {
    let executable = resolve_binary()?;
    let status = Command::new(&executable)
        .args(args)
        .status()
        .with_context(|| format!("failed to start {}", executable.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// Whether the zero-config direct CUA route may be used. Auto-discovery is
/// limited to calls with no explicit gateway/profile, no `--require-gateway`,
/// no explicit instance target, and no strict REST transport. Any explicit
/// routing constraint — including an explicitly selected `local` gateway —
/// must stay on the normal control-plane path so gateway attribution and
/// target selection are preserved.
pub(crate) fn direct_route_allowed(
    dcc_type: Option<&str>,
    gateway_is_local: bool,
    gateway_explicit: bool,
    require_gateway: bool,
    instance_id: Option<&str>,
    transport_is_rest: bool,
) -> bool {
    dcc_type.is_some_and(|dcc| dcc.eq_ignore_ascii_case("cua"))
        && gateway_is_local
        && !gateway_explicit
        && !require_gateway
        && instance_id.is_none()
        && !transport_is_rest
}

/// Resolve the default path of `dcc-cua host`'s HTTP `/mcp` discovery file
/// (`<home>/.dcc-mcp/cua-mcp.json`, or `DCC_CUA_MCP_DISCOVERY_PATH`).
pub fn default_mcp_discovery_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os(CUA_MCP_DISCOVERY_ENV)
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    let home_env = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(home_env)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)?;
    if !home.is_absolute() {
        return None;
    }
    Some(home.join(".dcc-mcp").join("cua-mcp.json"))
}

/// Whether `version` is a dcc-cua release that embeds the HTTP `/mcp` endpoint.
pub(crate) fn supports_mcp_http(version: &str) -> bool {
    let Ok(parsed) = semver::Version::parse(version.trim()) else {
        return false;
    };
    let Ok(minimum) = semver::Version::parse(MIN_MCP_HTTP_VERSION) else {
        return false;
    };
    parsed >= minimum
}

/// Read the installed dcc-cua version via `dcc-cua --version` (for example
/// `dcc-cua 1.25.0`). Used to refuse the HTTP route early on old releases that
/// would otherwise be spawned and then time out without ever serving `/mcp`.
fn installed_version(executable: &Path) -> Option<semver::Version> {
    let output = Command::new(executable).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .filter_map(|token| semver::Version::parse(token.trim_start_matches('v')).ok())
        .next()
}

/// Actionable guidance when the installed host cannot serve the HTTP route.
fn unsupported_message(version: Option<&str>) -> String {
    let seen = version.unwrap_or("unknown");
    format!(
        "installed dcc-cua {seen} cannot serve the shared HTTP /mcp endpoint (requires >= {MIN_MCP_HTTP_VERSION}); using the normal gateway route for this call. Upgrade with `{CUA_INSTALL_GUIDANCE_CMD}` to enable zero-config CUA calls."
    )
}

/// Read `cua-mcp.json`, verify `/health` responds `200 OK`, and check that the
/// responding host advertises a version capable of serving HTTP `/mcp`.
async fn discover_live_mcp_endpoint(client: &reqwest::Client) -> Option<CuaMcpDiscovery> {
    let path = default_mcp_discovery_path()?;
    let bytes = std::fs::read(&path).ok()?;
    let record: CuaMcpDiscovery = serde_json::from_slice(&bytes).ok()?;
    let resp = client
        .get(&record.health_url)
        .timeout(MCP_HEALTH_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() || !supports_mcp_http(&record.version) {
        return None;
    }
    Some(record)
}

/// Seed of the logical MCP session reused across CLI invocations: explicit
/// `--agent-session-id`, then `DCC_MCP_CUA_SESSION_ID`, then the call metadata's
/// `agent_context.session_id`. `None` means an ephemeral call session.
fn session_seed(meta: Option<&Value>, explicit: Option<&str>) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var_os(CUA_SESSION_ENV)
                .map(|value| value.to_string_lossy().trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            meta.and_then(|value| {
                value
                    .get("agent_context")
                    .and_then(|context| context.get("session_id"))
                    .and_then(Value::as_str)
            })
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
        })
}

/// Derive a stable, header-safe MCP session id from a logical session seed.
/// Hashing keeps arbitrary user ids bounded and valid as an HTTP header value.
fn derived_session_id(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let value = digest
        .iter()
        .take(8)
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte));
    format!("cli-{value:016x}")
}

/// Path of the file persisting the default CUA session seed. Overridable for
/// tests and isolated environments via `DCC_MCP_CUA_SESSION_FILE`.
fn default_session_file() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os(CUA_SESSION_FILE_ENV)
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    let home_env = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(home_env)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)?;
    if !home.is_absolute() {
        return None;
    }
    Some(home.join(".dcc-mcp").join("cua-session-id"))
}

/// Companion lock file serializing first-time creation of the default session
/// seed across CLI processes. Locking a separate file (instead of the seed
/// itself) keeps the atomic replacement below from invalidating the held lock.
fn default_session_lock_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// Read the seed from `file`, ignoring a missing or blank file.
fn read_session_seed(file: &Path) -> Option<String> {
    std::fs::read_to_string(file).ok().and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Read (or create) the stable default session seed used when the caller gives
/// no explicit session identifier. Reusing one seed keeps every CLI command on
/// the same logical session so `start_task` results survive across invocations
/// and short calls never pile up transient sessions against the host's slot cap.
///
/// First-time creation is guarded by a cross-process lock: concurrent callers
/// that all find no file must still agree on one seed, otherwise each would
/// start a session the others cannot resume by default. The seed is (re)read
/// under the lock and persisted atomically so a reader never observes a partial
/// write.
fn default_session_seed(file: &Path) -> std::io::Result<String> {
    if let Some(seed) = read_session_seed(file) {
        return Ok(seed);
    }
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = default_session_lock_path(file);
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    FileExt::lock(&lock)?;
    let seed = match read_session_seed(file) {
        Some(seed) => seed,
        None => {
            let seed = format!("default-{}", uuid::Uuid::new_v4());
            let temporary =
                tempfile::NamedTempFile::new_in(file.parent().unwrap_or_else(|| Path::new(".")))?;
            temporary.as_file().write_all(seed.as_bytes())?;
            crate::application::atomic_file::replace(temporary, file)?;
            seed
        }
    };
    FileExt::unlock(&lock)?;
    Ok(seed)
}

/// Resolve the MCP session id for a call. Without any explicit seed we fall
/// back to the persisted default seed instead of a fresh random id, so the
/// session is stable across commands and consumes only one host slot.
fn resolved_session_id(meta: Option<&Value>, explicit: Option<&str>) -> anyhow::Result<String> {
    if let Some(seed) = session_seed(meta, explicit) {
        return Ok(derived_session_id(&seed));
    }
    let Some(file) = default_session_file() else {
        // No home directory available: degrade to a per-process id rather than
        // failing the call entirely.
        return Ok(format!("cli-{}", uuid::Uuid::new_v4()));
    };
    match default_session_seed(&file) {
        Ok(seed) => Ok(derived_session_id(&seed)),
        Err(error) => {
            // A read-only or unavailable session file must not break the call.
            // Degrade to a per-process id with a diagnostic, matching the
            // pre-existing ephemeral behavior on such hosts.
            let _ = std::io::stderr().write_all(
                format!(
                    "warning: could not persist default CUA session id in {}: {error}\n",
                    file.display()
                )
                .as_bytes(),
            );
            Ok(format!("cli-{}", uuid::Uuid::new_v4()))
        }
    }
}

/// Build the JSON-RPC `tools/call` params, forwarding call metadata as
/// `params._meta` so attribution survives the CUA route.
fn call_params(tool_name: &str, arguments: Value, meta: Option<Value>) -> Value {
    let mut params = json!({ "name": tool_name, "arguments": arguments });
    if let Some(meta) = meta {
        params["_meta"] = meta;
    }
    params
}

/// Dispatch a tool call to a known MCP endpoint over Streamable HTTP.
///
/// The session id is reused from a logical seed so a task started by one CLI
/// command can be continued by the next. The session is only torn down on an
/// explicit `end_session` request — never on send/decode failures — because a
/// host-side `DELETE` stops every task under that session and would make a
/// retry unable to continue the original task.
async fn call_mcp_tool_at(
    endpoint: &str,
    tool_name: &str,
    arguments: Value,
    meta: Option<Value>,
    session_id: String,
    end_session: bool,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let params = call_params(tool_name, arguments, meta);
    let sent = client
        .post(endpoint)
        .header("Mcp-Session-Id", &session_id)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": params,
        }))
        // Apply the caller's timeout verbatim: do not raise short budgets.
        .timeout(timeout)
        .send()
        .await;

    let response = match sent {
        Ok(response) => response,
        Err(error) => {
            // Do NOT tear down the session here: a host-side DELETE stops all
            // tasks under it, so a retry could not continue the original task.
            return Err(error)
                .with_context(|| format!("failed to call {tool_name} on dcc-cua host {endpoint}"));
        }
    };
    let body: Value = match response
        .json()
        .await
        .context("dcc-cua host returned non-JSON MCP response")
    {
        Ok(body) => body,
        Err(error) => return Err(error),
    };

    if end_session {
        // Explicit teardown only — never implicitly close a task-bound session.
        delete_session(&client, endpoint, &session_id).await;
    }

    if let Some(err) = body.get("error") {
        return Ok(json!({
            "ok": false,
            "dcc_type": "cua",
            "endpoint": endpoint,
            "error": err,
        }));
    }
    let result = body.get("result").cloned().unwrap_or(body);
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!({
        "ok": !is_error,
        "dcc_type": "cua",
        "endpoint": endpoint,
        "result": result,
    }))
}

/// Best-effort MCP session teardown. Upstream bounds session slots (64), so an
/// explicit end must release them; failures are reported but never mask the
/// original call result or error.
async fn delete_session(client: &reqwest::Client, endpoint: &str, session_id: &str) {
    if let Err(error) = client
        .delete(endpoint)
        .header("Mcp-Session-Id", session_id)
        .timeout(MCP_SESSION_TEARDOWN_TIMEOUT)
        .send()
        .await
    {
        let _ = std::io::stderr().write_all(
            format!("warning: failed to tear down dcc-cua session: {error}\n").as_bytes(),
        );
    }
}

/// Ensure a compatible resident `dcc-cua host` HTTP `/mcp` endpoint is live,
/// spawning the host silently if installed. If the installed binary predates
/// the HTTP endpoint, return `Unsupported` so the caller can use the gateway.
async fn ensure_live_mcp_endpoint(
    client: &reqwest::Client,
    non_interactive: bool,
) -> Result<CuaMcpDiscovery, String> {
    if let Some(record) = discover_live_mcp_endpoint(client).await {
        return Ok(record);
    }
    let executable = resolve_or_guide_install(non_interactive)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(version) = installed_version(&executable)
        && !supports_mcp_http(&version.to_string())
    {
        return Err(unsupported_message(Some(&version.to_string())));
    }
    spawn_host_detached(&executable).map_err(|error| error.to_string())?;

    let deadline = Instant::now() + MCP_HOST_START_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(record) = discover_live_mcp_endpoint(client).await {
            return Ok(record);
        }
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
    Err(unsupported_message(None))
}

/// Invoke a tool on the shared resident dcc-cua host over Streamable HTTP.
///
/// `meta` is forwarded as `params._meta`. `session_seed` (typically the agent
/// session id) binds this call to a logical task that later commands can
/// continue; `end_session` explicitly tears the session down when the task is
/// finished. Host readiness and the call itself use separate time budgets.
pub(crate) async fn call_mcp_tool(
    tool_name: &str,
    arguments: Value,
    meta: Option<Value>,
    logical_session: Option<String>,
    end_session: bool,
    timeout: Duration,
    non_interactive: bool,
) -> anyhow::Result<CuaCall> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let record = match ensure_live_mcp_endpoint(&client, non_interactive).await {
        Ok(record) => record,
        Err(reason) => return Ok(CuaCall::Unsupported(reason)),
    };
    let session_id = resolved_session_id(meta.as_ref(), logical_session.as_deref())?;
    let attributed = meta
        .as_ref()
        .and_then(|m| m.pointer("/agent_context/session_id"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let request = call_mcp_tool_at(
        &record.url,
        tool_name,
        arguments,
        meta.clone(),
        session_id,
        end_session,
        timeout,
    );
    // The resident CUA host verifies its task window. Its host PID and the
    // caller's tool arguments do not identify that window at the CLI.
    let value = if attributed {
        crate::application::buddy::global_producer()
            .observe(
                meta.as_ref(),
                tool_name,
                crate::application::buddy::DispatchTarget::default(),
                request,
            )
            .await?
    } else {
        request.await?
    };
    Ok(CuaCall::Handled(value))
}

fn spawn_host_detached(executable: &Path) -> anyhow::Result<()> {
    let mut cmd = Command::new(executable);
    cmd.arg("host")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()
        .with_context(|| format!("failed to spawn `{} host`", executable.display()))?;
    Ok(())
}

async fn resolve_or_guide_install(non_interactive: bool) -> anyhow::Result<PathBuf> {
    match resolve_binary() {
        Ok(path) => Ok(path),
        Err(err) => {
            // Respect explicit DCC_MCP_CUA_BINARY misconfiguration without prompting.
            if std::env::var_os(CUA_BINARY_ENV).is_some_and(|v| !v.is_empty()) {
                return Err(err);
            }
            if !can_prompt_install(non_interactive) {
                anyhow::bail!(
                    "dcc-cua was not found. Confirm with the user and install it via `{CUA_INSTALL_GUIDANCE_CMD}`, or set {CUA_BINARY_ENV} to its absolute path."
                );
            }
            if !prompt_install_confirmation()? {
                anyhow::bail!(
                    "dcc-cua installation declined. Run `{CUA_INSTALL_GUIDANCE_CMD}` whenever you are ready to install it."
                );
            }
            let service = crate::application::components::ComponentService::for_current_process(
                CUA_BINARY_NAME,
            )?;
            let _ = service.ensure(None).await?;
            resolve_binary().with_context(|| {
                format!(
                    "dcc-cua was installed via `{CUA_INSTALL_GUIDANCE_CMD}` but could not be resolved"
                )
            })
        }
    }
}

fn can_prompt_install(non_interactive: bool) -> bool {
    !non_interactive
        && std::env::var_os("CI").is_none()
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
}

fn prompt_install_confirmation() -> anyhow::Result<bool> {
    let mut stderr = std::io::stderr().lock();
    write!(
        stderr,
        "dcc-cua is not installed. Install it now via `{CUA_INSTALL_GUIDANCE_CMD}`? [Y/n] "
    )?;
    stderr.flush()?;
    drop(stderr);

    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer.is_empty() || answer == "y" || answer == "yes")
}

pub(crate) fn resolve_binary() -> anyhow::Result<PathBuf> {
    let configured = std::env::var_os(CUA_BINARY_ENV);
    let current_exe = std::env::current_exe().ok();
    let install_dir = std::env::var_os(CUA_INSTALL_DIR_ENV);
    let path = std::env::var_os("PATH");
    resolve_binary_from(
        configured.as_deref(),
        current_exe.as_deref(),
        install_dir.as_deref(),
        path.as_deref(),
    )
}

fn resolve_binary_from(
    configured: Option<&OsStr>,
    current_exe: Option<&Path>,
    install_dir: Option<&OsStr>,
    path: Option<&OsStr>,
) -> anyhow::Result<PathBuf> {
    if let Some(value) = configured.filter(|value| !value.is_empty()) {
        let candidate = PathBuf::from(value);
        if !candidate.is_absolute() {
            anyhow::bail!("{CUA_BINARY_ENV} must be an absolute path");
        }
        if !candidate.is_file() {
            anyhow::bail!(
                "{CUA_BINARY_ENV} does not name a file: {}",
                candidate.display()
            );
        }
        return Ok(candidate);
    }

    if let Some(current_exe) = current_exe
        && let Some(directory) = current_exe.parent()
        && let Some(candidate) = existing_candidate(directory)
    {
        return Ok(candidate);
    }

    for directory in standard_install_directories(install_dir) {
        if let Some(candidate) = existing_candidate(&directory) {
            return Ok(candidate);
        }
    }

    if let Some(candidate) = versioned_installation() {
        return Ok(candidate);
    }

    if let Some(path) = path {
        for directory in std::env::split_paths(path) {
            if let Some(candidate) = existing_candidate(&directory) {
                return Ok(candidate);
            }
        }
    }

    anyhow::bail!(concat!(
        "dcc-cua was not found. Install the independently released dcc-cua runtime, or set ",
        "DCC_MCP_CUA_BINARY to its absolute path."
    ))
}

fn existing_candidate(directory: &Path) -> Option<PathBuf> {
    let names = if cfg!(windows) {
        ["dcc-cua.exe", CUA_BINARY_NAME]
    } else {
        [CUA_BINARY_NAME, "dcc-cua.exe"]
    };
    names
        .into_iter()
        .map(|name| directory.join(name))
        .find(|candidate| candidate.is_file())
}

fn standard_install_directories(configured: Option<&OsStr>) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(value) = configured.filter(|value| !value.is_empty()) {
        let directory = PathBuf::from(value);
        if directory.is_absolute() {
            directories.push(directory);
        }
    }

    if cfg!(windows) {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            directories.push(PathBuf::from(local_app_data).join("dcc-mcp").join("bin"));
        }
    } else if let Some(home) = std::env::var_os("HOME") {
        directories.push(PathBuf::from(home).join(".local").join("bin"));
    }
    directories
}

fn versioned_installation() -> Option<PathBuf> {
    let root = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|path| path.join("dcc-cua").join("versions"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(PathBuf::from).map(|path| {
            path.join("Library")
                .join("Application Support")
                .join("dcc-cua")
                .join("versions")
        })
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|path| path.join(".local").join("share"))
            })
            .map(|path| path.join("dcc-cua").join("versions"))
    }?;

    let mut candidates = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let version = entry
                .file_name()
                .to_str()?
                .parse::<semver::Version>()
                .ok()?;
            let executable = existing_candidate(&path)?;
            Some((version, executable))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.0.cmp(&right.0));
    candidates.pop().map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::Request;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use std::sync::{Arc, Barrier, Mutex};
    use tempfile::tempdir;

    #[test]
    fn explicit_binary_must_be_absolute_and_existing() {
        let root = tempdir().unwrap();
        let binary = root.path().join("dcc-cua");
        std::fs::write(&binary, b"test").unwrap();

        let resolved = resolve_binary_from(Some(binary.as_os_str()), None, None, None).unwrap();
        assert_eq!(resolved, binary);
    }

    #[test]
    fn cli_sibling_is_preferred_to_path() {
        let root = tempdir().unwrap();
        let sibling = root.path().join(if cfg!(windows) {
            "dcc-cua.exe"
        } else {
            "dcc-cua"
        });
        let path_dir = root.path().join("path");
        let path_binary = path_dir.join(if cfg!(windows) {
            "dcc-cua.exe"
        } else {
            "dcc-cua"
        });
        std::fs::create_dir(&path_dir).unwrap();
        std::fs::write(&sibling, b"sibling").unwrap();
        std::fs::write(&path_binary, b"path").unwrap();

        let current_exe = root.path().join(if cfg!(windows) {
            "dccmcp.exe"
        } else {
            "dccmcp"
        });
        let resolved =
            resolve_binary_from(None, Some(&current_exe), None, Some(path_dir.as_os_str()))
                .unwrap();
        assert_eq!(resolved, sibling);
    }

    #[test]
    fn invalid_configured_binary_reports_resolution_error() {
        let root = tempdir().unwrap();
        let missing = root.path().join("missing-dcc-cua");
        let error = resolve_binary_from(Some(missing.as_os_str()), None, None, None).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("DCC_MCP_CUA_BINARY does not name a file"));
    }

    #[test]
    fn direct_route_is_limited_to_unconstrained_local_cua_calls() {
        // Args: (dcc_type, gateway_is_local, gateway_explicit, require_gateway,
        //        instance_id, transport_is_rest)
        assert!(direct_route_allowed(
            Some("CUA"),
            true,
            false,
            false,
            None,
            false
        ));
        assert!(!direct_route_allowed(
            Some("cua"),
            false,
            false,
            false,
            None,
            false
        ));
        // Explicit `local` (and any explicit gateway) stays on the control plane.
        assert!(!direct_route_allowed(
            Some("cua"),
            true,
            true,
            false,
            None,
            false
        ));
        assert!(!direct_route_allowed(
            Some("cua"),
            true,
            false,
            true,
            None,
            false
        ));
        assert!(!direct_route_allowed(
            Some("cua"),
            true,
            false,
            false,
            Some("instance-1"),
            false
        ));
        assert!(!direct_route_allowed(
            Some("cua"),
            true,
            false,
            false,
            None,
            true
        ));
        assert!(!direct_route_allowed(
            Some("maya"),
            true,
            false,
            false,
            None,
            false
        ));
        assert!(!direct_route_allowed(None, true, false, false, None, false));
    }

    #[test]
    fn version_gate_requires_http_capable_release() {
        assert!(!supports_mcp_http("1.25.0"));
        assert!(!supports_mcp_http("not-a-version"));
        assert!(supports_mcp_http("1.26.0"));
        assert!(supports_mcp_http("1.27.0"));
    }

    #[test]
    fn session_seed_is_stable_for_the_same_logical_session() {
        let meta = json!({"agent_context": {"session_id": "task-42"}});
        let first = session_seed(Some(&meta), None).unwrap();
        let second = session_seed(Some(&meta), None).unwrap();
        assert_eq!(first, second);
        assert_eq!(derived_session_id(&first), derived_session_id(&second));
        assert!(derived_session_id(&first).starts_with("cli-"));
    }

    #[test]
    fn explicit_session_seed_wins_over_metadata() {
        let meta = json!({"agent_context": {"session_id": "task-42"}});
        assert_eq!(
            session_seed(Some(&meta), Some("explicit")).as_deref(),
            Some("explicit")
        );
        assert_eq!(
            derived_session_id("explicit"),
            derived_session_id("explicit")
        );
        assert_ne!(derived_session_id("explicit"), derived_session_id("other"));
    }

    #[test]
    fn call_params_forward_metadata_as_meta() {
        let meta = json!({"agent_context": {"session_id": "task-42"}});
        let params = call_params("start_task", json!({"task_id": "abc"}), Some(meta.clone()));
        assert_eq!(params["name"], "start_task");
        assert_eq!(params["arguments"]["task_id"], "abc");
        assert_eq!(params["_meta"], meta);

        let without = call_params("ping", json!({}), None);
        assert!(without.get("_meta").is_none());
    }

    #[test]
    fn default_session_seed_is_stable_across_reads() {
        let root = tempdir().unwrap();
        let file = root.path().join(".dcc-mcp").join("cua-session-id");

        let first = default_session_seed(&file).unwrap();
        let second = default_session_seed(&file).unwrap();
        assert_eq!(
            first, second,
            "the default seed must persist across commands"
        );
        assert_eq!(derived_session_id(&first), derived_session_id(&second));
        assert!(file.is_file());
    }

    #[test]
    fn default_session_seed_recovers_from_empty_or_invalid_file() {
        let root = tempdir().unwrap();
        let file = root.path().join("cua-session-id");
        std::fs::write(&file, "   \n").unwrap();

        let regenerated = default_session_seed(&file).unwrap();
        assert!(!regenerated.trim().is_empty());
        assert_eq!(default_session_seed(&file).unwrap(), regenerated);
    }

    #[test]
    fn concurrent_first_calls_share_one_default_session() {
        // All callers start with no session file. Without the creation lock each
        // would mint its own seed and overwrite the file, so only the last one
        // could be resumed by later commands.
        const CALLERS: usize = 16;

        let root = tempdir().unwrap();
        let file = Arc::new(root.path().join(".dcc-mcp").join("cua-session-id"));
        let barrier = Arc::new(Barrier::new(CALLERS));
        let mut threads = Vec::new();
        for _ in 0..CALLERS {
            let file = Arc::clone(&file);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                let seed = default_session_seed(&file).unwrap();
                derived_session_id(&seed)
            }));
        }

        let sessions = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        let first = &sessions[0];
        assert!(
            sessions.iter().all(|session| session == first),
            "every concurrent first call must resolve to the same session id"
        );
        assert_eq!(
            derived_session_id(&default_session_seed(&file).unwrap()),
            *first,
            "the agreed session must remain readable after all callers finish"
        );
    }

    #[tokio::test]
    async fn call_forwards_session_and_meta_without_closing_it() {
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let app = Router::new().route(
            "/mcp",
            post(move |request: Request| {
                let captured = Arc::clone(&captured);
                async move {
                    let session = request
                        .headers()
                        .get("mcp-session-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let body = axum::body::to_bytes(request.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    let payload: Value = serde_json::from_slice(&body).unwrap();
                    captured.lock().unwrap().push((session.clone(), payload));
                    (
                        [("mcp-session-id", session.as_str())],
                        axum::Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}})),
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = format!("http://{addr}/mcp");

        let result = call_mcp_tool_at(
            &endpoint,
            "start_task",
            json!({"task_id": "task-1"}),
            Some(json!({"agent_context": {"session_id": "task-42"}})),
            derived_session_id("task-42"),
            false,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(result["ok"], true);

        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, derived_session_id("task-42"));
        assert_eq!(
            captured[0].1["params"]["_meta"]["agent_context"]["session_id"],
            "task-42"
        );
    }

    #[tokio::test]
    async fn decode_failure_does_not_delete_session_so_retry_can_continue() {
        // The host returns a non-JSON body; the call must fail with a decode
        // error but must NOT issue a DELETE, because DELETE stops every task
        // under the session and would break a retry of the same task.
        let posts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let deletes: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let captured_posts = Arc::clone(&posts);
        let captured_deletes = Arc::clone(&deletes);
        let app = Router::new().route(
            "/mcp",
            post(move |request: Request| {
                let captured = Arc::clone(&captured_posts);
                async move {
                    let session = request
                        .headers()
                        .get("mcp-session-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    captured.lock().unwrap().push(session);
                    // Non-JSON response forces the decode path in call_mcp_tool_at.
                    (axum::http::StatusCode::OK, "not-json").into_response()
                }
            })
            .delete(move || {
                let captured = Arc::clone(&captured_deletes);
                async move {
                    *captured.lock().unwrap() += 1;
                    axum::http::StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = format!("http://{addr}/mcp");
        let session = derived_session_id("task-bound");

        let first = call_mcp_tool_at(
            &endpoint,
            "start_task",
            json!({}),
            None,
            session.clone(),
            false,
            Duration::from_secs(2),
        )
        .await;
        assert!(first.is_err(), "non-JSON response must surface as an error");
        // Retry the same task with the same session id.
        let retry = call_mcp_tool_at(
            &endpoint,
            "start_task",
            json!({}),
            None,
            session.clone(),
            false,
            Duration::from_secs(2),
        )
        .await;
        assert!(retry.is_err());

        assert_eq!(
            *deletes.lock().unwrap(),
            0,
            "failed calls must not DELETE the session"
        );
        let seen = posts.lock().unwrap();
        assert_eq!(seen.len(), 2, "the retry must reach the host again");
        assert!(seen.iter().all(|value| value == &session));
    }
}
