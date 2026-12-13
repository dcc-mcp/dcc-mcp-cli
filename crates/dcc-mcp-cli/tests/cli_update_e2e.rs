mod support;

use axum::{Json, Router, routing::get};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::oneshot;

use support::*;

/// A gateway that advertises a CLI update and also serves the release binary,
/// with a manifest digest computed from those exact bytes so the updater's
/// SHA-256 verification can pass end to end.
struct DownloadableUpdateFixture {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DownloadableUpdateFixture {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn spawn_downloadable_update_fixture() -> DownloadableUpdateFixture {
    const BINARY: &[u8] = br#"#!/bin/sh
printf '%s\n' "$DCC_MCP_UPDATE_JUST_APPLIED" "$@"
exit 17
"#;
    let sha = sha256_hex(BINARY);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let download_url = format!("http://{addr}/binary");

    let check_sha = sha.clone();
    let check_url = download_url.clone();
    let app = Router::new()
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({"ok": true})) }),
        )
        .route(
            "/cli-manifest.json",
            get(move || {
                let sha = check_sha.clone();
                let url = check_url.clone();
                async move {
                    let release = serde_json::json!({
                        "version": "99.0.0", "url": url, "sha256": sha,
                        "release_notes": "CLI update"
                    });
                    Json(serde_json::json!({ "dcc-mcp-cli": release, "dccmcp": release }))
                }
            }),
        )
        .route("/binary", get(|| async { BINARY.to_vec() }));

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
    });

    DownloadableUpdateFixture {
        base_url: format!("http://{addr}"),
        shutdown: Some(shutdown_tx),
        thread: Some(thread),
    }
}

