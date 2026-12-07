//! End-to-end coverage for `dccmcp events`: pure NDJSON on stdout, correct
//! UTF-8 across network chunk boundaries, topic filtering, `--limit`, and a
//! hard failure when the endpoint is not a lifecycle event stream.

mod support;

use std::net::TcpListener;
use std::sync::Arc;

use axum::Router;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::Value;
use tokio::sync::oneshot;

use support::cli_command;

struct SseFixture {
    base_url: String,
    topics_seen: Arc<std::sync::Mutex<Option<String>>>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SseFixture {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Serve a finite SSE stream with lifecycle events, comments, and a
/// configurable incompatible-mode response.
fn spawn_sse_fixture(mode: SseMode) -> SseFixture {
    let topics_seen = Arc::new(std::sync::Mutex::new(None));
    let seen = Arc::clone(&topics_seen);
    let app = Router::new().route(
        "/v1/events",
        get(move |headers: HeaderMap, query: Query<std::collections::HashMap<String, String>>| {
            let seen = Arc::clone(&seen);
            let mode = mode.clone();
            async move {
                *seen.lock().unwrap() = query.get("topics").cloned();
                match mode {
                    SseMode::Events => {
                        let accept = headers
                            .get(header::ACCEPT)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        if !accept.contains("text/event-stream") {
                            return StatusCode::NOT_ACCEPTABLE.into_response();
                        }
                        let lines = [
                            r#"{"schema":1,"topic":"skill.loaded","data":{"skill":"maya-绑定"}}"#,
                            r#"{"schema":1,"topic":"tool.failed","data":{"tool":"échec"}}"#,
                            r#"{"schema":1,"topic":"gateway.search.started","data":{}}"#,
                        ];
                        let mut body = String::new();
                        for line in lines {
                            body.push_str("event: message\ndata: ");
                            body.push_str(line);
                            body.push_str("\n\n");
                        }
                        // Keep-alive/comment lines must not surface as events.
                        body.push_str(": keep-alive\n\n");
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            body,
                        )
                            .into_response()
                    }
                    SseMode::NotSse => (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], "{}")
                        .into_response(),
                    SseMode::MissingRoute => (StatusCode::NOT_FOUND, "not found").into_response(),
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
    });

    SseFixture {
        base_url: format!("http://127.0.0.1:{port}"),
        topics_seen,
        shutdown: Some(shutdown_tx),
        thread: Some(thread),
    }
}

#[derive(Clone)]
enum SseMode {
    Events,
    NotSse,
    MissingRoute,
}

fn run_events(fixture: &SseFixture, extra: &[&str]) -> std::process::Output {
    let mut command = cli_command();
    command
        .args(["--base-url", &fixture.base_url, "events"])
        .args(extra)
        .env("DCC_MCP_CLI_NO_AUTO_GATEWAY", "true");
    command.output().unwrap()
}

#[test]
fn events_stream_is_pure_ndjson_with_chunked_utf8() {
    let fixture = spawn_sse_fixture(SseMode::Events);
    let output = run_events(&fixture, &[]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("stdout must be valid UTF-8");
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 3, "unexpected stream lines: {text}");
    for line in &lines {
        let value: Value = serde_json::from_str(line).expect("every stdout line must be an event");
        assert!(value.get("topic").is_some(), "event missing topic: {line}");
    }
    assert!(!text.contains('\u{fffd}'), "UTF-8 was corrupted: {text}");
    assert!(
        text.contains("maya-绑定"),
        "non-ASCII skill name was lost: {text}"
    );
    assert!(
        text.contains("échec"),
        "non-ASCII tool name was lost: {text}"
    );
    assert!(
        !text.contains("keep-alive"),
        "comments leaked into stdout: {text}"
    );
    assert!(
        !text.contains("\"events\""),
        "summary object leaked into stdout: {text}"
    );
    assert!(
        !text.contains("\"closed\""),
        "summary object leaked into stdout: {text}"
    );
}

#[test]
fn events_limit_stops_after_requested_events() {
    let fixture = spawn_sse_fixture(SseMode::Events);
    let output = run_events(&fixture, &["--limit", "1"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 1, "limit not honoured: {text}");
    let value: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(value["topic"], "skill.loaded");
    assert!(
        !text.contains("\"events\""),
        "summary object leaked into stdout: {text}"
    );
}

#[test]
fn events_forwards_topic_filter() {
    let fixture = spawn_sse_fixture(SseMode::Events);
    let output = run_events(&fixture, &["--topics", "skill.*,tool.failed"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = fixture.topics_seen.lock().unwrap().clone();
    assert_eq!(seen.as_deref(), Some("skill.*,tool.failed"));
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().filter(|l| !l.trim().is_empty()).count(), 2);
}

#[test]
fn events_fails_on_incompatible_endpoint() {
    let missing = spawn_sse_fixture(SseMode::MissingRoute);
    let output = run_events(&missing, &[]);
    assert!(!output.status.success(), "404 must fail");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("/v1/events"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let not_sse = spawn_sse_fixture(SseMode::NotSse);
    let output = run_events(&not_sse, &[]);
    assert!(!output.status.success(), "non-SSE endpoint must fail");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("text/event-stream"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
