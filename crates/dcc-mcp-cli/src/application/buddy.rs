//! Optional zero-overhead `dcc-buddy` producer hooks for `dcc-mcp-cli`.
//!
//! When `dcc-buddy-daemon` is absent or `DCC_BUDDY_DISABLE=1` is active,
//! every hook short-circuits on a relaxed atomic load (`< 2 ns` no-op)
//! without allocating strings or `TargetRef` payloads.

use std::sync::OnceLock;

use agent_buddy_client::BuddyClient;
use agent_buddy_protocol::{BuddyEvent, BuddyStatus, OravPhase, TargetRef};
use serde_json::Value;

const DEFAULT_CLI_SESSION_ID: &str = "dccmcp-cli";

/// Whether `global_client()` must select the no-op client for this report.
///
/// A headless session reports `allow_ui=false` but `allow_connect=true`, so
/// `SuppressionReport::is_suppressed()` alone would still connect to an
/// existing daemon and emit normal buddy events. `allow_ui` is false for
/// headless, CI, test and disabled modes, and true only for an interactive
/// desktop or an explicit force override — which is exactly the visual
/// permission we need before connecting.
fn suppress_buddy(report: &sidecarkit::SuppressionReport) -> bool {
    !report.allow_ui
}

pub(crate) fn global_client() -> &'static BuddyClient {
    static NOOP: OnceLock<BuddyClient> = OnceLock::new();
    if suppress_buddy(&sidecarkit::suppression_report("AGENT_BUDDY")) {
        NOOP.get_or_init(BuddyClient::noop)
    } else {
        BuddyClient::global()
    }
}

/// Diagnostic summary of whether `dcc-buddy` presence is active or auto-suppressed
/// (e.g. inside CI, `pytest`, `cargo test`, or `playwright`) via `sidecarkit`.
#[allow(dead_code)]
pub(crate) fn buddy_suppression_summary() -> String {
    sidecarkit::suppression_report("AGENT_BUDDY").summary()
}

#[inline(always)]
pub(crate) fn emit_search_begin(client: &BuddyClient, dcc_type: Option<&str>, query: Option<&str>) {
    if !client.is_connected() {
        return;
    }
    emit_search_begin_inner(client, dcc_type, query);
}

#[inline(always)]
pub(crate) fn emit_search_end(
    client: &BuddyClient,
    dcc_type: Option<&str>,
    ok: bool,
    detail: Option<&str>,
) {
    if !client.is_connected() {
        return;
    }
    emit_search_end_inner(client, dcc_type, ok, detail);
}

#[inline(always)]
pub(crate) fn emit_call_begin(
    client: &BuddyClient,
    meta: Option<&Value>,
    dcc_type: Option<&str>,
    tool_slug: &str,
) {
    if !client.is_connected() {
        return;
    }
    emit_call_begin_inner(client, meta, dcc_type, tool_slug);
}

#[inline(always)]
pub(crate) fn emit_call_end(
    client: &BuddyClient,
    meta: Option<&Value>,
    dcc_type: Option<&str>,
    tool_slug: &str,
    ok: bool,
    detail: Option<&str>,
) {
    if !client.is_connected() {
        return;
    }
    emit_call_end_inner(client, meta, dcc_type, tool_slug, ok, detail);
}

#[inline(always)]
pub(crate) fn emit_gateway_connecting(client: &BuddyClient, host: &str, port: u16) {
    if !client.is_connected() {
        return;
    }
    emit_gateway_connecting_inner(client, host, port);
}

#[inline(always)]
pub(crate) fn emit_gateway_healthy(
    client: &BuddyClient,
    host: &str,
    port: u16,
    already_running: bool,
) {
    if !client.is_connected() {
        return;
    }
    emit_gateway_healthy_inner(client, host, port, already_running);
}

#[inline(always)]
pub(crate) fn emit_gateway_failed(client: &BuddyClient, host: &str, port: u16, error: &str) {
    if !client.is_connected() {
        return;
    }
    emit_gateway_failed_inner(client, host, port, error);
}

#[cold]
#[inline(never)]
fn emit_search_begin_inner(client: &BuddyClient, dcc_type: Option<&str>, query: Option<&str>) {
    let session = resolve_session_id(None);
    let detail = query
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let target = build_target(dcc_type, Some("search"));
    client.emit(BuddyEvent::Status {
        session: session.clone(),
        status: BuddyStatus::Search,
        detail: detail.clone(),
        progress: None,
        target: target.clone(),
    });
    client.emit(BuddyEvent::Orav {
        session,
        phase: OravPhase::Observe,
        ok: None,
        detail,
        target,
    });
}

