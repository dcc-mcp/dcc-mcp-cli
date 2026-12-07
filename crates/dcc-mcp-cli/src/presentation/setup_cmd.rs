//! `dccmcp setup` — first-run onboarding and `dccmcp events` — the public
//! gateway hook stream.
//!
//! Setup is plan-first: without `--yes` it only inspects (components, the
//! gateway binary, locally installed DCC applications) and returns a
//! machine-readable plan. With `--yes` it installs the companion components
//! and, for each `--dcc-type` the user confirmed, the DCC adapter. Output
//! carries stable codes only; the calling agent renders them in the user's
//! language, so no display text is hard-coded here.
//!
//! The visual companion (dcc-buddy) is optional. It is skipped automatically
//! in headless environments (CI, SSH, containers, no display) and every other
//! feature works without it.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::application::components::ComponentService;
use crate::application::dcc_discovery::DccInstallation;
use crate::presentation::output::ExitCode;

/// Upper bound on a single buffered SSE line. An event stream that never sends
/// a newline must not grow the client buffer without limit.
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;

/// Upstream change that first publishes lifecycle events on `/v1/events`.
/// Kept in user-visible errors so an operator can identify a gateway that
/// serves the route without the hook stream.
const EVENTS_FEATURE_REFERENCE: &str = "Core #3055";

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct SetupArgs {
    /// Apply the plan. Without it, setup only inspects and reports.
    #[arg(long)]
    pub yes: bool,
    /// Never install the visual companion (dcc-buddy).
    #[arg(long)]
    pub no_buddy: bool,
    /// DCC adapters to install (repeatable), chosen from the scan result.
    #[arg(long = "dcc-type")]
    pub dcc_types: Vec<String>,
    /// Additional roots to scan for DCC applications.
    #[arg(long = "path")]
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct EventsArgs {
    /// Topic filter, comma separated; exact names or `prefix.*` (e.g. `skill.*,tool.*`).
    #[arg(long, alias = "filter")]
    pub topics: Option<String>,
    /// Stop after this many events (0 = stream until interrupted).
    #[arg(long, default_value_t = 0)]
    pub limit: usize,
}

/// The setup result plus the process exit code, computed before any
/// `--select` field trimming so a failed install can never serialize as a
/// successful run.
#[derive(Debug, Clone)]
pub(crate) struct SetupOutcome {
    pub value: Value,
    pub exit_code: i32,
}

/// Why the visual companion should be skipped, if it should.
pub(crate) fn headless_reason(
    get: &dyn Fn(&str) -> Option<String>,
    in_container: bool,
) -> Option<&'static str> {
    let set = |k: &str| get(k).is_some_and(|v| !v.is_empty() && v != "0");
    if set("DCC_BUDDY_DISABLE") {
        return Some("disabled_by_env");
    }
    if set("CI") {
        return Some("ci");
    }
    if in_container {
        return Some("container");
    }
    if set("SSH_CONNECTION") || set("SSH_TTY") {
        return Some("ssh");
    }
    if cfg!(target_os = "linux") && !set("DISPLAY") && !set("WAYLAND_DISPLAY") {
        return Some("no_display");
    }
    None
}

fn in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
}

fn component_status(name: &str) -> Value {
    match ComponentService::for_current_process(name).and_then(|s| s.status()) {
        Ok(v) => v,
        Err(e) => json!({"component": name, "status": "error", "message": e.to_string()}),
    }
}

async fn ensure_component(name: &str) -> Value {
    match ComponentService::for_current_process(name) {
        Ok(service) => match service.ensure(None).await {
            Ok(v) => v,
            Err(e) => json!({"component": name, "status": "failed", "message": e.to_string()}),
        },
        Err(e) => json!({"component": name, "status": "failed", "message": e.to_string()}),
    }
}

fn component_failed(result: &Value) -> bool {
    matches!(
        result.get("status").and_then(Value::as_str),
        Some("failed" | "error")
    )
}

