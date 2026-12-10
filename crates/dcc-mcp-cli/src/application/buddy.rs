//! Optional zero-overhead buddy producer hooks for `dcc-mcp-cli`.
//!
//! When the companion daemon is absent or suppression is active
//! (`AGENT_BUDDY_DISABLE=1` / legacy `DCC_BUDDY_DISABLE=1`), every hook
//! short-circuits on a relaxed atomic load (`< 2 ns` no-op) without
//! allocating strings or `TargetRef` payloads.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use agent_buddy_client::BuddyClient;
use agent_buddy_protocol::{BuddyEvent, BuddyStatus, OravPhase, TargetRef};
use serde_json::Value;

const DEFAULT_CLI_SESSION_ID: &str = "dccmcp-cli";
const FEEDBACK_ACK_TIMEOUT: Duration = Duration::from_millis(100);
const TERMINAL_ACK_TIMEOUT: Duration = Duration::from_secs(1);

/// CLI processes can exit immediately after a result or cancellation. Use one
/// ordered channel with acknowledgements so no queued begin can outlive its end.
fn emit(client: &BuddyClient, event: BuddyEvent) {
    // The process can exit as soon as a terminal status is emitted.
    let timeout = match &event {
        BuddyEvent::Status {
            status: BuddyStatus::Done | BuddyStatus::Failed,
            ..
        } => TERMINAL_ACK_TIMEOUT,
        _ => FEEDBACK_ACK_TIMEOUT,
    };
    let _ = client.emit_sync(event, timeout);
}

/// Report pending responses without retrying work or inventing progress.
pub(crate) async fn observe_call<F: Future>(
    client: &BuddyClient,
    meta: Option<&Value>,
    dcc_type: Option<&str>,
    tool_slug: &str,
    future: F,
) -> F::Output {
    observe_call_with_delay(
        client,
        meta,
        dcc_type,
        tool_slug,
        Duration::from_millis(350),
        future,
    )
    .await
}

async fn observe_call_with_delay<F: Future>(
    client: &BuddyClient,
    meta: Option<&Value>,
    dcc_type: Option<&str>,
    tool_slug: &str,
    delay: Duration,
    future: F,
) -> F::Output {
    if !client.is_connected() {
        return future.await;
    }
    let mut guard = PendingCall {
        client,
        meta,
        dcc_type,
        tool_slug,
        finished: false,
    };
    tokio::pin!(future);
    let result = tokio::select! {
        biased;
        value = &mut future => value,
        _ = tokio::time::sleep(delay) => {
            let target = build_target(dcc_type, Some(tool_slug));
            emit(client, BuddyEvent::Status {
                session: resolve_session_id(meta),
                status: BuddyStatus::Busy,
                detail: Some("Waiting for application".to_owned()),
                progress: None,
                target: target.clone(),
            });
            emit(client, BuddyEvent::Orav {
                session: resolve_session_id(meta),
                phase: OravPhase::Verify,
                ok: None,
                detail: Some(tool_slug.to_owned()),
                target,
            });
            future.await
        }
    };
    guard.finished = true;
    result
}

struct PendingCall<'a> {
    client: &'a BuddyClient,
    meta: Option<&'a Value>,
    dcc_type: Option<&'a str>,
    tool_slug: &'a str,
    finished: bool,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        if !self.finished {
            emit_call_end(
                self.client,
                self.meta,
                self.dcc_type,
                self.tool_slug,
                false,
                Some("Call interrupted; result not verified"),
            );
        }
    }
}

/// Pre-migration companion IPC endpoint. The 0.3 protocol renamed the default
/// Windows pipe from `dcc-buddy-v1` to `agent-buddy-v1`; during a staged
/// migration the running companion may still listen on the old name. On Unix
/// both releases use the same socket path, so the alias only exists on Windows.
#[cfg(windows)]
const LEGACY_ENDPOINT: &str = r"\\.\pipe\dcc-buddy-v1";
#[cfg(not(windows))]
const LEGACY_ENDPOINT: &str = "~/.dcc-mcp/buddy.sock";

