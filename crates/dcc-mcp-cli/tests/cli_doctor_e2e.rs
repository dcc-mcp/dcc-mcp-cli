//! End-to-end coverage for `dcc-mcp-cli doctor` adapter import probes.
//!
//! Kept separate from `cli_e2e.rs` so that file stays under the repository's
//! Rust test-file line limit.

mod support;

use dcc_mcp_transport::discovery::file_registry::{FileRegistry, registry_write_diagnostics};
use dcc_mcp_transport::discovery::types::ServiceEntry;
use dcc_mcp_transport::discovery::types::ServiceStatus;
use tempfile::{NamedTempFile, TempDir};

use support::*;

#[test]
fn explicit_registry_commands_do_not_require_user_home() {
    let fixture = spawn_gateway_fixture();
    let port = fixture.base_url.rsplit(':').next().unwrap();
    let registry = TempDir::new().unwrap();
    let profiles = NamedTempFile::new().unwrap();
    let registry_s = registry.path().to_str().unwrap();
    let profiles_s = profiles.path().to_str().unwrap();
    for args in [
        vec!["doctor", "--gateway-port", port],
        vec!["gateway", "status", "--port", port],
        vec!["gateway", "daemon", "status", "--port", port],
    ] {
        let mut command = vec![
            "--no-update-maintenance",
            "--auto-gateway-bin",
            env!("CARGO_BIN_EXE_dcc-mcp-cli"),
        ];
        command.extend(args);
        command.extend(["--registry-dir", registry_s]);
        let result = run_json_with_env_removed(
            &command,
            &[
                (
                    if cfg!(windows) { "USERPROFILE" } else { "HOME" },
                    "relative-home",
                ),
                ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s),
                ("DCC_MCP_PYTHON_EXECUTABLE", ""),
            ],
            &[
                "DCC_MCP_REGISTRY_DIR",
                "DCC_MCP_GATEWAY_PROFILE",
                "DCC_MCP_BASE_URL",
            ],
        );
        if let Some(local) = result.get("local") {
            assert_eq!(local["registry_dir"], registry_s);
        } else {
            assert_eq!(result["healthy"], true);
            assert_eq!(result["registry_dir"], registry_s);
        }
    }
}

#[tokio::test]
async fn doctor_healthy_gateway_does_not_repair_registry_to_recover_missing_pidfile() {
    let registry = TempDir::new().unwrap();
    let path = registry.path().join("services.json");
    std::fs::write(&path, "private-invalid-json").unwrap();
    std::fs::create_dir(registry.path().join("services.lock")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route("/health", axum::routing::get(|| async { "ok" }));
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let profiles = NamedTempFile::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let doctor = tokio::task::spawn_blocking(move || {
        run_json_with_env(
            &[
                "--auto-gateway-bin",
                env!("CARGO_BIN_EXE_dcc-mcp-cli"),
                "doctor",
                "--gateway-port",
                &port.to_string(),
            ],
            &[
                ("DCC_MCP_REGISTRY_DIR", &registry_s),
                ("DCC_MCP_GATEWAY_PROFILES_FILE", &profiles_s),
                ("DCC_MCP_PYTHON_EXECUTABLE", ""),
            ],
        )
    })
    .await
    .unwrap();
    task.abort();
    assert_eq!(doctor["gateway"]["status"]["healthy"], true);
    assert_eq!(doctor["gateway"]["status"]["pid"], serde_json::Value::Null);
    assert_eq!(doctor["local"]["inventory"]["ok"], false);
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "private-invalid-json"
    );
    assert_eq!(std::fs::read_dir(registry.path()).unwrap().count(), 2);
}

