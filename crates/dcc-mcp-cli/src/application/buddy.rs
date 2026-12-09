//! Optional zero-overhead buddy producer hooks for `dcc-mcp-cli`.
//!
//! When the companion daemon is absent or suppression is active
//! (`AGENT_BUDDY_DISABLE=1` / legacy `DCC_BUDDY_DISABLE=1`), every hook
//! short-circuits on a relaxed atomic load (`< 2 ns` no-op) without
//! allocating strings or `TargetRef` payloads.

use std::sync::{Once, OnceLock};

use agent_buddy_client::BuddyClient;
use agent_buddy_protocol::{BuddyEvent, BuddyStatus, OravPhase, TargetRef};
use serde_json::Value;

const DEFAULT_CLI_SESSION_ID: &str = "dccmcp-cli";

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
/// `BuddyClient::global()` keeps all upstream behavior (environment overrides,
/// headless suppression, guardian auto-ensure, self-healing reconnect). When it
/// is disconnected and no endpoint was explicitly configured, probe the legacy
/// `dcc-buddy-v1` pipe so a 0.2.x companion keeps receiving CLI events during a
/// staged migration. The wire protocol is unchanged (v2), so a successful
/// legacy attach is fully compatible.
fn connect_global_client() -> BuddyClient {
    let primary = BuddyClient::global().clone();
    let canonical = agent_buddy_protocol::resolve_endpoint();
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

/// Bridge the CLI's normalized suppression decision into the upstream client.
///
/// `agent-buddy-client 0.3.0` hardcodes the `AGENT_BUDDY` prefix and a plain
/// [`sidecarkit::ProcessEnv`] in `BuddyClient::global()` / `try_connect()`.
/// That wrapper cannot see the CLI's legacy `DCC_BUDDY_*` flags: under CI or a
/// test runner the upstream policy reports `allow_connect=false`, so even a
/// normalized `DCC_BUDDY_MODE=force` would reach a no-op client that is cached
/// forever by the process-wide `CONNECT` slot. Project the already-normalized
/// `MODE` as the canonical `AGENT_BUDDY_MODE` into the process environment
/// *before* `connect_global_client()` runs, so the upstream policy observes the
/// same force/disable decision the CLI gate made. No other variable is touched:
/// endpoint, disable, headless, auto-ensure and every passthrough flag stay
/// exactly as the upstream client resolves them.
fn project_mode_to_upstream_env(report: &sidecarkit::SuppressionReport) {
    const UPSTREAM_MODE_KEY: &str = "AGENT_BUDDY_MODE";
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if !matches!(
            report.mode,
            sidecarkit::SidecarMode::Force | sidecarkit::SidecarMode::Off
        ) {
            return;
        }
        // Only an explicit *canonical* value stays authoritative. Check it
        // directly rather than via `config_env`, whose legacy fallback would
        // treat the `DCC_BUDDY_MODE` we are trying to bridge as already present
        // and wrongly skip the projection. The CLI gate has already resolved
        // precedence between the two spellings, so filling the canonical key
        // from a legacy-only value preserves that decision.
        if std::env::var(UPSTREAM_MODE_KEY)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
        {
            return;
        }
        let value = match report.mode {
            sidecarkit::SidecarMode::Force => "force",
            sidecarkit::SidecarMode::Off => "off",
            _ => unreachable!(),
        };
        // SAFETY: `set_var` is unsafe in edition 2024 because concurrent reads
        // of the environment are undefined behavior. This call happens once,
        // from the first `global_client()` caller, before the upstream client
        // is constructed, and writes a single key we just verified is absent.
        // The buddy client is a process-lazy CLI hook: no other task reads this
        // key while it is written, and the value is derived only from the
        // already-normalized suppression decision. No user-specified canonical
        // setting is ever changed.
        unsafe { std::env::set_var(UPSTREAM_MODE_KEY, value) };
    });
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