/// Legacy endpoint to probe when the canonical one is unavailable.
///
/// Returns `None` on platforms where both releases share an IPC path, so the
/// probe is Windows-only in practice.
#[cfg(windows)]
fn legacy_endpoint_if_distinct(canonical: &str) -> Option<&'static str> {
    (canonical != LEGACY_ENDPOINT).then_some(LEGACY_ENDPOINT)
}

#[cfg(not(windows))]
fn legacy_endpoint_if_distinct(_canonical: &str) -> Option<&'static str> {
    None
}

/// Whether the legacy companion endpoint must be tried after the canonical
/// client failed to attach.
///
/// An explicit `AGENT_BUDDY_ENDPOINT` / `DCC_BUDDY_ENDPOINT` is always honored
/// as-is, and an already-connected client never needs a fallback.
fn needs_legacy_fallback(canonical: &str, explicit_endpoint: bool, connected: bool) -> bool {
    !connected && !explicit_endpoint && legacy_endpoint_if_distinct(canonical).is_some()
}

/// Connect the process-wide buddy client, honoring an in-flight companion.
///
/// The `force` flag means the CLI suppression gate resolved an explicit
/// `MODE=force` / `FORCE_SHOW=1` override (canonical or legacy). When the
/// upstream client's own re-check accepts that override, keep using
/// `BuddyClient::global()`: it is the only path that honors an explicit
/// `AGENT_BUDDY_AUTO_ENSURE=1` (guardian auto-ensure) alongside endpoint
/// overrides and self-healing reconnect. Only when the upstream re-check would
/// discard the normalized decision (a legacy flag under CI/test, which
/// `agent-buddy-client 0.3.0` cannot see with its hardcoded `AGENT_BUDDY`
/// prefix) do we attach directly with `try_connect_to()` instead of caching the
/// upstream no-op. That upstream path would not start a guardian anyway under
/// CI/test, so the direct attach preserves the CLI's force decision.
///
/// When the client is disconnected and no endpoint was explicitly configured,
/// probe the legacy `dcc-buddy-v1` pipe so a 0.2.x companion keeps receiving CLI
/// events during a staged migration. The wire protocol is unchanged (v2), so a
/// successful legacy attach is fully compatible.
fn connect_global_client(force: bool) -> BuddyClient {
    let canonical = agent_buddy_protocol::resolve_endpoint();
    let primary = if force && upstream_rejects_force(&sidecarkit::ProcessEnv) {
        BuddyClient::try_connect_to(canonical.clone())
    } else {
        BuddyClient::global().clone()
    };
    let explicit_endpoint =
        agent_buddy_protocol::config_env(agent_buddy_protocol::ENV_ENDPOINT).is_some();
    if !needs_legacy_fallback(&canonical, explicit_endpoint, primary.is_connected()) {
        return primary;
    }
    let legacy = BuddyClient::try_connect_to(LEGACY_ENDPOINT);
    if legacy.is_connected() {
        legacy
    } else {
        primary
    }
}

/// Suppression prefix used by the 0.3 `agent-buddy` toolchain.
const SUPPRESSION_PREFIX: &str = "AGENT_BUDDY";
/// Pre-migration prefix still widely used by 0.2.x companions and users.
const LEGACY_SUPPRESSION_PREFIX: &str = "DCC_BUDDY";
/// Flags `sidecarkit::evaluate_suppression_with` reads under an env prefix.
/// The CLI passes the prefix explicitly, so sidecarkit's own `config_env`
/// fallback (which covers endpoints and similar settings) does not apply here.
const SUPPRESSION_FLAGS: &[&str] = &["MODE", "FORCE_SHOW", "DISABLE", "HEADLESS"];

/// Maps an `AGENT_BUDDY_<FLAG>` lookup to its legacy `DCC_BUDDY_<FLAG>` name.
fn legacy_suppression_key(key: &str) -> Option<String> {
    let flag = key.strip_prefix(SUPPRESSION_PREFIX)?.strip_prefix('_')?;
    SUPPRESSION_FLAGS
        .contains(&flag)
        .then(|| format!("{LEGACY_SUPPRESSION_PREFIX}_{flag}"))
}