#[test]
fn doctor_registry_snapshot_does_not_create_prune_or_quarantine() {
    for content in [None, Some("invalid-private-registry"), Some("\0\0")] {
        let root = TempDir::new().unwrap();
        let registry = root.path().join("registry");
        if let Some(content) = content {
            std::fs::create_dir(&registry).unwrap();
            std::fs::write(registry.join("services.json"), content).unwrap();
        }
        let profiles = NamedTempFile::new().unwrap();
        let registry_s = registry.to_string_lossy().to_string();
        let profiles_s = profiles.path().to_string_lossy().to_string();
        let port = unused_loopback_port().to_string();
        let doctor = run_json_with_env(
            &[
                "--auto-gateway-bin",
                env!("CARGO_BIN_EXE_dcc-mcp-cli"),
                "doctor",
                "--gateway-port",
                &port,
            ],
            &[
                ("DCC_MCP_REGISTRY_DIR", &registry_s),
                ("DCC_MCP_GATEWAY_PROFILES_FILE", &profiles_s),
                ("DCC_MCP_PYTHON_EXECUTABLE", ""),
            ],
        );
        let inventory = &doctor["local"]["inventory"];
        assert_eq!(inventory["mode"], "read_only_snapshot");
        if let Some(content) = content {
            assert_eq!(inventory["ok"], false);
            assert_eq!(inventory["operation"], "read_registry_snapshot");
            assert_eq!(inventory["os_error"], serde_json::Value::Null);
            assert!(
                !inventory["error"]
                    .as_str()
                    .unwrap()
                    .contains("invalid-private")
            );
            assert_eq!(
                std::fs::read_to_string(registry.join("services.json")).unwrap(),
                content
            );
            assert_eq!(std::fs::read_dir(&registry).unwrap().count(), 1);
        } else {
            assert_eq!(inventory["ok"], true);
            assert_eq!(inventory["total"], 0);
            assert!(!registry.exists());
        }
    }
}

/// Registry diagnostics are durable, so a child doctor process observes writer counters.
#[test]
fn doctor_reads_registry_diagnostics_written_by_parent() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();

    let registry_handle = FileRegistry::new(registry.path()).unwrap();
    let maya = ServiceEntry::new("maya", "127.0.0.1", 19120);
    registry_handle.register(maya.clone()).unwrap();
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(registry.path().join("services.lock"))
        .unwrap();
    fs4::FileExt::try_lock(&holder).unwrap();
    // Heartbeats live in per-instance `.hb` files, so a held services.lock
    // must not block them or record a heartbeat lock timeout.
    registry_handle.heartbeat(&maya.key()).unwrap();
    let _ = registry_handle
        .update_status(&maya.key(), ServiceStatus::Busy)
        .unwrap_err();
    drop(holder);
    registry_handle.heartbeat(&maya.key()).unwrap();
    let expected = registry_write_diagnostics(registry.path());
    assert_eq!(expected.heartbeat_lock_timeouts, 0);
    assert!(expected.other_write_lock_timeouts >= 1);
    assert!(expected.last_heartbeat_write_ms.is_some());

    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            env!("CARGO_BIN_EXE_dcc-mcp-cli"),
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &[
            ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
            ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
            ("DCC_MCP_PYTHON_EXECUTABLE", ""),
        ],
    );

    let diagnostics = &doctor["local"]["registry_write_diagnostics"];
    assert_eq!(diagnostics["heartbeat_lock_timeouts"].as_u64(), Some(0));
    assert!(
        diagnostics["other_write_lock_timeouts"]
            .as_u64()
            .is_some_and(|count| count >= 1)
    );
    assert!(diagnostics["last_heartbeat_write_ms"].is_number());
}

#[test]
fn doctor_adapter_imports_skip_without_an_interpreter() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_dcc-mcp-cli");
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    file_registry
        .register(ServiceEntry::new("maya", "127.0.0.1", 18080))
        .unwrap();

    let envs = [
        ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
        ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("DCC_MCP_PYTHON_EXECUTABLE", ""),
    ];

    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );

    assert_eq!(doctor["local"]["inventory"]["total"], 1);
    // The registered DCC type is observed, so the probe is attempted.
    assert_eq!(doctor["adapter_imports"]["total"], 1);
    let probe = &doctor["adapter_imports"]["probes"][0];
    assert_eq!(probe["dcc_type"], "maya");
    assert_eq!(probe["distribution"], "dcc-mcp-maya");
    assert_eq!(probe["module"], "dcc_mcp_maya");
    // No interpreter configured means "not checked", never "broken".
    assert_eq!(probe["status"], "unavailable");
    assert_eq!(probe["reason"], "no_interpreter");
    assert_eq!(doctor["adapter_imports"]["failures"], 0);
    assert_eq!(doctor["status"], "ok");
}