#[cold]
#[inline(never)]
fn emit_search_end_inner(
    client: &BuddyClient,
    dcc_type: Option<&str>,
    ok: bool,
    detail: Option<&str>,
) {
    let session = resolve_session_id(None);
    let detail = detail
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let target = build_target(dcc_type, Some("search"));
    client.emit(BuddyEvent::Orav {
        session: session.clone(),
        phase: OravPhase::Observe,
        ok: Some(ok),
        detail: detail.clone(),
        target: target.clone(),
    });
    client.emit(BuddyEvent::Status {
        session,
        status: if ok {
            BuddyStatus::Done
        } else {
            BuddyStatus::Failed
        },
        detail,
        progress: None,
        target,
    });
}

#[cold]
#[inline(never)]
fn emit_call_begin_inner(
    client: &BuddyClient,
    meta: Option<&Value>,
    dcc_type: Option<&str>,
    tool_slug: &str,
) {
    let session = resolve_session_id(meta);
    let detail = Some(tool_slug.to_string());
    let target = build_target(dcc_type, Some(tool_slug));
    client.emit(BuddyEvent::Status {
        session: session.clone(),
        status: BuddyStatus::Busy,
        detail: detail.clone(),
        progress: None,
        target: target.clone(),
    });
    client.emit(BuddyEvent::Orav {
        session,
        phase: OravPhase::Act,
        ok: None,
        detail,
        target,
    });
}

#[cold]
#[inline(never)]
fn emit_call_end_inner(
    client: &BuddyClient,
    meta: Option<&Value>,
    dcc_type: Option<&str>,
    tool_slug: &str,
    ok: bool,
    detail: Option<&str>,
) {
    let session = resolve_session_id(meta);
    let detail = detail
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| Some(tool_slug.to_string()));
    let target = build_target(dcc_type, Some(tool_slug));
    client.emit(BuddyEvent::Orav {
        session: session.clone(),
        phase: OravPhase::Verify,
        ok: Some(ok),
        detail: detail.clone(),
        target: target.clone(),
    });
    client.emit(BuddyEvent::Status {
        session,
        status: if ok {
            BuddyStatus::Done
        } else {
            BuddyStatus::Failed
        },
        detail,
        progress: None,
        target,
    });
}

#[cold]
#[inline(never)]
fn emit_gateway_connecting_inner(client: &BuddyClient, host: &str, port: u16) {
    client.emit(BuddyEvent::Status {
        session: resolve_session_id(None),
        status: BuddyStatus::Connecting,
        detail: Some(format!("{host}:{port}")),
        progress: None,
        target: build_target(Some("gateway"), Some("ensure")),
    });
}

#[cold]
#[inline(never)]
fn emit_gateway_healthy_inner(client: &BuddyClient, host: &str, port: u16, already_running: bool) {
    client.emit(BuddyEvent::Status {
        session: resolve_session_id(None),
        status: if already_running {
            BuddyStatus::Idle
        } else {
            BuddyStatus::Done
        },
        detail: Some(format!("{host}:{port}")),
        progress: None,
        target: build_target(Some("gateway"), Some("ensure")),
    });
}

#[cold]
#[inline(never)]
fn emit_gateway_failed_inner(client: &BuddyClient, host: &str, port: u16, error: &str) {
    client.emit(BuddyEvent::Status {
        session: resolve_session_id(None),
        status: BuddyStatus::Failed,
        detail: Some(format!("{host}:{port}: {error}")),
        progress: None,
        target: build_target(Some("gateway"), Some("ensure")),
    });
}

fn resolve_session_id(meta: Option<&Value>) -> String {
    if let Some(meta) = meta {
        for pointer in [
            "/agent_context/session_id",
            "/_meta/agent_context/session_id",
            "/calls/0/meta/agent_context/session_id",
        ] {
            if let Some(session_id) = meta
                .pointer(pointer)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return session_id.to_string();
            }
        }
    }
    if let Ok(session_id) = std::env::var("DCC_MCP_AGENT_SESSION_ID") {
        let trimmed = session_id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_CLI_SESSION_ID.to_string()
}

