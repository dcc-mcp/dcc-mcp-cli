use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CUA_BINARY_ENV: &str = "DCC_MCP_CUA_BINARY";
const CUA_BINARY_NAME: &str = "dcc-cua";
const CUA_INSTALL_DIR_ENV: &str = "DCC_MCP_INSTALL_DIR";
const CUA_MCP_DISCOVERY_ENV: &str = "DCC_CUA_MCP_DISCOVERY_PATH";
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

/// Resolve and execute the independently released dcc-cua runtime.
///
/// When `dcc-cua` is missing on an interactive terminal (and `non_interactive`
/// is `false`), prompts the user for confirmation and installs it automatically
/// via `ComponentService::for_current_process("dcc-cua")`.
pub async fn run_async(args: &[OsString], non_interactive: bool) -> anyhow::Result<i32> {
    let executable = resolve_or_guide_install(non_interactive).await?;
    let status = Command::new(&executable)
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

/// Read `cua-mcp.json` and verify `/health` responds `200 OK`.
pub async fn discover_live_mcp_endpoint(client: &reqwest::Client) -> Option<CuaMcpDiscovery> {
    let path = default_mcp_discovery_path()?;
    let bytes = std::fs::read(&path).ok()?;
    let record: CuaMcpDiscovery = serde_json::from_slice(&bytes).ok()?;
    let resp = client
        .get(&record.health_url)
        .timeout(Duration::from_millis(350))
        .send()
        .await
        .ok()?;
    resp.status().is_success().then_some(record)
}

/// Ensure the single resident `dcc-cua host` HTTP `/mcp` endpoint is live,
/// spawning `dcc-cua host` silently if installed (or guiding interactive install
/// if missing), then invoke `tool_name` over Streamable HTTP JSON-RPC.
pub async fn call_mcp_tool(
    tool_name: &str,
    arguments: Value,
    timeout: Duration,
    non_interactive: bool,
) -> anyhow::Result<Value> {
    let client = reqwest::Client::builder()
        .timeout(timeout.max(Duration::from_secs(5)))
        .build()?;
    let record = ensure_live_mcp_endpoint(&client, non_interactive).await?;

    // 1. Initialize an HTTP MCP session on the shared resident host.
    let init_resp = client
        .post(&record.url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {
                    "name": "dccmcp-cli",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }))
        .send()
        .await
        .with_context(|| format!("failed to initialize dcc-cua host MCP at {}", record.url))?;
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // 2. Dispatch tools/call to the shared resident host.
    let mut req = client.post(&record.url).json(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments
        }
    }));
    if let Some(ref sid) = session_id {
        req = req.header("Mcp-Session-Id", sid);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to call {tool_name} on dcc-cua host {}", record.url))?;
    let body: Value = resp
        .json()
        .await
        .context("dcc-cua host returned non-JSON MCP response")?;

    // 3. Best-effort session cleanup so short-lived CLI calls don't accumulate sessions.
    if let Some(ref sid) = session_id {
        let _ = client
            .delete(&record.url)
            .header("Mcp-Session-Id", sid)
            .timeout(Duration::from_millis(250))
            .send()
            .await;
    }

    if let Some(err) = body.get("error") {
        return Ok(json!({
            "ok": false,
            "dcc_type": "cua",
            "endpoint": record.url,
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
        "endpoint": record.url,
        "result": result,
    }))
}

async fn ensure_live_mcp_endpoint(
    client: &reqwest::Client,
    non_interactive: bool,
) -> anyhow::Result<CuaMcpDiscovery> {
    if let Some(record) = discover_live_mcp_endpoint(client).await {
        return Ok(record);
    }
    let executable = resolve_or_guide_install(non_interactive).await?;
    spawn_host_detached(&executable)?;

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Some(record) = discover_live_mcp_endpoint(client).await {
            return Ok(record);
        }
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
    anyhow::bail!(
        "dcc-cua host was launched ({}) but its HTTP /mcp endpoint did not become ready within 4s",
        executable.display()
    )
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

fn resolve_binary() -> anyhow::Result<PathBuf> {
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
}
