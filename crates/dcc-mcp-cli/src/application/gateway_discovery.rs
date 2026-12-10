//! Gateway binary discovery — three-layer strategy.
//!
//! 1. Same-directory lookup (alongside current executable)
//! 2. GitHub Releases download (with local cache)
//! 3. Sub-command fallback (current executable)
//!
//! The discovery chain stops at the first successful resolution.

use std::path::PathBuf;

use anyhow::Context;
use serde::Serialize;
use sha2::Digest;

/// Gateway binary filename, platform-aware.
const GATEWAY_BINARY_NAME: &str = "dcc-mcp-server";

#[cfg(windows)]
const GATEWAY_BINARY_NAME_WITH_EXT: &str = "dcc-mcp-server.exe";
#[cfg(not(windows))]
const GATEWAY_BINARY_NAME_WITH_EXT: &str = GATEWAY_BINARY_NAME;

/// Environment variable to override the GitHub Releases download base URL.
const ENV_GITHUB_RELEASE_BASE: &str = "DCC_MCP_GATEWAY_DOWNLOAD_BASE";

/// Environment variable to pin a different released gateway version at runtime.
///
/// The bundled SDK tag determines the compile-time default, but a gateway that
/// publishes lifecycle events on `/v1/events` may only exist in a newer release.
/// Operators can opt into such a release without rebuilding the CLI.
pub(crate) const ENV_GATEWAY_VERSION: &str = "DCC_MCP_GATEWAY_VERSION";

/// Resolve the gateway version to download: an explicit, non-empty override
/// wins over the compile-time bundled SDK tag.
pub(crate) fn gateway_version() -> String {
    std::env::var(ENV_GATEWAY_VERSION)
        .ok()
        .map(|value| value.trim().trim_start_matches('v').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("DCC_MCP_BUNDLED_CORE_VERSION").to_string())
}

/// Default GitHub Releases base URL for gateway binary downloads.
const DEFAULT_GITHUB_RELEASE_BASE: &str =
    "https://github.com/dcc-mcp/dcc-mcp-core/releases/download";
const ENV_ALLOW_UNSIGNED_DOWNLOADS: &str = "DCC_MCP_ALLOW_UNSIGNED_DOWNLOADS";

/// Resolve the gateway binary using the full discovery chain:
///
/// 1. Explicit path (if provided by the caller)
/// 2. Same-directory lookup alongside the current executable
/// 3. Cached download from a previous GitHub Releases fetch
/// 4. GitHub Releases download (matching the current CLI version)
/// 5. Sub-command fallback (current executable)
///
/// Returns an error only when the explicit path is missing; all other
/// failures fall through to the next layer.
pub async fn resolve_gateway_bin(gateway_bin: Option<&PathBuf>) -> anyhow::Result<PathBuf> {
    // Layer 0: Explicit path provided by caller
    if let Some(explicit) = gateway_bin {
        if explicit.exists() {
            return Ok(explicit.clone());
        }
        anyhow::bail!("explicit gateway binary not found: {}", explicit.display());
    }

    // Layer 1: Same-directory lookup
    if let Some(found) = find_in_same_dir() {
        return Ok(found);
    }

    // Layer 2: Cached binary from a previous download
    if let Some(cached) = find_cached_binary() {
        return Ok(cached);
    }

    // Layer 3: GitHub Releases download
    let version = gateway_version();
    if let Ok(downloaded) = download_from_github_releases(&version).await {
        return Ok(downloaded);
    }

    // Layer 4: Sub-command fallback (current executable)
    let current =
        std::env::current_exe().context("resolving current executable for sub-command fallback")?;
    Ok(current)
}

/// Resolve the gateway binary for an *install* verification, such as
/// `dccmcp setup --yes`.
///
/// Unlike [`resolve_gateway_bin`], this deliberately omits the final
/// "current executable" fallback: that sub-command shim is not a real
/// installed server, and reporting it as a successful installation was the
/// root of the false-positive gateway status in onboarding. If no genuine
/// gateway binary can be found beside the CLI, in the cache, or from a
/// GitHub Releases download, this returns an error so callers can report the
/// install as failed.
pub async fn resolve_gateway_bin_for_install(
    gateway_bin: Option<&PathBuf>,
) -> anyhow::Result<PathBuf> {
    // Layer 0: Explicit path provided by caller
    if let Some(explicit) = gateway_bin {
        if explicit.exists() {
            return Ok(explicit.clone());
        }
        anyhow::bail!("explicit gateway binary not found: {}", explicit.display());
    }

    // Layer 1: Same-directory lookup
    if let Some(found) = find_in_same_dir() {
        return Ok(found);
    }

    // Layer 2: Cached binary from a previous download
    if let Some(cached) = find_cached_binary() {
        return Ok(cached);
    }

    // Layer 3: GitHub Releases download
    let version = gateway_version();
    download_from_github_releases(&version)
        .await
        .with_context(|| format!("downloading dcc-mcp-server {version} from GitHub Releases"))
}