/// Preserve the first non-zero failure so the most relevant cause wins while
/// still running every planned step.
fn record_failure(exit_code: &mut i32, candidate: i32) {
    if *exit_code == 0 && candidate != 0 {
        *exit_code = candidate;
    }
}

/// Build the apply command from the *actual* plan inputs so a user confirming
/// a custom DCC path or `--no-buddy` can re-run exactly what was inspected.
fn apply_command(args: &SetupArgs) -> String {
    let mut command = String::from("dccmcp setup --yes");
    if args.no_buddy {
        command.push_str(" --no-buddy");
    }
    for dcc in &args.dcc_types {
        command.push_str(" --dcc-type ");
        command.push_str(dcc);
    }
    for path in &args.paths {
        command.push_str(" --path ");
        command.push_str(&shell_quote(&path.to_string_lossy()));
    }
    command
}

/// Quote a value for display in a generated shell command.
fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=+@,".contains(&b))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// An install command that pins the discovered host path instead of relying
/// on ambient discovery, so a custom DCC install survives into `--yes`.
fn install_command(inst: &DccInstallation) -> String {
    format!(
        "dccmcp install --dcc-type {} --dcc-path {} --execute",
        inst.dcc_type,
        shell_quote(&inst.executable.to_string_lossy())
    )
}

/// Match a requested DCC type to a discovered installation, if any.
fn selected_installation<'a>(
    installations: &'a [DccInstallation],
    dcc_type: &str,
) -> Option<&'a DccInstallation> {
    installations
        .iter()
        .find(|inst| inst.dcc_type.eq_ignore_ascii_case(dcc_type))
}

pub(crate) async fn run_setup(args: SetupArgs) -> Result<SetupOutcome> {
    let env_get = |k: &str| std::env::var(k).ok();
    let headless = headless_reason(&env_get, in_container());
    let want_buddy = !args.no_buddy && headless.is_none();

    // 1. Gateway / server binary.
    let gateway_before = crate::application::gateway_discovery::diagnose_gateway_bin(None);
    // 2. Companion components.
    let mut components = vec![
        json!({"component": "dcc-cua", "required": true, "before": component_status("dcc-cua")}),
    ];
    components.push(json!({
        "component": "dcc-buddy",
        "required": false,
        "selected": want_buddy,
        "skip_reason": if args.no_buddy { Some("user_opt_out") } else { headless },
        "before": component_status("dcc-buddy"),
    }));
    // 3. Locally installed DCC applications.
    let discovery =
        crate::application::dcc_discovery::discover_dcc_installations(None, &args.paths);
    let mut dccs: Vec<Value> = Vec::new();
    for inst in &discovery.installations {
        dccs.push(json!({
            "dcc_type": inst.dcc_type,
            "display_name": inst.display_name,
            "version": inst.version,
            "executable": inst.executable,
            "selected": args.dcc_types.iter().any(|d| d.eq_ignore_ascii_case(&inst.dcc_type)),
            "install_command": install_command(inst),
        }));
    }

    if !args.yes {
        return Ok(SetupOutcome {
            value: json!({
                "schema_version": 1,
                "mode": "plan",
                "ok": true,
                "exit_code": 0,
                "headless": headless,
                "gateway_binary": gateway_before,
                "components": components,
                "dcc_installations": dccs,
                "next": {
                    "code": "confirm_with_user",
                    "apply_command": apply_command(&args),
                },
            }),
            exit_code: 0,
        });
    }

    // Apply. A failed download must not be reported as an installed gateway:
    // the strict resolver never falls back to the CLI's own executable.
    let mut exit_code = 0;
    let gateway_after =
        match crate::application::gateway_discovery::resolve_gateway_bin_for_install(None).await {
            Ok(path) => json!({"status": "ok", "path": path}),
            Err(e) => {
                record_failure(&mut exit_code, ExitCode::Unavailable.as_i32());
                json!({
                    "status": "failed",
                    "message": e.to_string(),
                    "events_feature_reference": EVENTS_FEATURE_REFERENCE,
                })
            }
        };
    let cua_result = ensure_component("dcc-cua").await;
    if component_failed(&cua_result) {
        record_failure(&mut exit_code, ExitCode::GeneralError.as_i32());
    }
    let mut applied = vec![json!({"component": "dcc-cua", "result": cua_result})];
    if want_buddy {
        let buddy_result = ensure_component("dcc-buddy").await;
        if component_failed(&buddy_result) {
            record_failure(&mut exit_code, ExitCode::GeneralError.as_i32());
        }
        applied.push(json!({"component": "dcc-buddy", "result": buddy_result}));
    } else {
        applied.push(json!({"component": "dcc-buddy", "result": {"status": "skipped", "reason": if args.no_buddy { Some("user_opt_out") } else { headless }}}));
    }
    let mut adapters = Vec::new();
    for dcc in &args.dcc_types {
        let service = crate::application::install::InstallService::refreshed(false).await;
        let report = service.execute(
            crate::domain::install::InstallRequest {
                dcc_type: dcc.clone(),
                version: None,
                catalog_path: None,
                python: None,
                dcc_path: selected_installation(&discovery.installations, dcc)
                    .map(|inst| inst.executable.clone()),
                plugin_source: None,
                adobe_debug_root: None,
            },
            // --yes is the consent; never prompt a second time.
            true,
        );
        record_failure(&mut exit_code, report.exit_code);
        adapters.push(json!({"dcc_type": dcc, "exit_code": report.exit_code, "report": serde_json::to_value(&report)?}));
    }
    Ok(SetupOutcome {
        value: json!({
            "schema_version": 1,
            "mode": "apply",
            "ok": exit_code == 0,
            "exit_code": exit_code,
            "headless": headless,
            "gateway_binary": gateway_after,
            "components": applied,
            "adapters": adapters,
            "dcc_installations": dccs,
            "next": {"code": "verify", "command": "dccmcp doctor"},
        }),
        exit_code,
    })
}

