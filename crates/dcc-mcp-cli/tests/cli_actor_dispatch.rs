//! Exercise two independently launched CLI producers sharing an actor and a
//! registry. The IPC fixture records connection boundaries and acknowledges
//! each event like the resident companion. No desktop or real DCC is needed.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_buddy_protocol::{BuddyCommand, BuddyEvent, BuddyRole, BuddyStatus};
use axum::{Json, Router, routing::post};
use dcc_mcp_transport::discovery::{file_registry::FileRegistry, types::ServiceEntry};
use ipckit::LocalFrameListener;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};

const BUDGET: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_mcp_and_local_ui_share_identity_and_keep_independent_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let registry = FileRegistry::new(dir.path()).unwrap();
    let (observed, mut calls) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let app = Router::new().route("/mcp", post(move |Json(body): Json<Value>| {
        let observed = observed.clone();
        let gate = gate.clone();
        async move {
            let result = match body["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}),
                "tools/call" => {
                    let params = &body["params"];
                    observed.send(params.clone()).unwrap();
                    if params["name"] == "hold" {
                        tokio::time::timeout(BUDGET, gate.acquire()).await.unwrap().unwrap().forget();
                    }
                    json!({"content":[],"isError":false})
                }
                _ => json!({}),
            };
            Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
        }
    }));
    let app = app.route("/health", axum::routing::get(|| async { "ok" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", addr.port());
    entry.pid = Some(std::process::id());
    entry
        .metadata
        .insert("window_handle".into(), "0x1023".into());
    let instance = entry.instance_id.to_string();
    registry.register(entry).unwrap();
    let mut other = ServiceEntry::new("blender", "127.0.0.1", 1);
    other.pid = Some(std::process::id());
    other
        .metadata
        .insert("window_handle".into(), "0x5151".into());
    registry.register(other).unwrap();

    let endpoint = if cfg!(windows) {
        format!(r"\\.\pipe\cli-actor-{}", uuid::Uuid::new_v4())
    } else {
        dir.path().join("buddy.sock").to_string_lossy().into_owned()
    };
    let ipc = LocalFrameListener::bind(&endpoint).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = events.clone();
    let recorder = std::thread::spawn(move || {
        let mut readers = Vec::new();
        // Each real BuddyClient opens its ordinary and ordered connections.
        for connection in 0..6 {
            let mut stream = ipc.accept_timeout(BUDGET).unwrap();
            let log = log.clone();
            readers.push(std::thread::spawn(move || {
                while let Ok(Some(line)) = stream.read_line_timeout(BUDGET, 65536) {
                    let frame: agent_buddy_protocol::IpcFrame = serde_json::from_str(&line).unwrap();
                    match frame.command {
                        BuddyCommand::Emit { event, .. } => {
                            assert_eq!(frame.connection_owned, matches!(event, BuddyEvent::SessionStart { .. }));
                            log.lock().unwrap().push((connection,event));
                        }
                        BuddyCommand::Ping { token } => {
                            let pong = json!({"pong":token,"protocol_version":2,"capabilities":["connection_owned"],"version":"fixture","pid":std::process::id()});
                            stream.write_frame_timeout(&pong.to_string(), BUDGET).unwrap();
                        }
                        _ => {}
                    }
                }
            }));
        }
        for reader in readers {
            reader.join().unwrap();
        }
    });

    let meta =
        json!({"agent_context":{"parent_session_id":"lead-42","role":"model"},"trace":"kept"});
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dccmcp"));
        cmd.env("DCC_MCP_AGENT_SESSION_ID", "artist-42")
            .env("DCC_MCP_AGENT_PARENT_SESSION_ID", "lead-42")
            .env("DCC_MCP_AGENT_ROLE", "model")
            .env_remove("DCC_MCP_AGENT_LABEL")
            .env("DCC_MCP_REGISTRY_DIR", dir.path())
            .env(
                "DCC_MCP_GATEWAY_PROFILES_FILE",
                dir.path().join("profiles.json"),
            )
            .env("AGENT_BUDDY_ENDPOINT", &endpoint)
            // Only the temporary IPC listener receives these fixture events.
            .env_remove("AGENT_BUDDY_DISABLE")
            .env_remove("DCC_BUDDY_DISABLE")
            .env("AGENT_BUDDY_MODE", "force")
            .env("AGENT_BUDDY_AUTO_ENSURE", "0")
            .env("DCC_MCP_CUA_BINARY", dir.path().join("uninstalled.exe"))
            .env_remove("DCC_MCP_CLI_REQUIRE_GATEWAY")
            .env_remove("DCC_MCP_BASE_URL")
            .env_remove("DCC_MCP_GATEWAY_PROFILE")
            .env_remove("DCC_MCP_CLI_TRANSPORT")
            .args([
                "--no-update-maintenance",
                "--no-auto-gateway",
                "--output",
                "json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    };
    let first = command()
        .args([
            "mcp",
            "tools",
            "call",
            "--url",
            &format!("http://{addr}/mcp"),
            "--name",
            "hold",
            "--json",
            r#"{"hwnd":999}"#,
        ])
        .spawn()
        .unwrap();
    let first_call = tokio::time::timeout(BUDGET, calls.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first_call["_meta"]["agent_context"]["session_id"],
        "artist-42"
    );
    assert_eq!(
        first_call["_meta"]["agent_context"]["parent_session_id"],
        "lead-42"
    );
    assert_eq!(first_call["_meta"]["agent_context"]["role"], "model");

    let second = command()
        .env("DCC_MCP_AGENT_ROLE", "rig")
        .env("DCC_MCP_AGENT_PARENT_SESSION_ID", "other")
        .args([
            "ui-control",
            "snapshot",
            "--dcc-type",
            "maya",
            "--instance-id",
            &instance,
            "--meta-json",
            &meta.to_string(),
        ])
        .spawn()
        .unwrap();
    let forwarded = tokio::time::timeout(BUDGET, calls.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(forwarded["name"], "ui_control__snapshot");
    assert_eq!(
        forwarded["_meta"]["agent_context"],
        first_call["_meta"]["agent_context"]
    );
    assert_eq!(forwarded["_meta"]["trace"], "kept");
    let second = second.wait_with_output().unwrap();
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    {
        let log = events.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|(_, e)| matches!(e, BuddyEvent::SessionStart { .. }))
                .count(),
            2
        );
        assert_eq!(
            log.iter()
                .filter(|(_, e)| matches!(e, BuddyEvent::SessionEnd { .. }))
                .count(),
            1
        );
    }
    release.add_permits(1);
    let first = first.wait_with_output().unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let anonymous = command()
        .env_remove("DCC_MCP_AGENT_SESSION_ID")
        .args([
            "mcp",
            "tools",
            "call",
            "--url",
            &format!("http://{addr}/mcp"),
            "--name",
            "read",
        ])
        .spawn()
        .unwrap();
    let params = tokio::time::timeout(BUDGET, calls.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(params.get("_meta").is_none());
    assert!(anonymous.wait_with_output().unwrap().status.success());
    recorder.join().unwrap();
    let record = dir.path().join("cua-mcp.json");
    std::fs::write(
        &record,
        json!({"service":"dcc-cua","version":"1.26.0","pid":std::process::id(),
        "host":"127.0.0.1","port":addr.port(),"url":format!("http://{addr}/mcp"),
        "health_url":format!("http://{addr}/health"),"endpoint":"fixture"})
        .to_string(),
    )
    .unwrap();
    let cua = command()
        .env("DCC_CUA_MCP_DISCOVERY_PATH", &record)
        .env("AGENT_BUDDY_MODE", "off")
        .args(["call", "start_task", "--dcc-type", "cua"])
        .spawn()
        .unwrap();
    let params = tokio::time::timeout(BUDGET, calls.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        params["_meta"]["agent_context"],
        first_call["_meta"]["agent_context"]
    );
    assert!(cua.wait_with_output().unwrap().status.success());
    let log = events.lock().unwrap();
    let mut owners = std::collections::HashSet::new();
    for (socket, event) in log.iter() {
        match event {
            BuddyEvent::SessionStart {
                session,
                role,
                parent,
                target,
                ..
            } => {
                assert_eq!(session, "artist-42");
                assert_eq!(role, &BuddyRole::Model);
                assert_eq!(parent.as_deref(), Some("lead-42"));
                let target = target.as_ref().unwrap();
                assert_eq!(target.hwnd, (!cfg!(windows)).then_some(0x1023));
                assert_eq!(target.pid, Some(std::process::id()));
                assert!(owners.insert(socket));
            }
            BuddyEvent::SessionEnd { session } => {
                assert_eq!(session, "artist-42");
                assert!(owners.remove(socket));
            }
            BuddyEvent::Status {
                session, target, ..
            } if session == "dccmcp-cli" => {
                assert!(target.as_ref().unwrap().hwnd.is_none());
            }
            BuddyEvent::Status {
                session,
                status,
                target,
                ..
            } => {
                assert!(owners.contains(socket));
                assert_eq!(session, "artist-42");
                assert!(matches!(status, BuddyStatus::Busy | BuddyStatus::Done));
                assert_eq!(
                    target.as_ref().unwrap().hwnd,
                    (!cfg!(windows)).then_some(0x1023)
                );
            }
            _ => {}
        }
    }
    assert!(owners.is_empty());
    server.abort();
}