#[derive(Debug, Clone, Serialize)]
pub struct GatewayBinaryDiagnostic {
    pub status: &'static str,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_path: Option<PathBuf>,
    pub would_download_if_started: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_provider: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningGatewayProcess {
    pub provider: &'static str,
    pub path: PathBuf,
}

/// Diagnose the gateway/server binary path without downloading or launching it.
pub fn diagnose_gateway_bin(gateway_bin: Option<&PathBuf>) -> GatewayBinaryDiagnostic {
    diagnose_gateway_bin_with_running_process(gateway_bin, false, None)
}

/// Diagnose the gateway/server binary path, accounting for whether a gateway is already running.
pub fn diagnose_gateway_bin_with_gateway_state(
    gateway_bin: Option<&PathBuf>,
    gateway_running: bool,
) -> GatewayBinaryDiagnostic {
    diagnose_gateway_bin_with_running_process(gateway_bin, gateway_running, None)
}

/// Diagnose the gateway/server binary path, accounting for whether a gateway is already running
/// and the verified executable/provider of the running process when known.
pub fn diagnose_gateway_bin_with_running_process(
    gateway_bin: Option<&PathBuf>,
    gateway_running: bool,
    running_process: Option<&RunningGatewayProcess>,
) -> GatewayBinaryDiagnostic {
    if gateway_running && let Some(process) = running_process {
        if is_cli_provider(process.provider) {
            return GatewayBinaryDiagnostic {
                status: "ok",
                source: "cli_builtin",
                provider: Some(process.provider),
                path: Some(process.path.clone()),
                configured_path: None,
                would_download_if_started: false,
                version: None,
                fallback_provider: None,
                fallback_path: None,
                fallback_version: None,
                error: None,
            };
        }
        if process.provider == GATEWAY_BINARY_NAME {
            return GatewayBinaryDiagnostic {
                status: "ok",
                source: "running_process",
                provider: Some(process.provider),
                path: Some(process.path.clone()),
                configured_path: None,
                would_download_if_started: false,
                version: None,
                fallback_provider: None,
                fallback_path: None,
                fallback_version: None,
                error: None,
            };
        }
    }

    if let Some(explicit) = gateway_bin {
        if explicit.exists() {
            return binary_diagnostic(
                "ok",
                "explicit",
                Some(explicit_provider(explicit)),
                Some(explicit.clone()),
                Some(explicit.clone()),
                false,
            );
        }
        return GatewayBinaryDiagnostic {
            status: "missing",
            source: "explicit",
            provider: None,
            path: None,
            configured_path: Some(explicit.clone()),
            would_download_if_started: false,
            version: None,
            fallback_provider: None,
            fallback_path: None,
            fallback_version: None,
            error: Some(format!(
                "explicit gateway binary not found: {}",
                explicit.display()
            )),
        };
    }

    if let Some(found) = find_in_same_dir() {
        return binary_diagnostic(
            "ok",
            "same_dir",
            Some(GATEWAY_BINARY_NAME),
            Some(found),
            None,
            false,
        );
    }

    if let Some(cached) = find_cached_binary() {
        return binary_diagnostic(
            "ok",
            "cache",
            Some(GATEWAY_BINARY_NAME),
            Some(cached),
            None,
            false,
        );
    }

    if gateway_running {
        return GatewayBinaryDiagnostic {
            status: "unknown",
            source: "unknown",
            provider: None,
            path: None,
            configured_path: None,
            would_download_if_started: false,
            version: None,
            fallback_provider: None,
            fallback_path: None,
            fallback_version: None,
            error: None,
        };
    }

    if let Ok(cli_path) = crate::application::current_exe::current_exe() {
        let cli_provider = crate::application::update::runtime_cli_name();
        let cli_version = format!("{cli_provider} {}", env!("CARGO_PKG_VERSION"));
        return GatewayBinaryDiagnostic {
            status: "ok",
            source: "download_on_start",
            provider: Some(GATEWAY_BINARY_NAME),
            path: None,
            configured_path: None,
            would_download_if_started: true,
            version: None,
            fallback_provider: Some(cli_provider),
            fallback_path: Some(cli_path),
            fallback_version: Some(cli_version),
            error: None,
        };
    }

    GatewayBinaryDiagnostic {
        status: "missing",
        source: "download_on_start",
        provider: Some(GATEWAY_BINARY_NAME),
        path: None,
        configured_path: None,
        would_download_if_started: true,
        version: None,
        fallback_provider: None,
        fallback_path: None,
        fallback_version: None,
        error: Some(format!(
            "{GATEWAY_BINARY_NAME_WITH_EXT} was not found beside the CLI or in the gateway cache"
        )),
    }
}

pub(crate) fn running_gateway_process(pid: u32) -> Option<RunningGatewayProcess> {
    let path = process_executable_path(pid)?;
    let provider = known_provider_for_executable(&path)?;
    Some(RunningGatewayProcess { provider, path })
}

fn is_cli_provider(provider: &str) -> bool {
    matches!(provider, "dccmcp" | "dcc-mcp-cli")
}

fn known_provider_for_executable(path: &std::path::Path) -> Option<&'static str> {
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if stem.starts_with(GATEWAY_BINARY_NAME) {
        Some(GATEWAY_BINARY_NAME)
    } else if matches!(stem, "dcc-mcp-cli" | "dcc-mcp-cli-bin") {
        Some("dcc-mcp-cli")
    } else if stem == "dccmcp" {
        Some("dccmcp")
    } else {
        None
    }
}