/// Env source that keeps legacy `DCC_BUDDY_*` suppression flags working while
/// giving the canonical `AGENT_BUDDY_*` variables priority.
///
/// The 0.3 protocol renamed the prefix, but its config fallback only covers
/// variables resolved inside the protocol crate. Suppression is evaluated by
/// the CLI with an explicit prefix, so without this wrapper a legacy
/// `DCC_BUDDY_MODE=off` / `DCC_BUDDY_DISABLE=1` would silently stop selecting
/// the no-op client and a `DCC_BUDDY_MODE=force` would no longer connect.
struct LegacySuppressionEnv<'a, E: sidecarkit::EnvSource>(&'a E);

impl<E: sidecarkit::EnvSource> sidecarkit::EnvSource for LegacySuppressionEnv<'_, E> {
    fn get(&self, key: &str) -> Option<String> {
        self.0
            .get(key)
            .or_else(|| legacy_suppression_key(key).and_then(|legacy| self.0.get(&legacy)))
    }

    fn current_exe_str(&self) -> Option<String> {
        self.0.current_exe_str()
    }

    fn is_headless_os_session(&self) -> Option<String> {
        self.0.is_headless_os_session()
    }
}

/// Evaluate suppression with both the canonical and legacy env prefixes.
fn evaluate_suppression() -> sidecarkit::SuppressionReport {
    evaluate_suppression_with_env(&sidecarkit::ProcessEnv)
}

/// Evaluate suppression against a custom env source (deterministic in tests).
fn evaluate_suppression_with_env<E: sidecarkit::EnvSource>(
    env: &E,
) -> sidecarkit::SuppressionReport {
    sidecarkit::evaluate_suppression_with(Some(SUPPRESSION_PREFIX), &LegacySuppressionEnv(env))
}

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

/// Whether the normalized report resolved an explicit force override.
///
/// Force means a canonical `AGENT_BUDDY_MODE=force` / `FORCE_SHOW=1` or its
/// legacy spelling was accepted by the CLI gate. Such a decision must bypass
/// the upstream re-check so it is not lost under CI/test; see
/// [`connect_global_client`].
fn force_attach(report: &sidecarkit::SuppressionReport) -> bool {
    matches!(report.mode, sidecarkit::SidecarMode::Force)
}

/// Whether the upstream `agent-buddy-client 0.3.0` policy would reject a force
/// override that the CLI gate already accepted.
///
/// The client re-checks suppression with a hardcoded `AGENT_BUDDY` prefix and a
/// plain [`sidecarkit::ProcessEnv`], so legacy-only overrides (for example
/// `DCC_BUDDY_MODE=force`) are invisible to it and are suppressed under CI/test.
/// `global()` would then cache a no-op forever. In that case only, attach
/// directly via `try_connect_to()` instead. Keep using `global()` whenever the
/// upstream re-check already allows connecting, so guardian auto-ensure and the
/// other upstream policies stay intact.
fn upstream_rejects_force<E: sidecarkit::EnvSource>(env: &E) -> bool {
    // `global()` re-checks with a hardcoded `AGENT_BUDDY` prefix and a plain
    // process env, so evaluate exactly that view. In an explicit force mode
    // sidecarkit decides at the first step (MODE/FORCE_SHOW) and returns early,
    // so a direct `sidecarkit::ProcessEnv` is a faithful prediction of whether
    // the upstream client would connect or cache a no-op.
    let report = sidecarkit::evaluate_suppression_with(Some(SUPPRESSION_PREFIX), env);
    !report.allow_connect
}

pub(crate) fn global_client() -> &'static BuddyClient {
    static NOOP: OnceLock<BuddyClient> = OnceLock::new();
    static CONNECT: OnceLock<BuddyClient> = OnceLock::new();
    let report = evaluate_suppression();
    if suppress_buddy(&report) {
        NOOP.get_or_init(BuddyClient::noop)
    } else {
        // An explicit force override (canonical or legacy) must reach the
        // companion even under CI/test; connect directly instead of going
        // through the upstream policy that would re-suppress it (see the doc
        // comment on `connect_global_client`).
        CONNECT.get_or_init(|| connect_global_client(force_attach(&report)))
    }
}