/// Parse a comma-separated topic filter into exact names and `prefix.*`
/// patterns, matching the gateway's own filter semantics.
fn parse_topics(filter: Option<&str>) -> HashSet<String> {
    filter
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .map(str::to_owned)
        .collect()
}

fn topic_allowed(filter: &HashSet<String>, topic: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    // The gateway always forwards its stream-interruption signal.
    topic == "lag"
        || filter.contains(topic)
        || filter.iter().any(|pattern| {
            pattern.strip_suffix(".*").is_some_and(|prefix| {
                topic.starts_with(prefix) && topic[prefix.len()..].starts_with('.')
            })
        })
}

/// Build the `/v1/events` URL with correctly encoded query parameters.
fn events_url(base_url: &str, topics: Option<&str>) -> Result<String> {
    let mut url = reqwest::Url::parse(&format!("{}/v1/events", base_url.trim_end_matches('/')))
        .context("invalid gateway base URL for events stream")?;
    if let Some(topics) = topics.filter(|value| !value.trim().is_empty()) {
        url.query_pairs_mut().append_pair("topics", topics);
    }
    Ok(url.to_string())
}

/// Verify the live endpoint is the lifecycle event stream before consuming it.
/// Older gateways expose either no route or a route without hook subscriptions;
/// both must fail explicitly rather than silently yielding an empty stream.
fn validate_events_response(status: reqwest::StatusCode, content_type: Option<&str>) -> Result<()> {
    if !status.is_success() {
        bail!(
            "gateway /v1/events returned HTTP {status}; a gateway publishing lifecycle events is required ({EVENTS_FEATURE_REFERENCE})"
        );
    }
    let content_type = content_type.unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("text/event-stream")
    {
        bail!(
            "gateway /v1/events returned content type '{content_type}' instead of text/event-stream; a gateway publishing lifecycle events is required ({EVENTS_FEATURE_REFERENCE})"
        );
    }
    Ok(())
}

/// Incrementally decode complete SSE lines from arbitrary byte chunks.
///
/// Multi-byte UTF-8 characters are only decoded once a full line is present,
/// so a network chunk boundary can never split a character into a lossy
/// replacement. The byte buffer is capped to avoid unbounded growth when a
/// stream never terminates a line.
#[derive(Debug, Default)]
struct SseLineDecoder {
    pending: Vec<u8>,
}