fn explicit_provider(path: &std::path::Path) -> &'static str {
    known_provider_for_executable(path).unwrap_or("explicit")
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_executable_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "macos")]
fn process_executable_path(pid: u32) -> Option<PathBuf> {
    unsafe extern "C" {
        fn proc_pidpath(
            pid: libc::c_int,
            buffer: *mut libc::c_void,
            buffersize: u32,
        ) -> libc::c_int;
    }

    let mut buf = vec![0u8; 4096];
    let len = unsafe {
        proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len() as u32,
        )
    };
    if len <= 0 {
        return None;
    }
    let path_str = std::str::from_utf8(&buf[..len as usize]).ok()?;
    Some(PathBuf::from(path_str))
}

#[cfg(windows)]
fn process_executable_path(pid: u32) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
    };
    unsafe {
        CloseHandle(handle);
    }
    if ok != 0 && len > 0 {
        Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    } else {
        None
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
fn process_executable_path(_pid: u32) -> Option<PathBuf> {
    None
}

fn binary_diagnostic(
    status: &'static str,
    source: &'static str,
    provider: Option<&'static str>,
    path: Option<PathBuf>,
    configured_path: Option<PathBuf>,
    would_download_if_started: bool,
) -> GatewayBinaryDiagnostic {
    let (version, error) = match path.as_ref() {
        Some(path) => probe_binary_version(path),
        None => (None, None),
    };
    GatewayBinaryDiagnostic {
        status,
        source,
        provider,
        path,
        configured_path,
        would_download_if_started,
        version,
        fallback_provider: None,
        fallback_path: None,
        fallback_version: None,
        error,
    }
}

/// Extract a plain `major.minor.patch` version from a `--version` banner.
///
/// Released gateways print `dcc-mcp-server 0.22.5`; custom builds may add a
/// suffix. Callers compare only the numeric core so a pre-release tag does not
/// spuriously fail a capability check.
pub(crate) fn parse_binary_version(text: &str) -> Option<semver::Version> {
    text.split_whitespace().find_map(|token| {
        let token = token.trim_start_matches('v').trim_matches(',');
        semver::Version::parse(token).ok()
    })
}

/// Probe the *selected* gateway binary's version by running `--version`.
///
/// Returns `(reported_banner, parsed_version, error)`. A banner without a
/// parseable version is reported but never treated as compatible — setup must
/// not claim an unverified gateway can serve lifecycle events.
pub(crate) fn probe_binary_version_detail(
    path: &std::path::Path,
) -> (Option<String>, Option<semver::Version>, Option<String>) {
    let (banner, error) = match std::process::Command::new(path).arg("--version").output() {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                (Some(text), None)
            } else {
                let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
                if !text.is_empty() {
                    (Some(text), None)
                } else {
                    (
                        None,
                        Some("--version succeeded but produced no output".to_string()),
                    )
                }
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let message = if stderr.is_empty() {
                format!("--version exited with status {}", output.status)
            } else {
                stderr
            };
            (None, Some(message))
        }
        Err(err) => (None, Some(format!("running --version failed: {err}"))),
    };
    let parsed = banner.as_deref().and_then(parse_binary_version);
    (banner, parsed, error)
}