/// Build a CLI command with every user-level data, config, and skill root
/// isolated inside `root` / `home`, so tests never read or mutate real
/// developer directories (`HOME`, `CODEX_HOME`, `CLAUDE_CONFIG_DIR`,
/// `XDG_CONFIG_HOME`, etc.).
fn isolated_cli_command(root: &std::path::Path, home: &std::path::Path) -> std::process::Command {
    let appdata = root.join("appdata");
    let xdg_data = root.join("xdg-data");
    let xdg_config = root.join("xdg-config");
    let codex_home = root.join("codex-home");
    let claude_dir = root.join("claude-config");
    let mut cmd = cli_command();
    cmd.env("LOCALAPPDATA", &appdata)
        .env("APPDATA", &appdata)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("CODEX_HOME", &codex_home)
        .env("CLAUDE_CONFIG_DIR", &claude_dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("DCC_MCP_SKILL_SYNC_HOME", home)
        .env("DCC_MCP_UPDATE_POLICY_PATH", root.join("policy.json"));
    cmd
}

/// Run an update command with every per-user data directory redirected into a
/// throwaway `TempDir`, so a successful download + stage cannot write a pending
/// update into the developer's real installation.
fn run_staged_update(
    fixture: &DownloadableUpdateFixture,
    data: &TempDir,
    action_args: &[&str],
) -> std::process::Output {
    let home = data.path().join("home");
    let mut args = vec![
        "--no-auto-gateway",
        "--no-update-maintenance",
        "--base-url",
        fixture.base_url.as_str(),
        "--output",
        "json",
    ];
    args.extend_from_slice(action_args);
    isolated_cli_command(data.path(), &home)
        .args(&args)
        .env(
            "DCC_MCP_CLI_UPDATE_MANIFEST_URL",
            format!("{}/cli-manifest.json", fixture.base_url),
        )
        .output()
        .unwrap()
}

#[test]
fn update_check_supports_server_binary_versions() {
    let fixture = spawn_gateway_fixture();

    let update = run_json(&[
        "--base-url",
        &fixture.base_url,
        "update",
        "check",
        "--binary",
        "dcc-mcp-server",
        "--current-version",
        "0.18.16",
    ]);

    assert_eq!(update["update_available"], true);
    assert_eq!(update["current_version"], "0.18.16");
    assert_eq!(update["latest_version"], "0.19.0");
    assert_eq!(
        update["download_url"],
        "https://example.invalid/dcc-mcp-server.zip"
    );
    assert_eq!(
        update["sha256"],
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(update["release_notes"], "Server update");
    assert_eq!(update["version_status"], "update_available");
    assert_eq!(update["check"]["source"], "live");
    assert_eq!(update["compatibility"]["status"], "eligible");
    assert_eq!(
        update["update_policy"]["apply_supported_by_this_command"],
        false
    );
    assert_eq!(update["update_policy"]["running_server_restarted"], false);
    assert_eq!(update["refreshes_skills"], false);
    assert_eq!(update["auto_eligible"], false);
    assert_eq!(
        update["update_command"],
        "dccmcp update apply --binary dcc-mcp-server"
    );
}

#[test]
fn update_check_advertises_the_one_command_update_policy() {
    let fixture = spawn_downloadable_update_fixture();
    let cache = TempDir::new().unwrap();
    let cache_dir = cache.path().to_str().unwrap();

    let update = run_json_with_env(
        &[
            "--base-url",
            &fixture.base_url,
            "update",
            "check",
            "--binary",
            "dcc-mcp-cli",
            "--current-version",
            env!("CARGO_PKG_VERSION"),
        ],
        &[
            (
                "DCC_MCP_CLI_UPDATE_MANIFEST_URL",
                &format!("{}/cli-manifest.json", fixture.base_url),
            ),
            ("DCC_MCP_UPDATE_CACHE_DIR", cache_dir),
        ],
    );

    assert_eq!(update["update_available"], true);
    assert_eq!(update["latest_version"], "99.0.0");
    assert_eq!(update["version_status"], "update_available");
    assert_eq!(update["update_policy"]["requires_user_confirmation"], false);
    assert_eq!(
        update["update_policy"]["apply_supported_by_this_command"],
        true
    );
    assert_eq!(
        update["update_policy"]["apply_command"],
        "dcc-mcp-cli update"
    );
    assert_eq!(update["update_policy"]["staged_for_next_launch"], true);
    assert_eq!(update["update_policy"]["running_server_restarted"], false);
    assert_eq!(update["refreshes_skills"], true);
    assert_eq!(update["auto_eligible"], false);
    assert_eq!(update["update_command"], "dccmcp update apply");
}

#[test]
fn bare_update_downloads_verifies_and_stages_in_one_step() {
    let fixture = spawn_downloadable_update_fixture();
    let data = TempDir::new().unwrap();

    let output = run_staged_update(&fixture, &data, &["update"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let update: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(update["status"], "staged");
    assert_eq!(update["version_status"], "staged");
    assert_eq!(update["update_available"], true);
    assert_eq!(update["current_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(update["latest_version"], "99.0.0");
    assert_eq!(update["update_policy"]["requires_user_confirmation"], false);
    assert_eq!(
        update["update_policy"]["apply_command"],
        "dcc-mcp-cli update"
    );
    assert_eq!(update["update_policy"]["staged_for_next_launch"], true);
    assert_eq!(update["update_policy"]["running_server_restarted"], false);
    assert!(update["skills_refresh"].is_object());
    assert_eq!(update["reload_required"], false);
}

#[cfg(unix)]
#[test]
fn update_restarts_the_installed_path_with_original_arguments_and_exit_code() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = spawn_downloadable_update_fixture();
    for source in [
        env!("CARGO_BIN_EXE_dccmcp"),
        env!("CARGO_BIN_EXE_dcc-mcp-cli"),
    ] {
        let data = TempDir::new().unwrap();
        let install = data.path().join("installation path");
        std::fs::create_dir(&install).unwrap();
        let source = std::path::Path::new(source);
        let cli = install.join(source.file_name().unwrap());
        std::fs::copy(source, &cli).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o750)).unwrap();
        let command = || {
            let mut cmd = std::process::Command::new(&cli);
            cmd.env("HOME", data.path())
                .env("XDG_DATA_HOME", data.path().join("data"))
                .env("DCC_MCP_UPDATE_CACHE_DIR", data.path().join("cache"))
                .env("DCC_MCP_CLI_AUTO_UPDATE", "false")
                .env(
                    "DCC_MCP_CLI_UPDATE_MANIFEST_URL",
                    format!("{}/cli-manifest.json", fixture.base_url),
                );
            cmd
        };
        let staged = command()
            .args([
                "--no-update-maintenance",
                "--no-auto-gateway",
                "--base-url",
                &fixture.base_url,
                "update",
            ])
            .output()
            .unwrap();
        assert!(
            staged.status.success(),
            "{}",
            String::from_utf8_lossy(&staged.stderr)
        );

        let child = command()
            .env("DCC_MCP_UPDATE_JUST_APPLIED", "1")
            .args(["--output", "json", "dcc-types", "--offline"])
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(serde_json::from_slice::<Value>(&child.stdout).is_ok());

        let forwarded = command()
            .args(["search", "--query", "mesh materials"])
            .output()
            .unwrap();
        assert_eq!(
            forwarded.status.code(),
            Some(17),
            "{}",
            String::from_utf8_lossy(&forwarded.stderr)
        );
        assert_eq!(forwarded.stdout, b"1\nsearch\n--query\nmesh materials\n");
        assert_eq!(
            std::fs::metadata(&cli).unwrap().permissions().mode() & 0o7777,
            0o750
        );
    }
}

#[test]
fn update_apply_without_yes_no_longer_requires_confirmation() {
    let fixture = spawn_downloadable_update_fixture();
    let data = TempDir::new().unwrap();

    // Previously `update apply` without `--yes` short-circuited with
    // `confirmation_required` (exit code 2) before any network call. It now
    // runs the full check -> download -> stage flow like the bare command.
    let output = run_staged_update(&fixture, &data, &["update", "apply"]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let update: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_ne!(update["status"], "confirmation_required");
    assert_eq!(update["status"], "staged");
    assert_eq!(update["version_status"], "staged");
    assert_eq!(update["update_policy"]["requires_user_confirmation"], false);
}

#[test]
fn update_apply_surfaces_check_failures_without_downloading() {
    let port = unused_loopback_port();
    let base_url = format!("http://127.0.0.1:{port}");
    let output = cli_command()
        .args([
            "--no-auto-gateway",
            "--base-url",
            &base_url,
            "--output",
            "json",
            "update",
            "apply",
            "--yes",
        ])
        .env(
            "DCC_MCP_CLI_UPDATE_MANIFEST_URL",
            format!("{base_url}/cli-manifest.json"),
        )
        .output()
        .unwrap();

    assert!(!output.status.success());
    let update: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(update["status"], "check_failed");
    assert_eq!(update["error"], "update_check_failed");
    assert_eq!(update["version_status"], "check_failed");
    assert_eq!(update["update_available"], false);
    assert_eq!(update["current_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(update["skills_refreshed"], 0);
    assert_eq!(update["reload_required"], false);
    assert_eq!(update["update_policy"]["running_server_restarted"], false);
    assert_eq!(update["refreshes_skills"], true);
    assert_eq!(update["auto_eligible"], false);
    assert_eq!(update["update_command"], "dccmcp update apply");
}

#[test]
fn cached_cli_update_is_agent_readable_without_a_network_check() {
    let fixture = spawn_gateway_fixture();
    let cache_root = TempDir::new().unwrap();
    let cache_file = cache_root
        .path()
        .join("dcc-mcp")
        .join("update")
        .join("cli-check.json");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        &cache_file,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "binary_name": "dcc-mcp-cli",
            "current_version": env!("CARGO_PKG_VERSION"),
            "checked_at_unix_secs": now,
            "successful": true,
            "payload": {
                "version_status": "update_available",
                "binary_name": "dcc-mcp-cli",
                "current_version": env!("CARGO_PKG_VERSION"),
                "latest_version": "99.0.0",
                "update_available": true,
                "check": {"source": "live", "cache_age_secs": 0},
                "update_policy": {
                    "requires_user_confirmation": false,
                    "apply_supported_by_this_command": true,
                    "apply_command": "dcc-mcp-cli update",
                    "staged_for_next_launch": true,
                    "running_server_restarted": false
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let output = cli_command()
        .args([
            "--base-url",
            &fixture.base_url,
            "--output",
            "json",
            "health",
        ])
        .env_remove("CI")
        .env("DCC_MCP_FORCE_UPDATE_CHECK", "1")
        .env("DCC_MCP_UPDATE_CACHE_DIR", cache_root.path())
        .env(
            "DCC_MCP_UPDATE_POLICY_PATH",
            cache_root.path().join("policy.json"),
        )
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let health: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(health["cli_update"]["version_status"], "update_available");
    assert_eq!(health["cli_update"]["check"]["source"], "cache");
    assert_eq!(health["cli_update"]["policy"], "ask");
    assert_eq!(health["cli_update"]["same_major"], false);
    assert_eq!(health["cli_update"]["auto_eligible"], false);
    assert_eq!(
        health["cli_update"]["update_command"],
        "dccmcp update apply"
    );
    assert_eq!(
        health["cli_update"]["policy_command"],
        "dccmcp update policy set auto --yes"
    );
    assert_eq!(health["cli_update"]["refreshes_skills"], true);
    assert_eq!(
        health["cli_update"]["update_policy"]["requires_user_confirmation"],
        false
    );
    assert_eq!(
        health["cli_update"]["update_policy"]["apply_command"],
        "dcc-mcp-cli update"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Run `dcc-mcp-cli update`"),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("Ask the user before updating"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("update apply --yes"), "stderr: {stderr}");

    for show in [false, true] {
        let mut command = cli_command();
        command.args([
            "--base-url",
            &fixture.base_url,
            "--output",
            "json",
            "--no-auto-gateway",
            "list",
        ]);
        if show {
            command.arg("--show-maintenance");
        }
        let output = command
            .env_remove("CI")
            .env("DCC_MCP_FORCE_UPDATE_CHECK", "1")
            .env("DCC_MCP_UPDATE_CACHE_DIR", cache_root.path())
            .env(
                "DCC_MCP_UPDATE_POLICY_PATH",
                cache_root.path().join("policy.json"),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value.get("cli_update").is_some(), show);
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).contains("Run `dcc-mcp-cli update`"),
            show
        );
    }
}

#[test]
fn update_check_preserves_gateway_error_payload() {
    let fixture = spawn_gateway_fixture();

    let output = cli_command()
        .args([
            "--base-url",
            &fixture.base_url,
            "update",
            "check",
            "--binary",
            "dcc-mcp-server",
            "--current-version",
            "0.0.0",
        ])
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "update check should fail when the gateway reports an update error"
    );
    let update: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        update["error"],
        "binary 'dcc-mcp-server' not found in update manifest"
    );
    assert_eq!(update["binary_name"], "dcc-mcp-server");
    assert_eq!(update["current_version"], "0.0.0");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("missing field"),
        "stderr should not expose serde decode failures"
    );
}

#[test]
fn update_policy_defaults_to_ask_and_requires_yes_for_auto() {
    let dir = TempDir::new().unwrap();
    let policy_file = dir.path().join("policy.json");

    let show = cli_command()
        .args(["--output", "json", "update", "policy"])
        .env("DCC_MCP_UPDATE_POLICY_PATH", &policy_file)
        .output()
        .unwrap();
    assert!(show.status.success());
    let show_json: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(show_json["policy"], "ask");
    assert_eq!(show_json["configured"], false);

    let denied = cli_command()
        .args(["--output", "json", "update", "policy", "set", "auto"])
        .env("DCC_MCP_UPDATE_POLICY_PATH", &policy_file)
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(!policy_file.exists());
    let denied_json: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(denied_json["status"], "confirmation_required");

    let allowed = cli_command()
        .args([
            "--output", "json", "update", "policy", "set", "auto", "--yes",
        ])
        .env("DCC_MCP_UPDATE_POLICY_PATH", &policy_file)
        .output()
        .unwrap();
    assert!(allowed.status.success());
    let allowed_json: Value = serde_json::from_slice(&allowed.stdout).unwrap();
    assert_eq!(allowed_json["policy"], "auto");

    let persisted: Value = serde_json::from_slice(&std::fs::read(&policy_file).unwrap()).unwrap();
    assert_eq!(persisted["schema_version"], 1);
    assert_eq!(persisted["policy"], "auto");
}

#[test]
fn ci_and_off_policy_suppress_cached_notice_while_explicit_check_works() {
    let fixture = spawn_gateway_fixture();
    let root = TempDir::new().unwrap();
    let policy_file = root.path().join("policy.json");
    let cache_file = root.path().join("dcc-mcp/update/cli-check.json");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        &cache_file,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "binary_name": "dcc-mcp-cli",
            "current_version": env!("CARGO_PKG_VERSION"),
            "checked_at_unix_secs": now,
            "successful": true,
            "payload": {
                "version_status": "update_available",
                "binary_name": "dcc-mcp-cli",
                "current_version": env!("CARGO_PKG_VERSION"),
                "latest_version": "0.23.99",
                "update_available": true,
                "check": {"source": "live", "cache_age_secs": 0},
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // CI=1 suppresses proactive cached notice.
    let ci_health = cli_command()
        .args([
            "--base-url",
            &fixture.base_url,
            "--output",
            "json",
            "health",
        ])
        .env("CI", "1")
        .env("DCC_MCP_FORCE_UPDATE_CHECK", "1")
        .env("DCC_MCP_UPDATE_CACHE_DIR", root.path())
        .env("DCC_MCP_UPDATE_POLICY_PATH", &policy_file)
        .output()
        .unwrap();
    assert!(ci_health.status.success());
    let ci_json: Value = serde_json::from_slice(&ci_health.stdout).unwrap();
    assert!(ci_json.get("cli_update").is_none());

    // Set policy=off -> suppresses proactive notice too.
    let set_off = cli_command()
        .args(["--output", "json", "update", "policy", "set", "off"])
        .env("DCC_MCP_UPDATE_POLICY_PATH", &policy_file)
        .output()
        .unwrap();
    assert!(set_off.status.success());

    let off_health = cli_command()
        .args([
            "--base-url",
            &fixture.base_url,
            "--output",
            "json",
            "health",
        ])
        .env_remove("CI")
        .env("DCC_MCP_FORCE_UPDATE_CHECK", "1")
        .env("DCC_MCP_UPDATE_CACHE_DIR", root.path())
        .env("DCC_MCP_UPDATE_POLICY_PATH", &policy_file)
        .output()
        .unwrap();
    assert!(off_health.status.success());
    let off_json: Value = serde_json::from_slice(&off_health.stdout).unwrap();
    assert!(off_json.get("cli_update").is_none());

    // Explicit `update check` still works even when policy=off.
    let explicit = cli_command()
        .args([
            "--base-url",
            &fixture.base_url,
            "--output",
            "json",
            "update",
            "check",
            "--binary",
            "dcc-mcp-server",
            "--current-version",
            "0.18.16",
        ])
        .env("DCC_MCP_UPDATE_POLICY_PATH", &policy_file)
        .output()
        .unwrap();
    assert!(explicit.status.success());
    let explicit_json: Value = serde_json::from_slice(&explicit.stdout).unwrap();
    assert_eq!(explicit_json["update_available"], true);
}

#[test]
fn update_skills_check_and_apply_refreshes_owned_skills_via_cli() {
    use std::io::Write as _;

    let mut zip_buf = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
        let opts = zip::write::SimpleFileOptions::default();
        writer
            .start_file("dcc-mcp/skills/dcc-mcp/SKILL.md", opts)
            .unwrap();
        writer
            .write_all(
                b"---\nname: dcc-mcp\ndescription: official\nmetadata:\n  dcc-mcp:\n    version: \"0.20.0\"\n  openclaw:\n    homepage: https://github.com/dcc-mcp/dcc-mcp-agent-plugins/blob/main/plugins/dcc-mcp/skills/dcc-mcp/SKILL.md\n---\n# updated\n",
            )
            .unwrap();
        writer.finish().unwrap();
    }
    let sha = sha256_hex(&zip_buf);
    let sums = format!("{sha}  dcc-mcp-agent-plugin-0.20.0.zip\n");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{addr}/dcc-mcp/dcc-mcp-agent-plugins");
    let tag_url = format!("{base}/releases/tag/v0.20.0");
    let app = Router::new()
        .route(
            "/dcc-mcp/dcc-mcp-agent-plugins/releases/latest",
            get(move || async move { axum::response::Redirect::temporary(&tag_url) }),
        )
        .route(
            "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.20.0/SHA256SUMS",
            get(move || async move { sums.clone() }),
        )
        .route(
            "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.20.0/dcc-mcp-agent-plugin-0.20.0.zip",
            get(move || async move { zip_buf.clone() }),
        );
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
    });

    let sandbox = TempDir::new().unwrap();
    let home = sandbox.path().join("home");
    let skill_dir = home.join(".agents/skills/dcc-mcp");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: dcc-mcp\ndescription: old\nmetadata:\n  dcc-mcp:\n    version: \"0.19.0\"\n  openclaw:\n    homepage: https://github.com/dcc-mcp/dcc-mcp-agent-plugins/blob/main/plugins/dcc-mcp/skills/dcc-mcp/SKILL.md\n---\n# old\n",
    )
    .unwrap();

    let check = isolated_cli_command(sandbox.path(), &home)
        .args(["--output", "json", "update", "skills", "--check"])
        .env("DCC_MCP_SKILL_SYNC_BASE_URL", &base)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let check_json: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check_json["status"], "updates_available");
    assert_eq!(check_json["skills_outdated"], 1);
    assert_eq!(check_json["reload_required"], false);

    let apply = isolated_cli_command(sandbox.path(), &home)
        .args(["--output", "json", "update", "skills", "--apply"])
        .env("DCC_MCP_SKILL_SYNC_BASE_URL", &base)
        .output()
        .unwrap();
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let apply_json: Value = serde_json::from_slice(&apply.stdout).unwrap();
    assert_eq!(apply_json["status"], "refreshed");
    assert_eq!(apply_json["sha256_verified"], true);
    assert_eq!(apply_json["skills_refreshed"], 1);
    assert_eq!(apply_json["reload_required"], true);
    assert!(
        std::fs::read_to_string(skill_dir.join("SKILL.md"))
            .unwrap()
            .contains("# updated")
    );

    let _ = shutdown_tx.send(());
    let _ = thread.join();
}

