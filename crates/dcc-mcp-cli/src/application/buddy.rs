//! Optional zero-overhead buddy producer hooks for `dcc-mcp-cli`.
//!
//! When the companion daemon is absent or suppression is active
//! (`AGENT_BUDDY_DISABLE=1` / legacy `DCC_BUDDY_DISABLE=1`), every hook
//! short-circuits on a relaxed atomic load (`< 2 ns` no-op) without
//! allocating strings or `TargetRef` payloads.

mod dispatch;
#[cfg(any(windows, test))]
mod window;
pub(crate) use dispatch::{CallProducer, DispatchTarget};
use std::sync::OnceLock;
use std::time::Duration;

use agent_buddy_client::BuddyClient;
use agent_buddy_protocol::{BuddyEvent, BuddyStatus, OravPhase, TargetRef};

const DEFAULT_CLI_SESSION_ID: &str = "dccmcp-cli";
const FEEDBACK_ACK_TIMEOUT: Duration = Duration::from_millis(100);
const TERMINAL_ACK_TIMEOUT: Duration = Duration::from_secs(1);

/// CLI processes can exit immediately after a result or cancellation. Use one
/// ordered channel with acknowledgements so no queued begin can outlive its end.
fn ack_timeout(event: &BuddyEvent) -> Duration {
    match event {
        BuddyEvent::Status {
            status: BuddyStatus::Done | BuddyStatus::Failed,
            ..
        } => TERMINAL_ACK_TIMEOUT,
        BuddyEvent::SessionStart { .. } | BuddyEvent::SessionEnd { .. } => TERMINAL_ACK_TIMEOUT,
        _ => FEEDBACK_ACK_TIMEOUT,
    }
}

fn emit(client: &BuddyClient, event: BuddyEvent) {
    let timeout = ack_timeout(&event);
    let _ = client.emit_sync(event, timeout);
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

fn parse_cli_version(text: &str) -> Option<semver::Version> {
    let token = text.split_whitespace().last()?;
    semver::Version::parse(token).ok()
}

fn should_upgrade_running_daemon(
    installed: Option<&str>,
    running: &str,
    force_takeover: bool,
) -> bool {
    if force_takeover {
        return true;
    }
    let Some(installed) = installed else {
        return false;
    };
    match (
        semver::Version::parse(installed.trim()),
        semver::Version::parse(running.trim()),
    ) {
        (Ok(cand), Ok(live)) => cand > live,
        _ => false,
    }
}

fn installed_companion_cli() -> Option<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.to_path_buf());
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(std::path::PathBuf::from(local).join("dcc-mcp/bin"));
    }
    dirs.push(agent_buddy_protocol::resolve_runtime_dir().join("bin"));
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path).filter(|p| p.is_absolute()));
    }
    ["agent-buddy", "dcc-buddy"].into_iter().find_map(|stem| {
        let name = format!("{stem}{}", std::env::consts::EXE_SUFFIX);
        dirs.iter()
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(&name))
            .find(|path| path.is_file())
    })
}

fn query_cli_version(binary: &std::path::Path) -> Option<String> {
    let mut cmd = std::process::Command::new(binary);
    cmd.arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_cli_version(&String::from_utf8_lossy(&out.stdout)).map(|v| v.to_string())
}

fn takeover_requested() -> bool {
    agent_buddy_protocol::config_flag("AGENT_BUDDY_TAKEOVER")
        || agent_buddy_protocol::config_flag("AGENT_BUDDY_DEV_TAKEOVER")
}

fn auto_ensure_requested() -> bool {
    agent_buddy_protocol::config_flag("AGENT_BUDDY_AUTO_ENSURE") || takeover_requested()
}