fn build_target(app: Option<&str>, label: Option<&str>) -> Option<TargetRef> {
    let app = app
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let label = label
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if app.is_none() && label.is_none() {
        return None;
    }
    Some(TargetRef {
        app,
        label,
        ..TargetRef::default()
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use agent_buddy_client::BuddyTransport;
    use agent_buddy_protocol::BuddyCommand;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct RecordingTransport(Arc<Mutex<Vec<String>>>);

    impl BuddyTransport for RecordingTransport {
        fn write_frame(&mut self, jsonl: &str) -> std::io::Result<()> {
            self.0.lock().unwrap().push(jsonl.to_string());
            Ok(())
        }

        fn read_line_timeout(&mut self, _timeout: Duration) -> std::io::Result<Option<String>> {
            Ok(None)
        }
    }

    pub(crate) fn recording_client() -> (BuddyClient, Arc<Mutex<Vec<String>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let client = BuddyClient::from_transports(
            "mock://cli-test",
            Box::new(RecordingTransport(Arc::clone(&frames))),
            Box::new(RecordingTransport(Arc::clone(&frames))),
        );
        (client, frames)
    }

    pub(crate) fn decode_events(
        frames: &Arc<Mutex<Vec<String>>>,
        expected_count: usize,
    ) -> Vec<BuddyEvent> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let count = frames.lock().unwrap().len();
            if count >= expected_count || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        frames
            .lock()
            .unwrap()
            .iter()
            .map(
                |line| match BuddyCommand::from_jsonl(line).expect("valid buddy jsonl") {
                    BuddyCommand::Emit { event, .. } => event,
                    other => panic!("unexpected buddy command: {other:?}"),
                },
            )
            .collect()
    }

    #[test]
    fn suppress_buddy_uses_visual_permission_and_preserves_force() {
        use sidecarkit::MapEnv;

        // Headless OS session: allow_connect=true but allow_ui=false must suppress.
        let headless = MapEnv::default().with_headless_session("missing DISPLAY");
        let report = sidecarkit::evaluate_suppression_with(Some("DCC_BUDDY"), &headless);
        assert!(!report.is_suppressed(), "headless is not fully suppressed");
        assert!(
            super::suppress_buddy(&report),
            "headless must select noop client"
        );

        // Explicit force override must still connect.
        let forced = MapEnv::default().with_var("DCC_BUDDY_MODE", "force");
        let report = sidecarkit::evaluate_suppression_with(Some("DCC_BUDDY"), &forced);
        assert!(
            !super::suppress_buddy(&report),
            "force override must be honored"
        );

        // Interactive desktop with no overrides must connect.
        let interactive = MapEnv::default().with_exe("/opt/bin/dccmcp");
        let report = sidecarkit::evaluate_suppression_with(Some("DCC_BUDDY"), &interactive);
        assert!(
            !super::suppress_buddy(&report),
            "interactive desktop must allow the buddy client"
        );
    }

    #[test]
    fn global_client_auto_suppresses_inside_cargo_test() {
        const CHILD: &str = "DCCMCP_TEST_BUDDY_SUPPRESSION_CHILD";
        const NAME: &str =
            "application::buddy::test_support::global_client_auto_suppresses_inside_cargo_test";

        match std::env::var(CHILD).unwrap_or_default().as_str() {
            "default" => {
                let client = super::global_client();
                assert!(
                    !client.is_connected(),
                    "sidecarkit test_guard must suppress global_client inside cargo test"
                );
                assert!(super::buddy_suppression_summary().contains("allow_ui=false"));
                return;
            }
            "force" => {
                let summary = super::buddy_suppression_summary();
                assert!(
                    summary.contains("allow_ui=true"),
                    "force override must be honored: {summary}"
                );
                return;
            }
            _ => {}
        }

        // Run both scenarios in fresh child processes with a clean override
        // environment. Mutating process-global variables here would race with
        // the parallel test suite, and an inherited `DCC_BUDDY_MODE=force` /
        // `SIDECARKIT_MODE=force` would either fail the default assertions or
        // connect the client to a real daemon.
        //
        // `CARGO_TEST=1` is a documented sidecarkit test-runner signal. Relying
        // only on the `/deps/<hash>` binary-path heuristic is fragile: a harness
        // may copy the test executable elsewhere, and with a live buddy daemon
        // the default child would then see an interactive desktop and connect.
        // Setting the explicit signal keeps the child hermetic while still
        // exercising the real `global_client()` suppression path.
        let exe = std::env::current_exe().expect("current test executable");
        for (scenario, forced) in [("default", false), ("force", true)] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg("--exact")
                .arg(NAME)
                .arg("--nocapture")
                .env(CHILD, scenario)
                .env("CARGO_TEST", "1")
                .env_remove("AGENT_BUDDY_MODE")
                .env_remove("DCC_BUDDY_MODE")
                .env_remove("SIDECARKIT_MODE")
                .env_remove("AGENT_BUDDY_FORCE_SHOW")
                .env_remove("DCC_BUDDY_FORCE_SHOW")
                .env_remove("SIDECARKIT_FORCE_SHOW")
                .env_remove("AGENT_BUDDY_DISABLE")
                .env_remove("DCC_BUDDY_DISABLE")
                .env_remove("SIDECARKIT_DISABLE")
                .env_remove("AGENT_BUDDY_HEADLESS")
                .env_remove("DCC_BUDDY_HEADLESS")
                .env_remove("SIDECARKIT_HEADLESS")
                .env_remove("AGENT_BUDDY_ENDPOINT")
                .env_remove("DCC_BUDDY_ENDPOINT")
                .env_remove("SIDECARKIT_ENDPOINT");
            if forced {
                cmd.env("AGENT_BUDDY_MODE", "force");
            }
            let output = cmd.output().expect("spawn suppression child process");
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success() && combined.contains(NAME),
                "{scenario} scenario did not pass.\n{combined}"
            );
        }
    }
}