#[test]
fn staged_cli_update_surfaces_offline_skill_refresh_failure_without_failing_binary_stage() {
    let fixture = spawn_downloadable_update_fixture();
    let data = TempDir::new().unwrap();
    let home = data.path().join("home");
    let skill_dir = home.join(".agents/skills/dcc-mcp");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: dcc-mcp\ndescription: old\nmetadata:\n  dcc-mcp:\n    version: \"0.19.0\"\n  openclaw:\n    homepage: https://github.com/dcc-mcp/dcc-mcp-agent-plugins/blob/main/plugins/dcc-mcp/skills/dcc-mcp/SKILL.md\n---\n# old\n",
    )
    .unwrap();
    let dead_port = unused_loopback_port();
    let output = isolated_cli_command(data.path(), &home)
        .args([
            "--no-auto-gateway",
            "--no-update-maintenance",
            "--base-url",
            fixture.base_url.as_str(),
            "--output",
            "json",
            "update",
            "apply",
        ])
        .env(
            "DCC_MCP_CLI_UPDATE_MANIFEST_URL",
            format!("{}/cli-manifest.json", fixture.base_url),
        )
        .env(
            "DCC_MCP_SKILL_SYNC_BASE_URL",
            format!("http://127.0.0.1:{dead_port}/dcc-mcp/dcc-mcp-agent-plugins"),
        )
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "binary stage must not fail when paired skill refresh is offline; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let update: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(update["status"], "staged");
    assert_eq!(update["skills_refreshed"], 0);
    assert_eq!(update["reload_required"], false);
    assert_eq!(update["skills_refresh"]["status"], "failed");
    assert!(update["skills_refresh"]["error"].is_string());
}