fn maybe_upgrade_running_daemon(
    client: BuddyClient,
    canonical_endpoint: &str,
    explicit_endpoint: bool,
) -> BuddyClient {
    if !client.is_connected() || !auto_ensure_requested() {
        return client;
    }
    let Some(pong) = client.ping(Duration::from_millis(120)) else {
        return client;
    };
    let Some(cli) = installed_companion_cli() else {
        return client;
    };
    let installed = query_cli_version(&cli);
    let takeover = takeover_requested();
    if !should_upgrade_running_daemon(installed.as_deref(), &pong.version, takeover) {
        return client;
    }
    let mut cmd = std::process::Command::new(&cli);
    cmd.args(["ensure", "--json"]);
    if explicit_endpoint {
        cmd.args(["--endpoint", canonical_endpoint]);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    if cmd.status().is_ok_and(|s| s.success()) {
        let reconnected = BuddyClient::try_connect_to(canonical_endpoint);
        if reconnected.is_connected() {
            return reconnected;
        }
    }
    client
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
    if primary.is_connected() {
        return maybe_upgrade_running_daemon(primary, &canonical, explicit_endpoint);
    }
    if !needs_legacy_fallback(&canonical, explicit_endpoint, primary.is_connected()) {
        return primary;
    }
    let legacy = BuddyClient::try_connect_to(LEGACY_ENDPOINT);
    if legacy.is_connected() {
        maybe_upgrade_running_daemon(legacy, &canonical, explicit_endpoint)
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

pub(crate) fn global_client() -> BuddyClient {
    global_producer().client()
}

pub(crate) fn global_producer() -> &'static CallProducer {
    static NOOP: OnceLock<CallProducer> = OnceLock::new();
    static CONNECT: OnceLock<CallProducer> = OnceLock::new();
    let report = evaluate_suppression();
    if suppress_buddy(&report) {
        NOOP.get_or_init(|| CallProducer::new(BuddyClient::noop()))
    } else {
        // An explicit force override (canonical or legacy) must reach the
        // companion even under CI/test; connect directly instead of going
        // through the upstream policy that would re-suppress it (see the doc
        // comment on `connect_global_client`).
        CONNECT.get_or_init(|| CallProducer::new(connect_global_client(force_attach(&report))))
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
    let session = DEFAULT_CLI_SESSION_ID.to_owned();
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
    let session = DEFAULT_CLI_SESSION_ID.to_owned();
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
fn emit_gateway_connecting_inner(client: &BuddyClient, host: &str, port: u16) {
    emit(
        client,
        BuddyEvent::Status {
            session: DEFAULT_CLI_SESSION_ID.to_owned(),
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
            session: DEFAULT_CLI_SESSION_ID.to_owned(),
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
            session: DEFAULT_CLI_SESSION_ID.to_owned(),
            status: BuddyStatus::Failed,
            detail: Some(format!("{host}:{port}: {error}")),
            progress: None,
            target: build_target(Some("gateway"), Some("ensure")),
        },
    );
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
        supports_ownership: bool,
        miss_ack_at: Option<usize>,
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
            let mut budgets = self.ack_budgets.lock().unwrap();
            budgets.push(timeout);
            if Some(budgets.len()) == self.miss_ack_at {
                self.pong.take();
                return Ok(None);
            }
            Ok(self.pong.take().map(|token| {
                let mut pong = serde_json::json!({
                    "pong": token, "protocol_version": 2, "version": "test", "pid": 1
                });
                if self.supports_ownership {
                    pong["capabilities"] = serde_json::json!(["connection_owned"]);
                }
                pong.to_string()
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

    #[test]
    fn independent_connections_to_same_endpoint_keep_separate_lifetimes() {
        let (one, events_one) = recording_client();
        let (two, events_two) = recording_client();
        assert_eq!(one.endpoint(), two.endpoint());
        let a = CallProducer::new(one);
        let b = CallProducer::new(two);
        let meta = serde_json::json!({"agent_context":{"session_id":"artist"}});
        let first = a.begin(Some(&meta), "one", DispatchTarget::default());
        let second = b.begin(Some(&meta), "two", DispatchTarget::default());
        first.finish(true, None);
        assert!(matches!(
            decode_events(&events_one, 0).last(),
            Some(BuddyEvent::SessionEnd { .. })
        ));
        assert!(matches!(
            decode_events(&events_two, 0).first(),
            Some(BuddyEvent::SessionStart { .. })
        ));
        assert!(
            !decode_events(&events_two, 0)
                .iter()
                .any(|e| matches!(e, BuddyEvent::SessionEnd { .. }))
        );
        second.finish(true, None);
        assert!(matches!(
            decode_events(&events_two, 0).last(),
            Some(BuddyEvent::SessionEnd { .. })
        ));
    }

    #[test]
    fn overlapping_producers_retry_unacknowledged_start_and_share_last_release() {
        let (client, frames) = recording_client();
        let a = CallProducer::new(client.clone());
        let b = CallProducer::new(client);
        let oversized_label = "x".repeat(agent_buddy_protocol::MAX_FRAME_BYTES + 1);
        let oversized_meta = serde_json::json!({
            "agent_context": { "session_id": "artist", "label": oversized_label }
        });
        let meta = serde_json::json!({"agent_context":{"session_id":"artist"}});
        let first = a.begin(Some(&oversized_meta), "first", DispatchTarget::default());
        assert!(decode_events(&frames, 0).is_empty());
        let second = b.begin(Some(&meta), "second", DispatchTarget::default());
        let third = a.begin(Some(&meta), "third", DispatchTarget::default());
        second.finish(true, None);
        first.finish(false, None);
        let during = decode_events(&frames, 0);
        assert_eq!(
            during
                .iter()
                .filter(|e| matches!(e, BuddyEvent::SessionStart { .. }))
                .count(),
            1
        );
        assert!(
            !during
                .iter()
                .any(|e| matches!(e, BuddyEvent::SessionEnd { .. }))
        );
        third.finish(true, None);
        assert!(
            matches!(decode_events(&frames,0).last(),Some(BuddyEvent::SessionEnd{session}) if session=="artist")
        );
    }

    #[tokio::test]
    async fn concurrent_calls_release_only_after_the_last_guard() {
        let (client, frames) = recording_client();
        let producer = CallProducer::new(client);
        let meta = serde_json::json!({"agent_context":{"session_id":"artist","role":"anim","parent_session_id":"director"}});
        let target = || DispatchTarget::app(Some("maya"));
        let waiting = producer.observe(Some(&meta), "bake", target(), std::future::pending());
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("fixture returned early"),
            _ = std::future::ready(()) => {}
        }
        let failure = producer
            .observe(Some(&meta), "preview", target(), async {
                Ok(serde_json::json!({"isError":true}))
            })
            .await
            .unwrap();
        assert_eq!(failure["isError"], true);
        let during = decode_events(&frames, 6);
        assert_eq!(
            during
                .iter()
                .filter(|event| matches!(event, BuddyEvent::SessionStart { .. }))
                .count(),
            1
        );
        assert!(during.iter().any(|event| matches!(
            event,
            BuddyEvent::Orav {
                ok: Some(false),
                ..
            }
        )));
        assert!(!during.iter().any(|event| matches!(
            event,
            BuddyEvent::SessionEnd { .. }
                | BuddyEvent::Status {
                    status: BuddyStatus::Done | BuddyStatus::Failed,
                    ..
                }
        )));
        // Poll through the waiting threshold without executing the tool again.
        assert!(
            tokio::time::timeout(Duration::from_millis(400), &mut waiting)
                .await
                .is_err()
        );
        assert!(decode_events(&frames, 8).iter().any(|event| matches!(event, BuddyEvent::Status {detail: Some(d), ..} if d == "Waiting for application")));
    }

    #[tokio::test]
    async fn dropped_attributed_dispatch_verifies_failure_and_releases_once() {
        let (client, frames) = recording_client();
        let producer = CallProducer::new(client);
        let meta = serde_json::json!({"agent_context":{"session_id":"worker"}});
        let result = tokio::time::timeout(
            Duration::from_millis(5),
            producer.observe(
                Some(&meta),
                "cancel",
                DispatchTarget::default(),
                std::future::pending(),
            ),
        )
        .await;
        assert!(result.is_err());
        let events = decode_events(&frames, 6);
        assert!(
            matches!(&events[4], BuddyEvent::Status { status: BuddyStatus::Failed, detail: Some(d), ..} if d.contains("interrupted"))
        );
        assert!(matches!(&events[5], BuddyEvent::SessionEnd { session } if session == "worker"));
    }

    #[tokio::test]
    async fn unbound_actor_omits_label_only_targets() {
        let (client, frames) = recording_client();
        let producer = CallProducer::new(client);
        let meta = serde_json::json!({"agent_context":{"session_id":"cua-actor"}});
        producer
            .observe(
                Some(&meta),
                "inspect",
                DispatchTarget::app(Some("maya")),
                async { Ok(serde_json::json!({"ok":true})) },
            )
            .await
            .unwrap();
        for event in decode_events(&frames, 6) {
            match event {
                BuddyEvent::SessionStart { target, .. }
                | BuddyEvent::Status { target, .. }
                | BuddyEvent::Orav { target, .. } => assert!(target.is_none()),
                BuddyEvent::SessionEnd { .. } => {}
                _ => panic!("unexpected dispatch event"),
            }
        }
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
        recording_client_with_budgets(Arc::default(), true)
    }

    fn recording_client_with_budgets(
        ack_budgets: Arc<Mutex<Vec<Duration>>>,
        supports_ownership: bool,
    ) -> (BuddyClient, Arc<Mutex<Vec<String>>>) {
        recording_client_with_fault(ack_budgets, supports_ownership, None, "mock://cli-test")
    }
    pub(super) fn recording_client_with_fault(
        ack_budgets: Arc<Mutex<Vec<Duration>>>,
        supports_ownership: bool,
        miss_ack_at: Option<usize>,
        endpoint: &str,
    ) -> (BuddyClient, Arc<Mutex<Vec<String>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let client = BuddyClient::from_transports(
            endpoint,
            Box::new(RecordingTransport {
                frames: Arc::clone(&frames),
                pong: None,
                supports_ownership,
                miss_ack_at: None,
                ack_budgets: Arc::clone(&ack_budgets),
            }),
            Box::new(RecordingTransport {
                frames: Arc::clone(&frames),
                pong: None,
                supports_ownership,
                miss_ack_at,
                ack_budgets,
            }),
        );
        (client, frames)
    }

    #[tokio::test]
    async fn legacy_daemon_receives_no_attributed_events_and_the_tool_still_runs() {
        let (client, frames) = recording_client_with_budgets(Arc::default(), false);
        let producer = CallProducer::new(client);
        let meta = serde_json::json!({"agent_context":{"session_id":"artist"}});
        let payload = serde_json::json!({"ok":true});
        let result = producer
            .observe(Some(&meta), "inspect", DispatchTarget::default(), async {
                Ok(payload.clone())
            })
            .await
            .unwrap();
        assert_eq!(result, payload);
        let frames = frames.lock().unwrap();
        assert!(!frames.is_empty());
        assert!(frames.iter().all(|line| matches!(
            BuddyCommand::from_jsonl(line).unwrap(),
            BuddyCommand::Ping { .. }
        )));
    }

    #[test]
    fn call_completion_allows_a_delayed_terminal_ack() {
        for ok in [true, false] {
            let budgets = Arc::default();
            let (client, _) = recording_client_with_budgets(Arc::clone(&budgets), true);
            let producer = CallProducer::new(client);
            let call = producer.begin(None, "publish", DispatchTarget::default());
            budgets.lock().unwrap().clear();
            call.finish(ok, None);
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

    #[test]
    fn upgrade_policy_detects_newer_installed_cli_version() {
        assert_eq!(
            super::parse_cli_version("agent-buddy 0.4.0\n"),
            Some(semver::Version::new(0, 4, 0))
        );
        assert_eq!(super::parse_cli_version("not-a-version"), None);

        assert!(super::should_upgrade_running_daemon(
            Some("0.4.0"),
            "0.3.0",
            false
        ));
        assert!(!super::should_upgrade_running_daemon(
            Some("0.3.0"),
            "0.3.0",
            false
        ));
        assert!(!super::should_upgrade_running_daemon(
            Some("0.2.0"),
            "0.3.0",
            false
        ));
        assert!(!super::should_upgrade_running_daemon(None, "0.3.0", false));
        assert!(super::should_upgrade_running_daemon(
            Some("0.3.0"),
            "0.3.0",
            true
        ));
    }
}