/// Locate a real interpreter, so the test can skip cleanly when none exists.
fn real_python() -> Option<String> {
    for var in ["PYTHON", "PYTHON3"] {
        if let Some(path) = std::env::var(var)
            .ok()
            .filter(|path| !path.trim().is_empty())
        {
            return Some(path);
        }
    }
    for candidate in ["python3", "python"] {
        // `continue`, not `?`: a candidate that cannot be spawned at all (no
        // such file) must not prevent trying the remaining candidates.
        let Ok(probe) = std::process::Command::new(candidate)
            .arg("-c")
            .arg("import sys; sys.stdout.write(sys.executable)")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        if probe.status.success() {
            let path = String::from_utf8_lossy(&probe.stdout).trim().to_string();
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

/// The headline capability of PIP-3530, on a real interpreter: distribution
/// metadata present but the module gone (an editable install whose source
/// checkout was deleted) must be graded `unimportable`, not silently `ok`.
#[test]
fn doctor_flags_unimportable_adapter_on_a_real_interpreter() {
    let Some(python) = real_python() else {
        eprintln!("skipping: no python interpreter available");
        return;
    };

    // A fake site-packages holding only `*.dist-info`: the module is absent,
    // which is exactly the broken-editable-install shape. The synthetic dcc
    // type keeps the probe independent of what the runner has installed.
    let site = TempDir::new().unwrap();
    let dist_info = site.path().join("dcc_mcp_mayaprobe-9.9.9.dist-info");
    std::fs::create_dir_all(&dist_info).unwrap();
    std::fs::write(
        dist_info.join("METADATA"),
        "Metadata-Version: 2.1\nName: dcc-mcp-mayaprobe\nVersion: 9.9.9\n",
    )
    .unwrap();

    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    file_registry
        .register(ServiceEntry::new("mayaprobe", "127.0.0.1", 18080))
        .unwrap();

    let output = cli_command()
        .args([
            "--output",
            "json",
            "doctor",
            "--registry-dir",
            &registry_s,
            "--gateway-port",
            &port_s,
            "--adapter-python",
            &format!("mayaprobe={python}"),
        ])
        .env("DCC_MCP_REGISTRY_DIR", &registry_s)
        .env("DCC_MCP_GATEWAY_PROFILES_FILE", &profiles_s)
        .env("PYTHONPATH", site.path())
        .env_remove("DCC_MCP_PYTHON_EXECUTABLE")
        .output()
        .unwrap();

    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("doctor did not emit JSON: {err}"));
    let probe = &value["adapter_imports"]["probes"][0];

    assert_eq!(probe["distribution"], "dcc-mcp-mayaprobe");
    assert_eq!(probe["module"], "dcc_mcp_mayaprobe");
    // Distribution metadata is visible, but the import fails.
    assert_eq!(probe["dist_version"], "9.9.9");
    assert_eq!(probe["imported"], false);
    assert_eq!(probe["error_type"], "ModuleNotFoundError");
    assert_eq!(probe["status"], "unimportable");

    // The whole point of PIP-3530: a broken install must not look healthy.
    assert_eq!(value["adapter_imports"]["failures"], 1);
    assert_eq!(value["status"], "degraded");
    assert!(
        !output.status.success(),
        "doctor must exit non-zero for a broken adapter install"
    );
}

/// An unlaunchable interpreter is also "not checked", not a broken adapter.
#[test]
fn doctor_adapter_imports_report_unlaunchable_interpreters() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_dcc-mcp-cli");
    let missing = registry.path().join("no-such-python");
    let missing_s = missing.to_string_lossy().to_string();

    let envs = [
        ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
        ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
    ];

    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
            "--adapter-python",
            &format!("maya={missing_s}"),
        ],
        &envs,
    );

    assert_eq!(doctor["adapter_imports"]["total"], 1);
    let probe = &doctor["adapter_imports"]["probes"][0];
    assert_eq!(probe["dcc_type"], "maya");
    assert_eq!(probe["python_source"], "cli_override");
    assert_eq!(probe["status"], "unavailable");
    assert!(
        probe["reason"]
            .as_str()
            .unwrap()
            .starts_with("interpreter_not_launchable"),
        "reason was {}",
        probe["reason"]
    );
    assert_eq!(doctor["adapter_imports"]["failures"], 0);
    assert_eq!(doctor["status"], "ok");
}