fn probe_binary_version(path: &std::path::Path) -> (Option<String>, Option<String>) {
    let (banner, _parsed, error) = probe_binary_version_detail(path);
    (banner, error)
}

// ── Layer 1: Same-directory lookup ──────────────────────────────────────

/// Look for `dcc-mcp-server` (or `.exe` on Windows) in the same directory
/// as the current executable.
fn find_in_same_dir() -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok()?;
    let exe_dir = current_exe.parent()?;
    let candidate = exe_dir.join(GATEWAY_BINARY_NAME_WITH_EXT);
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

// ── Layer 2: Cached binary ──────────────────────────────────────────────

/// Look for a previously downloaded gateway binary in the cache directory.
fn find_cached_binary() -> Option<PathBuf> {
    let cache_dir = gateway_cache_dir()?;
    let version = gateway_version();
    let cached = cache_dir.join(version).join(GATEWAY_BINARY_NAME_WITH_EXT);
    if cached.is_file() { Some(cached) } else { None }
}

// ── Layer 3: GitHub Releases download ───────────────────────────────────

/// Download the gateway binary from GitHub Releases for the given version.
///
/// Writes to a temporary file first, then atomically renames to the final
/// cache location to avoid leaving a partial binary behind on crash/kill.
async fn download_from_github_releases(version: &str) -> anyhow::Result<PathBuf> {
    let filename = release_asset_filename();

    let base = std::env::var(ENV_GITHUB_RELEASE_BASE)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_RELEASE_BASE.to_string());
    let base = base.trim_end_matches('/');
    let url = format!("{base}/v{version}/{filename}");
    ensure_secure_download_url(&url)?;

    let cache_dir =
        gateway_cache_dir().context("cannot determine cache directory for gateway binary")?;
    let version_dir = cache_dir.join(version);
    std::fs::create_dir_all(&version_dir)
        .with_context(|| format!("creating cache directory {}", version_dir.display()))?;

    let dest = version_dir.join(GATEWAY_BINARY_NAME_WITH_EXT);

    // Download
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .context("building HTTP client for gateway download")?;

    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("downloading gateway binary from {url}"))?;

    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("GitHub Releases returned HTTP {status} for {url}");
    }

    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("reading response body from {url}"))?;

    if bytes.is_empty() {
        anyhow::bail!("downloaded gateway binary from {url} is empty");
    }
    verify_download_checksum(&client, &url, &bytes).await?;

    // Write to a temp file first, then rename atomically.
    let tmp = version_dir.join(format!(".{GATEWAY_BINARY_NAME}.tmp"));
    std::fs::write(&tmp, &bytes)
        .with_context(|| format!("writing downloaded binary to {}", tmp.display()))?;

    // Set executable permissions on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&tmp)
            .with_context(|| format!("reading metadata of {}", tmp.display()))?
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&tmp, perms)
            .with_context(|| format!("setting permissions on {}", tmp.display()))?;
    }

    std::fs::rename(&tmp, &dest)
        .with_context(|| format!("renaming {} to {}", tmp.display(), dest.display()))?;

    Ok(dest)
}

/// Build the Rust target triple for GitHub release asset naming.
///
/// Matches the naming convention used by the project's release workflow.
fn release_asset_filename() -> String {
    let platform = if cfg!(target_os = "windows") {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "macos-universal2"
    } else if cfg!(target_os = "linux") {
        "linux-x86_64"
    } else {
        panic!("unsupported platform for gateway release download")
    };
    let suffix = if cfg!(target_os = "windows") {
        ".exe"
    } else {
        ""
    };
    format!("dcc-mcp-server-{platform}{suffix}")
}

fn ensure_secure_download_url(url: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(url).context("invalid gateway download URL")?;
    let loopback = parsed
        .host_str()
        .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "::1"));
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback) {
        anyhow::bail!("gateway downloads must use HTTPS: {url}");
    }
    Ok(())
}