#[test]
fn update_flag_aliases_match_subcommands_and_reject_conflicts() {
    let fixture = spawn_downloadable_update_fixture();
    let data = TempDir::new().unwrap();
    let home = data.path().join("home");

    let check_alias = isolated_cli_command(data.path(), &home)
        .args([
            "--no-auto-gateway",
            "--no-update-maintenance",
            "--base-url",
            &fixture.base_url,
            "--output",
            "json",
            "update",
            "--check",
        ])
        .env(
            "DCC_MCP_CLI_UPDATE_MANIFEST_URL",
            format!("{}/cli-manifest.json", fixture.base_url),
        )
        .output()
        .unwrap();
    assert!(
        check_alias.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_alias.stderr)
    );
    let check_json: Value = serde_json::from_slice(&check_alias.stdout).unwrap();
    assert_eq!(check_json["version_status"], "update_available");
    assert_eq!(check_json["update_available"], true);
    assert_eq!(check_json["latest_version"], "99.0.0");
    assert_eq!(check_json["policy"], "ask");
    assert_eq!(check_json["same_major"], false);
    assert_eq!(check_json["auto_eligible"], false);
    assert_eq!(check_json["update_command"], "dccmcp update apply");
    assert_eq!(
        check_json["policy_command"],
        "dccmcp update policy set auto --yes"
    );
    assert_eq!(check_json["refreshes_skills"], true);
    assert_eq!(check_json["skills_refreshed"], 0);
    assert_eq!(check_json["reload_required"], false);
    assert_eq!(
        check_json["update_policy"]["apply_command"],
        "dcc-mcp-cli update"
    );

    let apply_alias = run_staged_update(&fixture, &data, &["update", "--apply"]);
    assert!(
        apply_alias.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply_alias.stderr)
    );
    let apply_json: Value = serde_json::from_slice(&apply_alias.stdout).unwrap();
    assert_eq!(apply_json["status"], "staged");
    assert_eq!(apply_json["version_status"], "staged");
    assert_eq!(apply_json["skills_refreshed"], 0);
    assert_eq!(apply_json["reload_required"], false);
    assert_eq!(apply_json["update_command"], "dccmcp update apply");
    assert_eq!(apply_json["refreshes_skills"], true);

    for bad_args in [
        vec!["update", "--check", "--apply"],
        vec!["update", "--check", "policy"],
        vec!["update", "--apply", "inspect"],
    ] {
        let out = isolated_cli_command(data.path(), &home)
            .args(&bad_args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected clap conflict exit code 2 for {bad_args:?}"
        );
    }
}