impl SseLineDecoder {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        self.pending.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(pos) = self.pending.iter().position(|byte| *byte == b'\n') {
            let raw: Vec<u8> = self.pending.drain(..=pos).collect();
            let mut raw = raw;
            if raw.last() == Some(&b'\n') {
                raw.pop();
            }
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            if raw.len() > MAX_SSE_LINE_BYTES {
                bail!("SSE line exceeds {MAX_SSE_LINE_BYTES} bytes without terminating");
            }
            let line = String::from_utf8(raw).context("event stream line is not valid UTF-8")?;
            lines.push(line);
        }
        if self.pending.len() > MAX_SSE_LINE_BYTES {
            bail!("incomplete SSE line exceeds {MAX_SSE_LINE_BYTES} bytes without a newline");
        }
        Ok(lines)
    }
}

/// Extract the JSON payload of an SSE `data:` field, if present.
fn sse_data_payload(line: &str) -> Option<&str> {
    let data = line.strip_prefix("data:")?;
    let data = data.strip_prefix(' ').unwrap_or(data);
    let data = data.trim_end();
    if data.is_empty() || !data.starts_with('{') {
        return None;
    }
    Some(data)
}

/// Stream the gateway's public `/v1/events` hook feed as NDJSON on stdout.
///
/// Only event payloads are written to stdout — no trailing summary object is
/// ever mixed into the NDJSON contract. A successful run (including reaching
/// `--limit`) returns the success exit code; a missing or incompatible stream
/// returns a non-zero code so callers cannot mistake it for a valid feed.
pub(crate) async fn run_events(base_url: &str, args: &EventsArgs) -> Result<i32> {
    let url = events_url(base_url, args.topics.as_deref())?;
    let client = reqwest::Client::builder().build()?;
    let response = client
        .get(&url)
        .header("accept", "text/event-stream")
        .send()
        .await
        .with_context(|| format!("connecting to gateway events stream at {url}"))?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    validate_events_response(status, content_type.as_deref())?;

    let mut response = response;
    let filter = parse_topics(args.topics.as_deref());
    let mut decoder = SseLineDecoder::default();
    let mut count = 0usize;
    let stdout = std::io::stdout();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("reading gateway events stream")?
    {
        for line in decoder.push(&chunk)? {
            let Some(payload) = sse_data_payload(&line) else {
                continue;
            };
            let topic = serde_json::from_str::<Value>(payload)
                .ok()
                .and_then(|event| {
                    event
                        .get("topic")
                        .or_else(|| event.get("type"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if !topic_allowed(&filter, &topic) {
                continue;
            }
            let mut out = stdout.lock();
            writeln!(out, "{payload}")?;
            out.flush()?;
            count += 1;
            if args.limit > 0 && count >= args.limit {
                return Ok(ExitCode::Success.as_i32());
            }
        }
    }
    let _ = count;
    Ok(ExitCode::Success.as_i32())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn headless_detection_prefers_explicit_disable_and_ci() {
        assert_eq!(
            headless_reason(&env(&[("DCC_BUDDY_DISABLE", "1")]), false),
            Some("disabled_by_env")
        );
        assert_eq!(headless_reason(&env(&[("CI", "true")]), false), Some("ci"));
        assert_eq!(
            headless_reason(&env(&[("DISPLAY", ":0")]), true),
            Some("container")
        );
        assert_eq!(
            headless_reason(&env(&[("DISPLAY", ":0"), ("SSH_CONNECTION", "a b")]), false),
            Some("ssh")
        );
    }

    #[test]
    fn desktop_is_not_headless() {
        assert_eq!(
            headless_reason(&env(&[("DISPLAY", ":0"), ("CI", "0")]), false),
            None
        );
    }

    #[test]
    fn decoder_preserves_utf8_split_across_chunks() {
        let line = "data: {\"data\":{\"skill\":\"maya-绑定\"}}\n";
        let mut decoder = SseLineDecoder::default();
        let bytes = line.as_bytes();
        let mut decoded = Vec::new();
        for chunk in bytes.chunks(1) {
            decoded.extend(decoder.push(chunk).unwrap());
        }
        assert_eq!(decoded, vec![line.trim_end_matches('\n')]);
        assert!(!decoded[0].contains('\u{fffd}'));
    }

    #[test]
    fn decoder_rejects_unterminated_overflow() {
        let mut decoder = SseLineDecoder::default();
        let err = decoder
            .push(&vec![b'x'; MAX_SSE_LINE_BYTES + 1])
            .unwrap_err();
        assert!(err.to_string().contains("without a newline"));
    }

    #[test]
    fn decoder_rejects_invalid_utf8_line() {
        let mut decoder = SseLineDecoder::default();
        let err = decoder.push(&[0xff, 0xfe, b'\n']).unwrap_err();
        assert!(err.to_string().contains("not valid UTF-8"));
    }

    #[test]
    fn data_payload_skips_comments_and_heartbeats() {
        assert_eq!(sse_data_payload(": keep-alive"), None);
        assert_eq!(sse_data_payload("data: keep-alive"), None);
        assert_eq!(sse_data_payload("data:"), None);
        assert_eq!(
            sse_data_payload("data: {\"topic\":\"tool.failed\"}"),
            Some("{\"topic\":\"tool.failed\"}")
        );
    }

    #[test]
    fn topic_filter_matches_gateway_semantics() {
        let filter = parse_topics(Some("skill.*,tool.failed"));
        assert!(topic_allowed(&filter, "skill.loaded"));
        assert!(topic_allowed(&filter, "tool.failed"));
        assert!(!topic_allowed(&filter, "tool.completed"));
        assert!(topic_allowed(&filter, "lag"));
        assert!(topic_allowed(&HashSet::new(), "anything"));
    }

    #[test]
    fn events_url_encodes_topic_filter() {
        let url = events_url("http://localhost:1234/", Some("skill.*,tool.failed")).unwrap();
        let parsed = reqwest::Url::parse(&url).unwrap();
        assert_eq!(parsed.path(), "/v1/events");
        assert_eq!(
            parsed.query_pairs().find(|(k, _)| k == "topics").unwrap().1,
            "skill.*,tool.failed"
        );
    }

    #[test]
    fn response_validation_requires_sse() {
        assert!(
            validate_events_response(
                reqwest::StatusCode::OK,
                Some("text/event-stream; charset=utf-8")
            )
            .is_ok()
        );
        assert!(validate_events_response(reqwest::StatusCode::NOT_FOUND, None).is_err());
        assert!(
            validate_events_response(reqwest::StatusCode::OK, Some("application/json")).is_err()
        );
    }

    #[test]
    fn generated_commands_preserve_custom_paths() {
        let inst = DccInstallation {
            dcc_type: "maya".into(),
            display_name: "Autodesk Maya".into(),
            version: None,
            executable: PathBuf::from("/opt/maya 2026/bin/maya"),
            install_root: PathBuf::from("/opt/maya 2026"),
            python: None,
            source: "extra_root".into(),
        };
        assert!(install_command(&inst).contains("--dcc-path '/opt/maya 2026/bin/maya'"));
        let args = SetupArgs {
            yes: false,
            no_buddy: true,
            dcc_types: vec!["maya".into()],
            paths: vec![PathBuf::from("/opt/maya 2026")],
        };
        let command = apply_command(&args);
        assert!(command.contains("--dcc-type maya"));
        assert!(command.contains("--path '/opt/maya 2026'"));
        assert!(command.contains("--no-buddy"));
        assert_eq!(
            selected_installation(std::slice::from_ref(&inst), "MAYA"),
            Some(&inst)
        );
    }

    #[test]
    fn record_failure_keeps_first_nonzero() {
        let mut code = 0;
        record_failure(&mut code, 0);
        record_failure(&mut code, 3);
        record_failure(&mut code, 1);
        assert_eq!(code, 3);
    }
}
