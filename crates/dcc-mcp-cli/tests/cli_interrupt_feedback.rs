//! A real SIGINT must leave acknowledged terminal feedback before process exit.
#![cfg(unix)]

use axum::{Json, Router, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct BuddyServer {
    running: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    events: mpsc::Receiver<Value>,
}

impl BuddyServer {
    fn start(path: &std::path::Path) -> Self {
        let listener = UnixListener::bind(path).expect("bind owned Buddy socket");
        listener.set_nonblocking(true).unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let active = running.clone();
        let (sender, events) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut clients = Vec::new();
            while active.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_millis(50)))
                            .unwrap();
                        let running = active.clone();
                        let sender = sender.clone();
                        clients.push(std::thread::spawn(move || {
                            let mut reader = BufReader::new(stream);
                            let mut terminal = false;
                            while running.load(Ordering::Acquire) {
                                let mut line = String::new();
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {}
                                    Err(error) if matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => continue,
                                    Err(_) => break,
                                }
                                let value: Value = serde_json::from_str(&line).unwrap();
                                if value["cmd"] == "emit" {
                                    terminal = value["event"]["type"] == "status"
                                        && value["event"]["status"] == "failed";
                                    sender.send(value["event"].clone()).unwrap();
                                } else if value["cmd"] == "ping" {
                                    if terminal {
                                        // Exercise a slow terminal acknowledgement beyond the
                                        // normal progress-event budget.
                                        std::thread::sleep(Duration::from_millis(200));
                                        // Publish the receipt before releasing the child from
                                        // its acknowledgement wait, so exit cannot race it.
                                        sender.send(json!({"type":"terminal_ack"})).unwrap();
                                    }
                                    let reply = json!({"pong":value["token"], "version":"test", "protocol_version":2, "capabilities":["connection_owned"], "pid":std::process::id()});
                                    if writeln!(reader.get_mut(), "{reply}").is_err() {
                                        break;
                                    }
                                }
                            }
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("accept owned Buddy connection: {error}"),
                }
            }
            for client in clients {
                client.join().unwrap();
            }
        });
        Self {
            running,
            thread: Some(thread),
            events,
        }
    }
}

impl Drop for BuddyServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

async fn pending_mcp(Json(request): Json<Value>) -> axum::response::Response {
    if request["method"] == "notifications/initialized" {
        return axum::http::StatusCode::ACCEPTED.into_response();
    }
    if request["method"] == "tools/call" {
        return std::future::pending().await;
    }
    Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":{
        "protocolVersion":"2025-03-26", "capabilities":{"tools":{}},
        "serverInfo":{"name":"pending-test", "version":"1"}
    }}))
    .into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigint_acknowledges_failed_feedback_before_the_cli_exits() {
    let root = tempfile::tempdir().unwrap();
    let endpoint = root.path().join("buddy.sock");
    let buddy = BuddyServer::start(&endpoint);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", post(pending_mcp)))
            .await
            .unwrap();
    });
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_dccmcp"))
            .args([
                "--no-update-maintenance",
                "--no-auto-gateway",
                "--agent-session-id",
                "interrupt-child",
                "mcp",
                "tools",
                "call",
                "--url",
                &format!("http://{address}/mcp"),
                "--name",
                "pending",
            ])
            .env("AGENT_BUDDY_ENDPOINT", &endpoint)
            .env("AGENT_BUDDY_MODE", "force")
            .env_remove("AGENT_BUDDY_DISABLE")
            .env_remove("DCC_BUDDY_DISABLE")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let event = buddy
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("pending feedback");
        if event["type"] == "orav"
            && event["phase"] == "verify"
            && event.get("ok").is_none_or(Value::is_null)
        {
            break;
        }
    }
    // The signal targets only the exact test-owned child process.
    assert_eq!(
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "CLI did not exit after SIGINT");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(5));
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(stderr.contains("CANCELLED"), "{stderr}");
    let events: Vec<_> = buddy.events.try_iter().collect();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "orav" && event["ok"] == false)
    );
    assert!(events.iter().any(|event| event["type"] == "terminal_ack"));
    assert_eq!(
        events
            .iter()
            .rfind(|event| event["type"] == "status")
            .unwrap()["status"],
        "failed"
    );
    assert_eq!(events.last().unwrap()["type"], "session_end");
    server.abort();
}