/// Diagnostic summary of whether buddy presence is active or auto-suppressed
/// (e.g. inside CI, `pytest`, `cargo test`, or `playwright`) via `sidecarkit`.
#[allow(dead_code)]
pub(crate) fn buddy_suppression_summary() -> String {
    evaluate_suppression().summary()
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
    emit(
        client,
        BuddyEvent::Status {
            session: session.clone(),
            status: BuddyStatus::Search,
            detail: detail.clone(),
            progress: None,
            target: target.clone(),
        },
    );
    emit(
        client,
        BuddyEvent::Orav {
            session,
            phase: OravPhase::Observe,
            ok: None,
            detail,
            target,
        },
    );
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
    emit(
        client,
        BuddyEvent::Orav {
            session: session.clone(),
            phase: OravPhase::Observe,
            ok: Some(ok),
            detail: detail.clone(),
            target: target.clone(),
        },
    );
    emit(
        client,
        BuddyEvent::Status {
            session,
            status: if ok {
                BuddyStatus::Done
            } else {
                BuddyStatus::Failed
            },
            detail,
            progress: None,
            target,
        },
    );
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
    emit(
        client,
        BuddyEvent::Status {
            session: session.clone(),
            status: BuddyStatus::Busy,
            detail: detail.clone(),
            progress: None,
            target: target.clone(),
        },
    );
    emit(
        client,
        BuddyEvent::Orav {
            session,
            phase: OravPhase::Act,
            ok: None,
            detail,
            target,
        },
    );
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
    emit(
        client,
        BuddyEvent::Orav {
            session: session.clone(),
            phase: OravPhase::Verify,
            ok: Some(ok),
            detail: detail.clone(),
            target: target.clone(),
        },
    );
    emit(
        client,
        BuddyEvent::Status {
            session,
            status: if ok {
                BuddyStatus::Done
            } else {
                BuddyStatus::Failed
            },
            detail,
            progress: None,
            target,
        },
    );
}

#[cold]
#[inline(never)]
fn emit_gateway_connecting_inner(client: &BuddyClient, host: &str, port: u16) {
    emit(
        client,
        BuddyEvent::Status {
            session: resolve_session_id(None),
            status: BuddyStatus::Connecting,
            detail: Some(format!("{host}:{port}")),
            progress: None,
            target: build_target(Some("gateway"), Some("ensure")),
        },
    );
}

#[cold]
#[inline(never)]
fn emit_gateway_healthy_inner(client: &BuddyClient, host: &str, port: u16, already_running: bool) {
    emit(
        client,
        BuddyEvent::Status {
            session: resolve_session_id(None),
            status: if already_running {
                BuddyStatus::Idle
            } else {
                BuddyStatus::Done
            },
            detail: Some(format!("{host}:{port}")),
            progress: None,
            target: build_target(Some("gateway"), Some("ensure")),
        },
    );
}

