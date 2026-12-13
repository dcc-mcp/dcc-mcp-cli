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

/// A version high enough to pass the gateway compatibility floor.
const COMPATIBLE_VERSION: &str = "0.99.0";

/// Serve a finite SSE stream with lifecycle events, comments, and a
/// configurable incompatible-mode response. The gateway's reported version
/// defaults to a compatible value so existing stream tests focus on the SSE
/// contract.
fn spawn_sse_fixture(mode: SseMode) -> SseFixture {
    spawn_sse_fixture_with_version(mode, COMPATIBLE_VERSION)
}

fn spawn_sse_fixture_with_version(mode: SseMode, version: &'static str) -> SseFixture {
    let topics_seen = Arc::new(std::sync::Mutex::new(None));
    let seen = Arc::clone(&topics_seen);
    let app = Router::new()
        .route(
            "/v1/openapi.json",
            get(move || {
                let version = version;
                async move { axum::Json(serde_json::json!({"info": {"version": version}})) }
            }),
        )
        .route(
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
                    SseMode::WithLag => {
                        // A stream-interruption notice has no topic in its JSON;
                        // the SSE event name is the only signal. It must still
                        // reach the client even when a topic filter is active.
                        let body = concat!(
                            "data: {\"topic\":\"skill.loaded\",\"data\":{}}\n\n",
                            "event: lag\ndata: {\"note\":\"event stream interrupted\"}\n\n",
                        );
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            body.to_string(),
                        )
                            .into_response()
                    }
                    SseMode::MultiLineJson => {
                        // One SSE frame whose JSON payload is split across
                        // several `data:` lines. SSE joins them with newlines,
                        // so the raw payload spans multiple physical lines.
                        let body = concat!(
                            "event: message\ndata: {\n",
                            "data:   \"topic\": \"skill.loaded\",\n",
                            "data:   \"data\": {\"skill\": \"multi-line\"}\n",
                            "data: }\n\n",
                            "data: {not valid json}\n\n",
                        );
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            body.to_string(),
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
    WithLag,
    MultiLineJson,
    NotSse,
    MissingRoute,
}

fn run_events(fixture: &SseFixture, extra: &[&str]) -> std::process::Output {
    run_events_with_allow_unversioned(fixture, extra, false)
}

fn run_events_with_allow_unversioned(
    fixture: &SseFixture,
    extra: &[&str],
    allow_unversioned: bool,
) -> std::process::Output {
    let mut command = cli_command();
    command
        .args(["--base-url", &fixture.base_url, "events"])
        .args(extra)
        .env("DCC_MCP_CLI_NO_AUTO_GATEWAY", "true");
    // The compatibility floor is bypassed only by an explicit operator opt-in;
    // tests must not inherit it from the parent process or the rejection case
    // silently becomes a false pass.
    command.env_remove("DCC_MCP_ALLOW_UNVERSIONED_EVENTS_GATEWAY");
    if allow_unversioned {
        command.env("DCC_MCP_ALLOW_UNVERSIONED_EVENTS_GATEWAY", "1");
    }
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
fn events_applies_wildcard_filter_client_side() {
    // A wildcard filter is not forwarded: gateways that filter exact names
    // only would drop `skill.*` before we ever see a matching event.
    let fixture = spawn_sse_fixture(SseMode::Events);
    let output = run_events(&fixture, &["--topics", "skill.*,tool.failed"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = fixture.topics_seen.lock().unwrap().clone();
    assert_eq!(
        seen, None,
        "wildcard filter must not be sent to the gateway"
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().filter(|l| !l.trim().is_empty()).count(), 2);
    assert!(text.contains("skill.loaded"));
    assert!(text.contains("tool.failed"));
    assert!(!text.contains("gateway.search.started"));
}

#[test]
fn events_forwards_exact_topic_filter() {
    // All-exact filters are safe to forward as a server-side optimization.
    let fixture = spawn_sse_fixture(SseMode::Events);
    let output = run_events(&fixture, &["--topics", "tool.failed,skill.loaded"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = fixture.topics_seen.lock().unwrap().clone();
    assert_eq!(seen.as_deref(), Some("skill.loaded,tool.failed"));
}

#[test]
fn events_reports_lag_even_with_topic_filter() {
    let fixture = spawn_sse_fixture(SseMode::WithLag);
    let output = run_events(&fixture, &["--topics", "skill.*"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("event stream interrupted"),
        "lag notice was silently dropped under a filter: {text}"
    );
    assert!(
        text.contains("skill.loaded"),
        "matching event missing: {text}"
    );
}

#[test]
fn events_emits_multiline_json_as_one_compact_record() {
    // A single SSE frame may contain several `data:` lines whose joined value
    // is one JSON object. It must be emitted as exactly one NDJSON line;
    // malformed frames must never be written to stdout at all.
    let fixture = spawn_sse_fixture(SseMode::MultiLineJson);
    let output = run_events(&fixture, &[]);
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
    assert_eq!(lines.len(), 1, "expected one compact NDJSON record: {text}");
    let value: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(value["topic"], "skill.loaded");
    assert_eq!(value["data"]["skill"], "multi-line");
    assert!(!text.contains("not valid json"), "malformed frame leaked");
}

#[test]
fn events_rejects_gateway_without_lifecycle_events() {
    // A gateway that serves the SSE route but reports a version predating the
    // lifecycle hook stream must be rejected explicitly, not silently connect.
    let fixture = spawn_sse_fixture_with_version(SseMode::Events, "0.22.5");
    let output = run_events(&fixture, &[]);
    assert!(!output.status.success(), "old gateway must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("0.22.5") && stderr.contains("/v1/events"),
        "stderr: {stderr}"
    );
}

#[test]
fn events_allow_unversioned_override_admits_old_gateway() {
    // The documented opt-in must work: a pre-release gateway with the hook
    // stream but no matching version can still be used deliberately.
    let fixture = spawn_sse_fixture_with_version(SseMode::Events, "0.22.5");
    let output = run_events_with_allow_unversioned(&fixture, &["--limit", "1"], true);
    assert!(
        output.status.success(),
        "override must bypass the version floor; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
