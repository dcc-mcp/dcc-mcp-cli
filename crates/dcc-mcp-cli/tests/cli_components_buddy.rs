//! Integration tests for `dcc-buddy` component registration and headless CLI no-op hooks.

use std::process::Command;

use serde_json::Value;

fn isolated_cli(root: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dcc-mcp-cli"));
    command
        .env("APPDATA", root)
        .env("XDG_DATA_HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("HOME", root)
        .env("LOCALAPPDATA", root)
        .env("USERPROFILE", root)
        .env("DCC_MCP_DISABLE_UPDATE_CHECK", "1")
        .env_remove("DCC_MCP_OUTPUT")
        .env_remove("DCC_MCP_GATEWAY_PROFILE")
        .env_remove("DCC_BUDDY_ENDPOINT")
        .env_remove("DCC_BUDDY_DISABLE");
    command
}

#[test]
fn components_status_accepts_dcc_buddy_and_reports_structured_json() {
    let root = tempfile::tempdir().unwrap();
    let output = isolated_cli(root.path())
        .args([
            "--no-update-maintenance",
            "--no-auto-gateway",
            "--output",
            "json",
            "components",
            "status",
            "dcc-buddy",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["component"], "dcc-buddy");
    assert!(matches!(
        report["status"].as_str(),
        Some("missing" | "ready" | "incompatible")
    ));
}

#[test]
fn components_ensure_dcc_buddy_requires_explicit_yes() {
    let root = tempfile::tempdir().unwrap();
    let output = isolated_cli(root.path())
        .args([
            "--no-update-maintenance",
            "--no-auto-gateway",
            "components",
            "ensure",
            "dcc-buddy",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--yes"), "got stderr: {stderr}");
}

#[test]
fn local_search_and_list_run_cleanly_when_buddy_disabled_or_absent() {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("registry");
    std::fs::create_dir_all(&registry).unwrap();

    for disable in [None, Some("1")] {
        let mut command = isolated_cli(root.path());
        command
            .args([
                "--no-update-maintenance",
                "--no-auto-gateway",
                "--gateway",
                "local",
                "--output",
                "json",
                "search",
            ])
            .env("DCC_MCP_REGISTRY_DIR", &registry)
            .env(
                "DCC_MCP_GATEWAY_PROFILES_FILE",
                root.path().join("profiles.json"),
            )
            .env(
                "DCC_BUDDY_ENDPOINT",
                r"\\.\pipe\dcc-buddy-absent-cli-test-9999",
            );
        if let Some(val) = disable {
            command.env("DCC_BUDDY_DISABLE", val);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "search failed (disable={disable:?}): {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["total"], 0);
        assert_eq!(report["source"], "local_mcp");
    }
}