pub(crate) fn global_client() -> &'static BuddyClient {
    static NOOP: OnceLock<BuddyClient> = OnceLock::new();
    static CONNECT: OnceLock<BuddyClient> = OnceLock::new();
    let report = evaluate_suppression();
    if suppress_buddy(&report) {
        NOOP.get_or_init(BuddyClient::noop)
    } else {
        // Make the normalized suppression decision visible to the upstream
        // client before it resolves its own connect policy (see the doc comment
        // on `project_mode_to_upstream_env`). Without this, a legacy
        // `DCC_BUDDY_MODE=force` under CI/test would be suppressed only on the
        // upstream side, leaving the client disconnected.
        project_mode_to_upstream_env(&report);
        CONNECT.get_or_init(connect_global_client)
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
    fn normalized_mode_is_projected_to_the_upstream_env_key() {
        use sidecarkit::MapEnv;

        // A legacy force/off decision must normalize into a mode the upstream
        // client can consume; the attach path itself is covered by the
        // child-process regression below.
        let report = super::evaluate_suppression_with_env(
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("DCC_BUDDY_MODE", "force"),
        );
        assert!(matches!(report.mode, sidecarkit::SidecarMode::Force));
        assert!(report.allow_ui && report.allow_connect);

        let off = super::evaluate_suppression_with_env(
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("DCC_BUDDY_MODE", "off"),
        );
        assert!(matches!(off.mode, sidecarkit::SidecarMode::Off));
        assert!(!off.allow_ui && !off.allow_connect);

        // The upstream policy must honor the projected canonical MODE even in
        // CI: without the projection this reports allow_connect=false.
        let upstream_ci = MapEnv::default()
            .with_var("CI", "1")
            .with_var("AGENT_BUDDY_MODE", "force");
        let upstream = sidecarkit::evaluate_suppression_with(Some("AGENT_BUDDY"), &upstream_ci);
        assert!(
            upstream.allow_connect,
            "canonical force must override CI suppression upstream"
        );
        let upstream_off = sidecarkit::evaluate_suppression_with(
            Some("AGENT_BUDDY"),
            &MapEnv::default()
                .with_exe("/opt/bin/dccmcp")
                .with_var("AGENT_BUDDY_MODE", "off"),
        );
        assert!(!upstream_off.allow_connect, "canonical off must suppress");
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

    /// Regression for the migration NACK: under CI, a legacy
    /// `DCC_BUDDY_MODE=force` must reach the upstream client and actually attach.
    /// The CLI gate normalizes the flag, but `agent-buddy-client 0.3.0` hardcodes
    /// `AGENT_BUDDY` + `ProcessEnv`, so without projecting the normalized mode
    /// the upstream policy reports `allow_connect=false` and caches a no-op.
    #[test]
    fn legacy_force_attaches_to_upstream_client_under_ci() {
        const CHILD: &str = "DCCMCP_TEST_LEGACY_FORCE_CHILD";
        const NAME: &str =
            "application::buddy::test_support::legacy_force_attaches_to_upstream_client_under_ci";
        const SENTINEL: &str = "LEGACY_FORCE_ATTACHED";

        if std::env::var(CHILD).unwrap_or_default() == "1" {
            let client = super::global_client();
            assert!(
                client.is_connected(),
                "legacy DCC_BUDDY_MODE=force must attach upstream under CI"
            );
            println!("{SENTINEL}");
            return;
        }

        // Unique endpoint so parallel test runs never collide.
        let endpoint = if cfg!(windows) {
            format!(r"\\.\pipe\agent-buddy-legacy-force-{}", std::process::id())
        } else {
            format!(
                "{}/agent-buddy-legacy-force-{}.sock",
                std::env::temp_dir().to_string_lossy().trim_end_matches('/'),
                std::process::id()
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

        let exe = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(&exe)
            .arg("--exact")
            .arg(NAME)
            .arg("--nocapture")
            .env(CHILD, "1")
            .env("CI", "1")
            .env("CARGO_TEST", "1")
            .env("DCC_BUDDY_MODE", "force")
            .env("AGENT_BUDDY_ENDPOINT", &endpoint)
            .env_remove("AGENT_BUDDY_MODE")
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
            .env_remove("SIDECARKIT_ENDPOINT")
            .output()
            .expect("spawn legacy-force child process");

        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = server.join();
        assert!(
            output.status.success() && combined.contains(SENTINEL),
            "legacy force did not attach upstream under CI.\n{combined}"
        );

        #[cfg(not(windows))]
        let _ = std::fs::remove_file(&endpoint);
    }
}