async fn verify_download_checksum(
    client: &reqwest::Client,
    url: &str,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let checksum_url = format!("{url}.sha256");
    let response = client.get(&checksum_url).send().await?;
    if !response.status().is_success() {
        if unsigned_downloads_allowed() {
            eprintln!(
                "warning: checksum sidecar unavailable for {url}; continuing by explicit opt-out"
            );
            return Ok(());
        }
        anyhow::bail!(
            "checksum sidecar unavailable for {url}. Set {}=1 only for a trusted legacy mirror",
            ENV_ALLOW_UNSIGNED_DOWNLOADS
        );
    }
    let checksum_text = response.text().await?;
    let expected = checksum_text
        .split_whitespace()
        .next()
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .context("checksum sidecar does not contain a SHA-256 digest")?;
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        anyhow::bail!("gateway checksum mismatch for {url}: expected {expected}, got {actual}");
    }
    Ok(())
}

fn unsigned_downloads_allowed() -> bool {
    std::env::var(ENV_ALLOW_UNSIGNED_DOWNLOADS)
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

// ── Cache directory ─────────────────────────────────────────────────────

/// Return the cache directory for downloaded gateway binaries.
///
/// Uses the platform-standard cache directory:
/// - Windows: `%LOCALAPPDATA%\dcc-mcp\gateway`
/// - macOS:   `~/Library/Caches/dcc-mcp/gateway`
/// - Linux:   `~/.cache/dcc-mcp/gateway` (respects `$XDG_CACHE_HOME`)
fn gateway_cache_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::cache_dir);
    #[cfg(not(windows))]
    let base = dirs::cache_dir();

    base.map(|d| d.join("dcc-mcp").join("gateway"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gateway_cache_dir_is_absolute() {
        if let Some(dir) = gateway_cache_dir() {
            assert!(
                dir.is_absolute() || dir.to_string_lossy().starts_with('/'),
                "cache dir should be absolute: {}",
                dir.display()
            );
            assert!(
                dir.ends_with("gateway"),
                "cache dir should end with 'gateway': {}",
                dir.display()
            );
        }
    }

    #[test]
    fn test_build_release_target_is_non_empty() {
        let asset = release_asset_filename();
        assert!(asset.starts_with("dcc-mcp-server-"));
    }

    #[test]
    fn test_find_in_same_dir_returns_none_when_binary_missing() {
        // Our test binary is not named dcc-mcp-server, so this should
        // return None in test builds.
        let result = find_in_same_dir();
        // Accept both None (binary not found) and Some (coincidental match
        // in an unusual test layout).
        if let Some(path) = &result {
            assert!(
                path.file_name()
                    .map(|n| n.to_string_lossy().contains("dcc-mcp-server"))
                    .unwrap_or(false),
                "unexpected found path: {}",
                path.display()
            );
        }
    }

    #[test]
    fn test_gateway_version_override_is_normalized() {
        // The environment is process-global; only assert the pure normalization
        // contract by checking the helper returns either a clean override or the
        // bundled default, never a leading 'v' or empty string.
        let version = gateway_version();
        assert!(!version.is_empty());
        assert!(!version.starts_with('v'));
    }

    #[test]
    fn test_gateway_binary_name_has_correct_extension() {
        #[cfg(windows)]
        assert!(GATEWAY_BINARY_NAME_WITH_EXT.ends_with(".exe"));
        #[cfg(not(windows))]
        assert!(!GATEWAY_BINARY_NAME_WITH_EXT.ends_with(".exe"));
    }

    #[test]
    fn diagnose_distinguishes_cold_start_download_fallback_and_running_cli_builtin() {
        if find_in_same_dir().is_some() || find_cached_binary().is_some() {
            return;
        }
        let stopped = diagnose_gateway_bin_with_gateway_state(None, false);
        assert_eq!(stopped.status, "ok");
        assert_eq!(stopped.source, "download_on_start");
        assert_eq!(stopped.provider, Some(GATEWAY_BINARY_NAME));
        assert!(stopped.path.is_none());
        assert!(stopped.would_download_if_started);
        assert_eq!(
            stopped.fallback_provider,
            Some(crate::application::update::runtime_cli_name())
        );
        assert!(stopped.fallback_path.is_some());
        assert!(stopped.fallback_version.is_some());
        assert!(stopped.error.is_none());

        let unknown_running = diagnose_gateway_bin_with_gateway_state(None, true);
        assert_eq!(unknown_running.status, "unknown");
        assert_eq!(unknown_running.source, "unknown");
        assert!(unknown_running.provider.is_none());
        assert!(unknown_running.path.is_none());
        assert!(unknown_running.fallback_provider.is_none());
        assert!(unknown_running.fallback_path.is_none());
        assert!(!unknown_running.would_download_if_started);

        let cli_name = crate::application::update::runtime_cli_name();
        let cli_process = RunningGatewayProcess {
            provider: cli_name,
            path: PathBuf::from("/opt/bin/dccmcp"),
        };
        let running_cli = diagnose_gateway_bin_with_running_process(None, true, Some(&cli_process));
        assert_eq!(running_cli.status, "ok");
        assert_eq!(running_cli.source, "cli_builtin");
        assert_eq!(running_cli.provider, Some(cli_name));
        assert_eq!(running_cli.path, Some(cli_process.path.clone()));
        assert!(running_cli.fallback_provider.is_none());
        assert!(running_cli.fallback_path.is_none());
        assert!(!running_cli.would_download_if_started);

        let standalone_process = RunningGatewayProcess {
            provider: GATEWAY_BINARY_NAME,
            path: PathBuf::from("/opt/standalone/dcc-mcp-server"),
        };
        let running_standalone =
            diagnose_gateway_bin_with_running_process(None, true, Some(&standalone_process));
        assert_eq!(running_standalone.status, "ok");
        assert_eq!(running_standalone.source, "running_process");
        assert_eq!(running_standalone.provider, Some(GATEWAY_BINARY_NAME));
        assert_eq!(
            running_standalone.path,
            Some(standalone_process.path.clone())
        );
        assert!(running_standalone.fallback_provider.is_none());
        assert!(running_standalone.fallback_path.is_none());
        assert!(!running_standalone.would_download_if_started);
    }

    #[test]
    fn diagnose_confirmed_running_process_wins_over_explicit_and_leaves_unconfirmed_version_empty()
    {
        let cli_name = crate::application::update::runtime_cli_name();
        let explicit_standalone = PathBuf::from("/opt/explicit/dcc-mcp-server");
        let old_cli = RunningGatewayProcess {
            provider: cli_name,
            path: PathBuf::from("/opt/old-cli/dccmcp"),
        };

        let diag = diagnose_gateway_bin_with_running_process(
            Some(&explicit_standalone),
            true,
            Some(&old_cli),
        );
        assert_eq!(diag.status, "ok");
        assert_eq!(diag.source, "cli_builtin");
        assert_eq!(diag.provider, Some(cli_name));
        assert_eq!(diag.path, Some(old_cli.path));
        assert!(diag.configured_path.is_none());
        assert!(diag.version.is_none());
        assert!(diag.error.is_none());
        assert!(!diag.would_download_if_started);

        let running_standalone = RunningGatewayProcess {
            provider: GATEWAY_BINARY_NAME,
            path: PathBuf::from("/opt/live/dcc-mcp-server"),
        };
        let standalone_diag = diagnose_gateway_bin_with_running_process(
            Some(&explicit_standalone),
            true,
            Some(&running_standalone),
        );
        assert_eq!(standalone_diag.status, "ok");
        assert_eq!(standalone_diag.source, "running_process");
        assert_eq!(standalone_diag.provider, Some(GATEWAY_BINARY_NAME));
        assert_eq!(standalone_diag.path, Some(running_standalone.path));
        assert!(standalone_diag.configured_path.is_none());
        assert!(standalone_diag.version.is_none());
        assert!(standalone_diag.error.is_none());
        assert!(!standalone_diag.would_download_if_started);

        // Even when the running process path exists on disk, doctor must not spawn `--version`
        // against it because disk state can diverge from the live process or hang indefinitely.
        let existing_exe = std::env::current_exe().unwrap();
        for (provider, expected_source) in [
            (cli_name, "cli_builtin"),
            (GATEWAY_BINARY_NAME, "running_process"),
        ] {
            let live_process = RunningGatewayProcess {
                provider,
                path: existing_exe.clone(),
            };
            let live_diag =
                diagnose_gateway_bin_with_running_process(None, true, Some(&live_process));
            assert_eq!(live_diag.source, expected_source);
            assert_eq!(live_diag.path, Some(existing_exe.clone()));
            assert!(live_diag.version.is_none());
            assert!(live_diag.error.is_none());
        }
    }
}