#[test]
fn doctor_reports_local_defaults_without_starting_gateway() {
    let port = unused_loopback_port();
    let port_s = port.to_string();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cli_bin = env!("CARGO_BIN_EXE_dcc-mcp-cli");
    let envs = [
        ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
        ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
    ];

    let doctor = run_json_with_env(
        &[
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );

    assert_eq!(doctor["status"], "ok");
    assert_eq!(doctor["cli"]["name"], "dcc-mcp-cli");
    assert!(doctor["cli"]["version"].as_str().unwrap().starts_with("0."));
    assert_eq!(doctor["profile"]["stored_current"], "local");
    assert_eq!(doctor["profile"]["selected"]["name"], "local");
    assert_eq!(doctor["profile"]["selected"]["mode"], "local");
    assert_eq!(doctor["control"]["route"], "gateway");
    assert_eq!(doctor["control"]["gateway_stats_recorded"], true);

    let direct_doctor = run_json_with_env(
        &[
            "--no-auto-gateway",
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );
    assert_eq!(direct_doctor["control"]["route"], "local_mcp_direct");
    assert_eq!(direct_doctor["control"]["gateway_stats_recorded"], false);

    let mcp_doctor = run_json_with_env(
        &[
            "--transport",
            "mcp",
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );
    assert_eq!(mcp_doctor["control"]["route"], "local_mcp_direct");
    assert_eq!(mcp_doctor["control"]["gateway_stats_recorded"], false);

    let rest_doctor = run_json_with_env(
        &[
            "--no-auto-gateway",
            "--transport",
            "rest",
            "--auto-gateway-bin",
            cli_bin,
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );
    assert_eq!(rest_doctor["control"]["route"], "gateway");
    assert_eq!(rest_doctor["control"]["gateway_stats_recorded"], true);
    assert_eq!(doctor["local"]["registry_dir"], registry_s);
    assert_eq!(doctor["local"]["inventory"]["ok"], true);
    assert_eq!(doctor["local"]["inventory"]["total"], 0);
    assert_eq!(doctor["local"]["inventory"]["direct_control"]["ready"], 0);
    assert_eq!(
        doctor["local"]["inventory"]["direct_control"]["not_ready"],
        0
    );
    assert_eq!(doctor["local"]["inventory"]["capabilities"]["reported"], 0);
    assert_eq!(
        doctor["gateway"]["capability_inventory_source"],
        "local_registry_unknown"
    );
    assert_eq!(doctor["gateway"]["auto_start_enabled"], true);
    assert_eq!(
        doctor["gateway"]["default_base_url"],
        format!("http://127.0.0.1:{port}")
    );
    assert_eq!(doctor["gateway"]["status"]["healthy"], false);
    assert_eq!(doctor["server_binary"]["status"], "ok");
    assert_eq!(doctor["server_binary"]["source"], "explicit");
    assert_eq!(doctor["server_binary"]["path"], cli_bin);
    assert_eq!(doctor["server_binary"]["would_download_if_started"], false);
    assert!(
        doctor["server_binary"]["version"]
            .as_str()
            .unwrap()
            .contains(concat!("dccmcp ", env!("CARGO_PKG_VERSION")))
    );
}

#[test]
fn doctor_reports_capabilities_from_live_gateway_inventory() {
    let fixture = spawn_gateway_fixture();
    let port = fixture
        .base_url
        .rsplit(':')
        .next()
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();

    let doctor = run_json_with_env(
        &[
            "--no-auto-gateway",
            "doctor",
            "--gateway-host",
            "127.0.0.1",
            "--gateway-port",
            &port.to_string(),
        ],
        &[
            ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
            ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ],
    );

    assert_eq!(
        doctor["gateway"]["capability_inventory_source"],
        "gateway_v1_instances"
    );
    let capabilities = &doctor["local"]["inventory"]["capabilities"];
    assert_eq!(capabilities["reported"], 1);
    assert_eq!(capabilities["with_loaded_skills"], 1);
    assert_eq!(capabilities["with_tools"], 1);
    assert_eq!(capabilities["total_loaded_skills"], 1);
    assert_eq!(capabilities["total_tool_count"], 7);
    assert_eq!(capabilities["unknown_instances"], serde_json::json!([]));
}

#[test]
fn doctor_cold_start_reports_download_on_start_with_cli_fallback() {
    let port = unused_loopback_port();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cache_dir = TempDir::new().unwrap();
    let cache_s = cache_dir.path().to_string_lossy().to_string();

    let doctor = run_json_with_env(
        &["doctor", "--gateway-port", &port.to_string()],
        &[
            ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
            ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
            ("LOCALAPPDATA", cache_s.as_str()),
            ("XDG_CACHE_HOME", cache_s.as_str()),
            ("HOME", cache_s.as_str()),
            ("DCC_MCP_PYTHON_EXECUTABLE", ""),
        ],
    );

    assert_eq!(doctor["server_binary"]["status"], "ok");
    assert!(
        matches!(
            doctor["server_binary"]["source"].as_str(),
            Some("download_on_start" | "same_dir")
        ),
        "unexpected server_binary: {}",
        doctor["server_binary"]
    );
    if doctor["server_binary"]["source"] == "download_on_start" {
        assert_eq!(doctor["server_binary"]["provider"], "dcc-mcp-server");
        assert_eq!(doctor["server_binary"]["would_download_if_started"], true);
        assert_eq!(doctor["server_binary"]["path"], serde_json::Value::Null);
        assert_eq!(
            doctor["server_binary"]["fallback_provider"],
            doctor["cli"]["name"]
        );
        assert!(doctor["server_binary"]["fallback_path"].is_string());
        assert_eq!(doctor["gateway"]["provider"], "download_on_start");
    }
}

#[test]
fn doctor_cold_start_then_list_fallback_reports_running_cli_builtin() {
    let port = unused_loopback_port();
    let download_port = unused_loopback_port();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cache_dir = TempDir::new().unwrap();
    let cache_s = cache_dir.path().to_string_lossy().to_string();
    let download_base = format!("http://127.0.0.1:{download_port}");
    let port_s = port.to_string();
    let envs = [
        ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
        ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("LOCALAPPDATA", cache_s.as_str()),
        ("XDG_CACHE_HOME", cache_s.as_str()),
        ("HOME", cache_s.as_str()),
        ("DCC_MCP_GATEWAY_DOWNLOAD_BASE", download_base.as_str()),
        ("DCC_MCP_PYTHON_EXECUTABLE", ""),
    ];

    let cold_doctor = run_json_with_env(&["doctor", "--gateway-port", &port_s], &envs);
    if cold_doctor["server_binary"]["source"] == "same_dir" {
        return;
    }
    assert_eq!(cold_doctor["gateway"]["status"]["healthy"], false);
    assert_eq!(cold_doctor["gateway"]["provider"], "download_on_start");
    assert_eq!(cold_doctor["server_binary"]["source"], "download_on_start");
    assert_eq!(
        cold_doctor["server_binary"]["fallback_provider"],
        cold_doctor["cli"]["name"]
    );

    let gateway_url = format!("http://127.0.0.1:{port_s}");
    let list_payload = run_json_with_env(&["--base-url", &gateway_url, "list"], &envs);
    assert_eq!(list_payload["total"], 0);

    let running_doctor = run_json_with_env(&["doctor", "--gateway-port", &port_s], &envs);
    assert_eq!(running_doctor["gateway"]["status"]["healthy"], true);
    assert!(running_doctor["gateway"]["status"]["pid"].is_number());
    assert_eq!(
        running_doctor["gateway"]["provider"],
        running_doctor["cli"]["name"]
    );
    assert_eq!(running_doctor["server_binary"]["source"], "cli_builtin");
    assert_eq!(
        running_doctor["server_binary"]["provider"],
        running_doctor["cli"]["name"]
    );
    assert_eq!(
        running_doctor["server_binary"]["would_download_if_started"],
        false
    );
    assert!(running_doctor["server_binary"]["path"].is_string());

    let _ = run_json_with_env(&["gateway", "stop", "--port", &port_s], &envs);
}

#[test]
fn doctor_running_cli_builtin_ignores_newly_cached_standalone_binary() {
    let port = unused_loopback_port();
    let download_port = unused_loopback_port();
    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cache_dir = TempDir::new().unwrap();
    let cache_s = cache_dir.path().to_string_lossy().to_string();
    let download_base = format!("http://127.0.0.1:{download_port}");
    let port_s = port.to_string();
    let envs = [
        ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
        ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("LOCALAPPDATA", cache_s.as_str()),
        ("XDG_CACHE_HOME", cache_s.as_str()),
        ("HOME", cache_s.as_str()),
        ("DCC_MCP_GATEWAY_DOWNLOAD_BASE", download_base.as_str()),
        ("DCC_MCP_PYTHON_EXECUTABLE", ""),
    ];

    let cold_doctor = run_json_with_env(&["doctor", "--gateway-port", &port_s], &envs);
    if cold_doctor["server_binary"]["source"] == "same_dir" {
        return;
    }

    let gateway_url = format!("http://127.0.0.1:{port_s}");
    let list_payload = run_json_with_env(&["--base-url", &gateway_url, "list"], &envs);
    assert_eq!(list_payload["total"], 0);

    #[cfg(target_os = "macos")]
    let cache_root = cache_dir.path().join("Library").join("Caches");
    #[cfg(not(target_os = "macos"))]
    let cache_root = cache_dir.path().to_path_buf();

    let cached_dir = cache_root
        .join("dcc-mcp")
        .join("gateway")
        .join(env!("DCC_MCP_BUNDLED_CORE_VERSION"));
    std::fs::create_dir_all(&cached_dir).unwrap();
    #[cfg(windows)]
    let cached_name = "dcc-mcp-server.exe";
    #[cfg(not(windows))]
    let cached_name = "dcc-mcp-server";
    let cached_bin = cached_dir.join(cached_name);
    std::fs::write(&cached_bin, b"standalone").unwrap();

    let running_doctor = run_json_with_env(&["doctor", "--gateway-port", &port_s], &envs);
    assert_eq!(running_doctor["gateway"]["status"]["healthy"], true);
    assert_eq!(
        running_doctor["gateway"]["provider"],
        running_doctor["cli"]["name"]
    );
    assert_eq!(running_doctor["server_binary"]["source"], "cli_builtin");
    assert_eq!(
        running_doctor["server_binary"]["provider"],
        running_doctor["cli"]["name"]
    );
    assert_ne!(
        running_doctor["server_binary"]["path"].as_str(),
        Some(cached_bin.to_string_lossy().as_ref())
    );

    let _ = run_json_with_env(&["gateway", "stop", "--port", &port_s], &envs);

    let stopped_doctor = run_json_with_env(&["doctor", "--gateway-port", &port_s], &envs);
    assert_eq!(stopped_doctor["gateway"]["status"]["healthy"], false);
    assert_eq!(stopped_doctor["server_binary"]["source"], "cache");
    assert_eq!(
        stopped_doctor["server_binary"]["path"].as_str(),
        Some(cached_bin.to_string_lossy().as_ref())
    );
}

#[test]
fn doctor_dual_port_shared_registry_attributes_each_port_to_its_own_gateway() {
    use dcc_mcp_transport::discovery::{
        file_registry::FileRegistry,
        types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry},
    };

    let fixture1 = spawn_gateway_fixture();
    let fixture2 = spawn_gateway_fixture();
    let port1_s = fixture1.base_url.rsplit(':').next().unwrap().to_string();
    let port2_s = fixture2.base_url.rsplit(':').next().unwrap().to_string();
    let port1 = port1_s.parse::<u16>().unwrap();
    let port2 = port2_s.parse::<u16>().unwrap();

    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cache_dir = TempDir::new().unwrap();
    let cache_s = cache_dir.path().to_string_lossy().to_string();
    let envs = [
        ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
        ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("LOCALAPPDATA", cache_s.as_str()),
        ("XDG_CACHE_HOME", cache_s.as_str()),
        ("HOME", cache_s.as_str()),
        ("DCC_MCP_PYTHON_EXECUTABLE", ""),
    ];

    // Port 2 overwrites the shared gateway.pid with its own live PID and registers its sentinel,
    // while Port 1 has no matching sentinel in the shared registry.
    let pid2 = std::process::id();
    std::fs::write(registry.path().join("gateway.pid"), pid2.to_string()).unwrap();
    let registry_handle = FileRegistry::new(registry.path()).unwrap();
    let mut sentinel2 = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", port2);
    sentinel2.metadata.insert(
        "gateway_health_url".to_string(),
        format!("http://127.0.0.1:{port2}/health"),
    );
    sentinel2
        .metadata
        .insert("gateway_process_pid".to_string(), pid2.to_string());
    registry_handle.register(sentinel2).unwrap();

    let doctor1_unattributed = run_json_with_env(
        &[
            "--no-update-maintenance",
            "doctor",
            "--gateway-port",
            &port1_s,
        ],
        &envs,
    );
    assert_eq!(doctor1_unattributed["gateway"]["status"]["healthy"], true);
    assert_eq!(
        doctor1_unattributed["gateway"]["status"]["pid"],
        serde_json::Value::Null
    );
    assert_eq!(doctor1_unattributed["gateway"]["status"]["alive"], false);
    assert_eq!(doctor1_unattributed["gateway"]["provider"], "unknown");

    // Once Port 1 also has its own __gateway__ sentinel, doctor resolves Port 1's sentinel PID
    // and Port 2's sentinel PID independently despite the shared gateway.pid.
    let mut sentinel1 = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", port1);
    sentinel1.metadata.insert(
        "gateway_health_url".to_string(),
        format!("http://127.0.0.1:{port1}/health"),
    );
    sentinel1
        .metadata
        .insert("gateway_process_pid".to_string(), pid2.to_string());
    registry_handle.register(sentinel1).unwrap();

    let doctor1 = run_json_with_env(
        &[
            "--no-update-maintenance",
            "doctor",
            "--gateway-port",
            &port1_s,
        ],
        &envs,
    );
    let doctor2 = run_json_with_env(
        &[
            "--no-update-maintenance",
            "doctor",
            "--gateway-port",
            &port2_s,
        ],
        &envs,
    );

    assert_eq!(doctor1["gateway"]["status"]["healthy"], true);
    assert_eq!(doctor1["gateway"]["status"]["pid"], pid2);
    assert_eq!(doctor1["gateway"]["status"]["alive"], true);

    assert_eq!(doctor2["gateway"]["status"]["healthy"], true);
    assert_eq!(doctor2["gateway"]["status"]["pid"], pid2);
    assert_eq!(doctor2["gateway"]["status"]["alive"], true);
}

#[test]
fn doctor_independent_gateway_does_not_report_cli_builtin() {
    use dcc_mcp_transport::discovery::{
        file_registry::FileRegistry,
        types::{GATEWAY_SENTINEL_DCC_TYPE, ServiceEntry},
    };

    let fixture = spawn_gateway_fixture();
    let port_s = fixture.base_url.rsplit(':').next().unwrap().to_string();
    let port = port_s.parse::<u16>().unwrap();

    let registry = TempDir::new().unwrap();
    let registry_s = registry.path().to_string_lossy().to_string();
    let profiles = NamedTempFile::new().unwrap();
    let profiles_s = profiles.path().to_string_lossy().to_string();
    let cache_dir = TempDir::new().unwrap();
    let cache_s = cache_dir.path().to_string_lossy().to_string();
    let envs = [
        ("DCC_MCP_REGISTRY_DIR", registry_s.as_str()),
        ("DCC_MCP_GATEWAY_PROFILES_FILE", profiles_s.as_str()),
        ("LOCALAPPDATA", cache_s.as_str()),
        ("XDG_CACHE_HOME", cache_s.as_str()),
        ("HOME", cache_s.as_str()),
        ("DCC_MCP_PYTHON_EXECUTABLE", ""),
    ];

    let mut sentinel = ServiceEntry::new(GATEWAY_SENTINEL_DCC_TYPE, "127.0.0.1", port);
    sentinel.metadata.insert(
        "gateway_health_url".to_string(),
        format!("http://127.0.0.1:{port}/health"),
    );
    sentinel.metadata.insert(
        "gateway_process_pid".to_string(),
        std::process::id().to_string(),
    );
    FileRegistry::new(registry.path())
        .unwrap()
        .register(sentinel)
        .unwrap();

    let doctor = run_json_with_env(
        &[
            "--no-update-maintenance",
            "doctor",
            "--gateway-port",
            &port_s,
        ],
        &envs,
    );
    if doctor["server_binary"]["source"] == "same_dir" {
        return;
    }

    assert_eq!(doctor["gateway"]["status"]["healthy"], true);
    assert_eq!(doctor["gateway"]["provider"], "unknown");
    assert_ne!(doctor["server_binary"]["source"], "cli_builtin");
    assert_eq!(doctor["server_binary"]["source"], "unknown");
    assert_eq!(doctor["server_binary"]["status"], "unknown");
    assert_eq!(doctor["server_binary"]["provider"], serde_json::Value::Null);
    assert_eq!(doctor["server_binary"]["path"], serde_json::Value::Null);
    assert_eq!(doctor["server_binary"]["would_download_if_started"], false);
}