#[cold]
#[inline(never)]
fn emit_gateway_failed_inner(client: &BuddyClient, host: &str, port: u16, error: &str) {
    emit(
        client,
        BuddyEvent::Status {
            session: resolve_session_id(None),
            status: BuddyStatus::Failed,
            detail: Some(format!("{host}:{port}: {error}")),
            progress: None,
            target: build_target(Some("gateway"), Some("ensure")),
        },
    );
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

    struct RecordingTransport {
        frames: Arc<Mutex<Vec<String>>>,
        pong: Option<u64>,
        ack_budgets: Arc<Mutex<Vec<Duration>>>,
    }

    impl BuddyTransport for RecordingTransport {
        fn write_frame(&mut self, jsonl: &str) -> std::io::Result<()> {
            if let Ok(BuddyCommand::Ping { token }) = BuddyCommand::from_jsonl(jsonl) {
                self.pong = Some(token);
            }
            self.frames.lock().unwrap().push(jsonl.to_string());
            Ok(())
        }

        fn read_line_timeout(&mut self, timeout: Duration) -> std::io::Result<Option<String>> {
            self.ack_budgets.lock().unwrap().push(timeout);
            Ok(self.pong.take().map(|token| {
                serde_json::json!({
                    "pong": token, "protocol_version": 2, "version": "test", "pid": 1
                })
                .to_string()
            }))
        }
    }

    #[test]
    fn legacy_fallback_is_used_only_for_an_unconnected_default_client() {
        // Disconnected default client on Windows has a distinct legacy pipe.
        #[cfg(windows)]
        assert!(needs_legacy_fallback(
            agent_buddy_protocol::DEFAULT_ENDPOINT,
            false,
            false
        ));
        // An explicit endpoint override must always be honored as-is.
        assert!(!needs_legacy_fallback(LEGACY_ENDPOINT, true, false));
        // A connected client never needs a fallback.
        assert!(!needs_legacy_fallback(LEGACY_ENDPOINT, false, true));
        // When both releases share a path there is nothing to fall back to.
        #[cfg(not(windows))]
        assert!(!needs_legacy_fallback(
            agent_buddy_protocol::DEFAULT_ENDPOINT,
            false,
            false
        ));
    }

    #[tokio::test]
    async fn pending_tool_response_is_reported_without_changing_result() {
        let (client, frames) = recording_client();
        let (release, response) = tokio::sync::oneshot::channel();
        let pending = observe_call_with_delay(
            &client,
            None,
            Some("maya"),
            "publish",
            Duration::from_millis(1),
            async {
                response.await.unwrap();
                42
            },
        );
        let (value, _) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(pending, async {
                while frames.lock().unwrap().len() < 2 {
                    tokio::task::yield_now().await;
                }
                release.send(()).unwrap();
            })
        })
        .await
        .expect("pending feedback must precede the response");
        assert_eq!(value, 42);
        let events = decode_events(&frames, 2);
        assert!(matches!(
            &events[0],
            BuddyEvent::Status {
                status: BuddyStatus::Busy,
                progress: None,
                ..
            }
        ));
        assert!(matches!(
            &events[1],
            BuddyEvent::Orav {
                phase: OravPhase::Verify,
                ok: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn ready_response_does_not_flash_waiting() {
        let (client, frames) = recording_client();
        let result = observe_call(&client, None, None, "publish", std::future::ready(9)).await;
        assert_eq!(result, 9);
        assert!(frames.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn interrupted_response_does_not_leave_companion_busy() {
        let (client, frames) = recording_client();
        let result = tokio::time::timeout(
            Duration::from_millis(15),
            observe_call_with_delay(
                &client,
                None,
                Some("houdini"),
                "publish",
                Duration::from_millis(1),
                std::future::pending::<()>(),
            ),
        )
        .await;
        assert!(result.is_err());
        let events = decode_events(&frames, 4);
        assert!(events.len() >= 2);
        let terminal = &events[events.len() - 2..];
        assert!(matches!(
            &terminal[0],
            BuddyEvent::Orav {
                phase: OravPhase::Verify,
                ok: Some(false),
                ..
            }
        ));
        assert!(matches!(
            &terminal[1],
            BuddyEvent::Status {
                status: BuddyStatus::Failed,
                ..
            }
        ));
    }

    #[test]
    fn legacy_endpoint_differs_from_canonical_only_on_windows() {
        #[cfg(windows)]
        assert_eq!(
            legacy_endpoint_if_distinct(agent_buddy_protocol::DEFAULT_ENDPOINT),
            Some(LEGACY_ENDPOINT)
        );
        #[cfg(not(windows))]
        assert_eq!(
            legacy_endpoint_if_distinct(agent_buddy_protocol::DEFAULT_ENDPOINT),
            None
        );
    }

    pub(crate) fn recording_client() -> (BuddyClient, Arc<Mutex<Vec<String>>>) {
        recording_client_with_budgets(Arc::default())
    }

    fn recording_client_with_budgets(
        ack_budgets: Arc<Mutex<Vec<Duration>>>,
    ) -> (BuddyClient, Arc<Mutex<Vec<String>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let client = BuddyClient::from_transports(
            "mock://cli-test",
            Box::new(RecordingTransport {
                frames: Arc::clone(&frames),
                pong: None,
                ack_budgets: Arc::clone(&ack_budgets),
            }),
            Box::new(RecordingTransport {
                frames: Arc::clone(&frames),
                pong: None,
                ack_budgets,
            }),
        );
        (client, frames)
    }

    #[test]
    fn call_completion_allows_a_delayed_terminal_ack() {
        for ok in [true, false] {
            let budgets = Arc::default();
            let (client, _) = recording_client_with_budgets(Arc::clone(&budgets));
            emit_call_end(&client, None, Some("maya"), "publish", ok, None);
            let observed = budgets.lock().unwrap();
            assert_eq!(observed.len(), 2);
            assert!(observed[0] <= FEEDBACK_ACK_TIMEOUT);
            assert!(observed[1] >= Duration::from_millis(200));
            assert!(observed[1] <= TERMINAL_ACK_TIMEOUT);
        }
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
            .filter_map(
                |line| match BuddyCommand::from_jsonl(line).expect("valid buddy jsonl") {
                    BuddyCommand::Emit { event, .. } => Some(event),
                    BuddyCommand::Ping { .. } => None,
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
    fn legacy_suppression_flags_are_normalized_to_agent_buddy() {
        use sidecarkit::MapEnv;

        // A legacy DCC_BUDDY_MODE=off on an interactive desktop must still
        // select the no-op client after the 0.3 prefix rename.
        let off = evaluate_suppression_with_env(
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("DCC_BUDDY_MODE", "off"),
        );
        assert!(super::suppress_buddy(&off), "legacy MODE=off must no-op");
        assert!(off.summary().contains("ExplicitDisable"));

        // The canonical AGENT_BUDDY_* variable takes precedence over the legacy
        // one: a force override re-enables the client even if DCC_BUDDY says off.
        let forced = evaluate_suppression_with_env(
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("DCC_BUDDY_MODE", "off")
                .with_var("AGENT_BUDDY_MODE", "force"),
        );
        assert!(
            !super::suppress_buddy(&forced),
            "AGENT_BUDDY_MODE=force must win over legacy DCC_BUDDY_MODE=off"
        );
        assert!(forced.summary().contains("AGENT_BUDDY_MODE=force"));
    }

    #[test]
    fn legacy_suppression_disable_headless_and_force_show_are_honored() {
        use sidecarkit::MapEnv;

        // Legacy DISABLE=1 must suppress UI even in an interactive session.
        let disabled = evaluate_suppression_with_env(
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("DCC_BUDDY_DISABLE", "1"),
        );
        assert!(
            super::suppress_buddy(&disabled),
            "legacy DISABLE=1 must no-op"
        );

        // Legacy HEADLESS=1 suppresses UI but allows connecting to a daemon.
        let headless = evaluate_suppression_with_env(
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("DCC_BUDDY_HEADLESS", "1"),
        );
        assert!(
            super::suppress_buddy(&headless),
            "legacy HEADLESS=1 must suppress the UI"
        );
        assert!(
            headless.allow_connect,
            "headless must still allow IPC connect"
        );

        // Legacy FORCE_SHOW=1 must re-enable the client in a CI-like context.
        let forced = evaluate_suppression_with_env(
            &MapEnv::default()
                .with_var("DCC_BUDDY_FORCE_SHOW", "1")
                .with_var("CI", "1"),
        );
        assert!(
            !super::suppress_buddy(&forced),
            "legacy FORCE_SHOW=1 must be honored"
        );
    }

    #[test]
    fn legacy_suppression_key_maps_only_known_flags() {
        assert_eq!(
            super::legacy_suppression_key("AGENT_BUDDY_MODE"),
            Some("DCC_BUDDY_MODE".to_owned())
        );
        assert_eq!(
            super::legacy_suppression_key("AGENT_BUDDY_FORCE_SHOW"),
            Some("DCC_BUDDY_FORCE_SHOW".to_owned())
        );
        assert_eq!(
            super::legacy_suppression_key("AGENT_BUDDY_DISABLE"),
            Some("DCC_BUDDY_DISABLE".to_owned())
        );
        assert_eq!(
            super::legacy_suppression_key("AGENT_BUDDY_HEADLESS"),
            Some("DCC_BUDDY_HEADLESS".to_owned())
        );
        // Unknown prefixes and non-suppression flags must not be remapped.
        assert_eq!(super::legacy_suppression_key("OTHER_MODE"), None);
        assert_eq!(super::legacy_suppression_key("AGENT_BUDDY_ENDPOINT"), None);
    }

    #[test]
    fn normalized_force_decision_drives_direct_attach() {
        use sidecarkit::MapEnv;

        // Canonical `MODE=force` under CI resolves to a force decision and must
        // take the direct-attach path (the upstream re-check would re-suppress).
        let forced = super::evaluate_suppression_with_env(
            &MapEnv::default()
                .with_var("CI", "1")
                .with_var("AGENT_BUDDY_MODE", "force"),
        );
        assert!(super::force_attach(&forced), "canonical force must attach");

        // Regression: a legacy FORCE_SHOW=1 stays effective even when a
        // canonical MODE=auto is present, because sidecarkit treats `auto` as
        // "no explicit mode" and falls through to FORCE_SHOW.
        let forced_show = super::evaluate_suppression_with_env(
            &MapEnv::default()
                .with_var("CI", "1")
                .with_var("AGENT_BUDDY_MODE", "auto")
                .with_var("DCC_BUDDY_FORCE_SHOW", "1"),
        );
        assert!(
            super::force_attach(&forced_show),
            "legacy FORCE_SHOW=1 must survive a canonical MODE=auto"
        );
        assert!(
            forced_show.allow_ui && forced_show.allow_connect,
            "force-show must be a visual + connect override"
        );

        // Auto/off/headless must not take the direct-attach path.
        let auto = super::evaluate_suppression_with_env(
            &MapEnv::default()
                .with_var("CI", "1")
                .with_var("AGENT_BUDDY_MODE", "auto"),
        );
        assert!(!super::force_attach(&auto), "auto must keep upstream path");
        let off = super::evaluate_suppression_with_env(
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("DCC_BUDDY_MODE", "off"),
        );
        assert!(matches!(off.mode, sidecarkit::SidecarMode::Off));
        assert!(!super::force_attach(&off), "off must select noop client");
    }

    #[test]
    fn upstream_accepts_canonical_force_to_preserve_auto_ensure() {
        use sidecarkit::MapEnv;

        // A canonical AGENT_BUDDY_MODE=force is visible to the upstream client's
        // hardcoded AGENT_BUDDY re-check even under CI. The CLI must keep the
        // global() path so an explicit AGENT_BUDDY_AUTO_ENSURE=1 still selects
        // EnsureGuardian when no companion is running.
        let env = MapEnv::default()
            .with_var("CI", "1")
            .with_var("AGENT_BUDDY_MODE", "force");
        assert!(
            !super::upstream_rejects_force(&env),
            "canonical force must stay on the upstream path so auto-ensure works"
        );

        // The same force decision on an interactive desktop is also accepted.
        let desktop = MapEnv::default().with_var("AGENT_BUDDY_MODE", "force");
        assert!(!super::upstream_rejects_force(&desktop));
    }

    #[test]
    fn upstream_rejects_legacy_force_under_ci() {
        use sidecarkit::MapEnv;

        // A legacy DCC_BUDDY_MODE=force is normalized by the CLI gate but is
        // invisible to the upstream AGENT_BUDDY re-check under CI; global()
        // would cache a no-op, so the direct-attach path must be used.
        let legacy = MapEnv::default()
            .with_var("CI", "1")
            .with_var("DCC_BUDDY_MODE", "force");
        assert!(
            super::upstream_rejects_force(&legacy),
            "legacy force under CI must bypass the upstream no-op"
        );

        // A legacy FORCE_SHOW=1 is invisible upstream for the same reason.
        let force_show = MapEnv::default()
            .with_var("CI", "1")
            .with_var("DCC_BUDDY_FORCE_SHOW", "1");
        assert!(super::upstream_rejects_force(&force_show));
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

    /// Regression for the migration NACK: under CI, an explicit force override
    /// must reach the companion and actually attach. Canonical force stays on
    /// the upstream `global()` path (preserving guardian auto-ensure); legacy
    /// flags take a direct attach because `agent-buddy-client 0.3.0` hardcodes
    /// `AGENT_BUDDY` + `ProcessEnv` and would otherwise cache a no-op.
    #[test]
    fn force_overrides_attach_to_upstream_client_under_ci() {
        const CHILD: &str = "DCCMCP_TEST_FORCE_OVERRIDE_CHILD";
        const NAME: &str =
            "application::buddy::test_support::force_overrides_attach_to_upstream_client_under_ci";
        const SENTINEL: &str = "FORCE_OVERRIDE_ATTACHED";

        if let Some(scenario) = std::env::var(CHILD).ok().filter(|v| !v.is_empty()) {
            let client = super::global_client();
            assert!(
                client.is_connected(),
                "{scenario} must attach the upstream client under CI"
            );
            println!("{SENTINEL}");
            return;
        }

        // Each scenario gets a unique endpoint so parallel runs never collide.
        for (index, scenario) in [
            "legacy_mode_force",
            "legacy_force_show_with_auto_mode",
            "canonical_mode_force",
        ]
        .into_iter()
        .enumerate()
        {
            let endpoint = if cfg!(windows) {
                format!(
                    r"\\.\pipe\agent-buddy-force-{}-{}",
                    std::process::id(),
                    index
                )
            } else {
                format!(
                    "{}/agent-buddy-force-{}-{}.sock",
                    std::env::temp_dir().to_string_lossy().trim_end_matches('/'),
                    std::process::id(),
                    index
                )
            };

            // Fake companion: two accepts (emit + sync), held open for the child.
            let listener =
                ipckit::LocalFrameListener::bind(&endpoint).expect("bind fake companion endpoint");
            let server = std::thread::spawn(move || {
                let first = listener.accept_timeout(Duration::from_secs(5));
                let second = listener.accept_timeout(Duration::from_secs(5));
                let _held = (first, second);
                std::thread::sleep(Duration::from_millis(500));
            });

            let mut cmd = std::process::Command::new(
                std::env::current_exe().expect("current test executable"),
            );
            cmd.arg("--exact")
                .arg(NAME)
                .arg("--nocapture")
                .env(CHILD, scenario)
                .env("CI", "1")
                .env("CARGO_TEST", "1")
                .env("AGENT_BUDDY_ENDPOINT", &endpoint)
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
                .env_remove("DCC_BUDDY_ENDPOINT")
                .env_remove("SIDECARKIT_ENDPOINT");
            // Keep the explicit AGENT_BUDDY_ENDPOINT set above: removing it here
            // would make the child fall back to the default endpoint and never
            // reach this test's fake companion.
            match scenario {
                "legacy_mode_force" => {
                    cmd.env("DCC_BUDDY_MODE", "force");
                }
                "legacy_force_show_with_auto_mode" => {
                    // A canonical `MODE=auto` is not an explicit override; the
                    // legacy FORCE_SHOW=1 must still win the gate and attach.
                    cmd.env("AGENT_BUDDY_MODE", "auto")
                        .env("DCC_BUDDY_FORCE_SHOW", "1");
                }
                "canonical_mode_force" => {
                    // A canonical force is visible to the upstream re-check,
                    // so it stays on the global() path and must still attach.
                    cmd.env("AGENT_BUDDY_MODE", "force");
                }
                other => panic!("unexpected scenario: {other}"),
            }
            let output = cmd.output().expect("spawn force-override child process");

            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let _ = server.join();
            assert!(
                output.status.success() && combined.contains(SENTINEL),
                "{scenario} did not attach upstream under CI.\n{combined}"
            );

            #[cfg(not(windows))]
            let _ = std::fs::remove_file(&endpoint);
        }
    }
}
