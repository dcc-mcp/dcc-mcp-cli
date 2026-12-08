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
use crate::application::dcc_discovery::{DccInstallation, canonical_dcc_type, supported_dcc_types};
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

/// Canonicalize and validate `--dcc-type` values before they are used in an
/// install request or a copyable command. Arbitrary strings must never be
/// interpolated into a command the user is invited to execute.
fn canonical_dcc_types(args: &SetupArgs) -> Result<Vec<String>> {
    args.dcc_types
        .iter()
        .map(|value| {
            canonical_dcc_type(value).map(str::to_owned).ok_or_else(|| {
                anyhow::anyhow!(
                    "unsupported --dcc-type '{value}'; expected one of: {}",
                    supported_dcc_types().collect::<Vec<_>>().join(", ")
                )
            })
        })
        .collect()
}

/// Build the apply command from the *actual* plan inputs so a user confirming
/// a custom DCC path or `--no-buddy` can re-run exactly what was inspected.
/// Every value is shell-quoted and the DCC type is one of a fixed allow-list,
/// so copying the command cannot change its meaning.
fn apply_command(args: &SetupArgs, dcc_types: &[String]) -> String {
    let mut command = String::from("dccmcp setup --yes");
    if args.no_buddy {
        command.push_str(" --no-buddy");
    }
    for dcc in dcc_types {
        command.push_str(" --dcc-type ");
        command.push_str(&shell_quote(dcc));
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

/// A validated install target: the canonical DCC type and the exact executable
/// the plan selected. Plan and apply share this so a custom install cannot be
/// silently replaced by a standard one discovered at a different path.
#[derive(Debug, Clone, serde::Serialize)]
struct InstallTarget {
    dcc_type: String,
    executable: Option<PathBuf>,
}

/// Resolve install targets from the validated type list and the discovered
/// hosts. When several installations of one type exist, prefer the one whose
/// path came from an explicit `--path` root (an operator-provided target),
/// then break ties by path for determinism.
fn install_targets(
    dcc_types: &[String],
    installations: &[DccInstallation],
    paths: &[PathBuf],
) -> Vec<InstallTarget> {
    dcc_types
        .iter()
        .map(|dcc_type| {
            let executable = installations
                .iter()
                .filter(|inst| inst.dcc_type.eq_ignore_ascii_case(dcc_type))
                .max_by(|left, right| {
                    let left_custom = installation_in_custom_root(left, paths);
                    let right_custom = installation_in_custom_root(right, paths);
                    left_custom
                        .cmp(&right_custom)
                        .then_with(|| left.executable.cmp(&right.executable))
                })
                .map(|inst| inst.executable.clone());
            InstallTarget {
                dcc_type: dcc_type.clone(),
                executable,
            }
        })
        .collect()
}

/// Whether a discovered installation lives under one of the operator-provided
/// `--path` roots.
fn installation_in_custom_root(inst: &DccInstallation, paths: &[PathBuf]) -> bool {
    paths.iter().any(|root| inst.executable.starts_with(root))
}

pub(crate) async fn run_setup(args: SetupArgs) -> Result<SetupOutcome> {
    let env_get = |k: &str| std::env::var(k).ok();
    let headless = headless_reason(&env_get, in_container());
    let want_buddy = !args.no_buddy && headless.is_none();

    // Validate before doing any work: arbitrary --dcc-type strings must never
    // reach a generated command or an install request.
    let dcc_types = canonical_dcc_types(&args)?;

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
    // 3. Locally installed DCC applications. Resolve one explicit target per
    // requested type so plan and apply cannot disagree on which host to use.
    let discovery =
        crate::application::dcc_discovery::discover_dcc_installations(None, &args.paths);
    let targets = install_targets(&dcc_types, &discovery.installations, &args.paths);
    let mut dccs: Vec<Value> = Vec::new();
    for inst in &discovery.installations {
        let chosen = targets.iter().find(|target| {
            target
                .executable
                .as_ref()
                .is_some_and(|path| path == &inst.executable)
        });
        dccs.push(json!({
            "dcc_type": inst.dcc_type,
            "display_name": inst.display_name,
            "version": inst.version,
            "executable": inst.executable,
            "selected": chosen.is_some(),
            "install_target": chosen.is_some(),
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
                    "apply_command": apply_command(&args, &dcc_types),
                    "install_targets": targets,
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
    for target in &targets {
        let service = crate::application::install::InstallService::refreshed(false).await;
        let report = service.execute(
            crate::domain::install::InstallRequest {
                dcc_type: target.dcc_type.clone(),
                version: None,
                catalog_path: None,
                python: None,
                dcc_path: target.executable.clone(),
                plugin_source: None,
                adobe_debug_root: None,
            },
            // --yes is the consent; never prompt a second time.
            true,
        );
        record_failure(&mut exit_code, report.exit_code);
        adapters.push(json!({"dcc_type": target.dcc_type, "exit_code": report.exit_code, "report": serde_json::to_value(&report)?}));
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
            "install_targets": targets,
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

/// Decide which topics to send to the gateway.
///
/// Some gateways filter `topics` by exact name only and silently drop every
/// `prefix.*` pattern. To stay correct across gateway versions, a filter that
/// contains a wildcard is applied entirely client-side: the gateway streams
/// everything it has and [`topic_allowed`] performs the full exact + prefix
/// match. Only all-exact filters are forwarded to the server as an optimization.
fn gateway_topics(filter: Option<&str>) -> Option<String> {
    let tokens: Vec<&str> = filter
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .collect();
    if tokens.is_empty() || tokens.iter().any(|topic| topic.contains('*')) {
        return None;
    }
    let mut unique = tokens;
    unique.sort_unstable();
    unique.dedup();
    Some(unique.join(","))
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

/// Incrementally decode complete SSE messages from arbitrary byte chunks.
///
/// A message is a block of `field: value` lines terminated by a blank line.
/// Multi-byte UTF-8 characters are decoded only once a whole line is present,
/// so a network chunk boundary can never split a character into a lossy
/// replacement. The byte buffer is capped to avoid unbounded growth when a
/// stream never terminates a line.
#[derive(Debug, Default)]
struct SseLineDecoder {
    pending: Vec<u8>,
    // Block state lives on the decoder so a message can span chunk boundaries.
    block_event: Option<String>,
    block_data: Vec<String>,
}

impl SseLineDecoder {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseMessage>> {
        self.pending.extend_from_slice(chunk);
        let mut messages = Vec::new();
        while let Some(pos) = self.pending.iter().position(|byte| *byte == b'\n') {
            let raw: Vec<u8> = self.pending.drain(..=pos).collect();
            let mut raw = raw;
            raw.pop(); // trailing '\n'
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            if raw.len() > MAX_SSE_LINE_BYTES {
                bail!("SSE line exceeds {MAX_SSE_LINE_BYTES} bytes without terminating");
            }
            let line = String::from_utf8(raw).context("event stream line is not valid UTF-8")?;
            if line.is_empty() {
                if let Some(data) = join_data(&mut self.block_data) {
                    messages.push(SseMessage {
                        event: self.block_event.take(),
                        data,
                    });
                } else {
                    self.block_event = None;
                }
                continue;
            }
            if let Some(name) = line.strip_prefix("event:") {
                self.block_event = Some(name.trim().to_string());
            } else if line.starts_with("data:") {
                self.block_data.push(line.to_string());
            }
            // Comment (`: ...`) and other fields are ignored.
        }
        if self.pending.len() > MAX_SSE_LINE_BYTES {
            bail!("incomplete SSE line exceeds {MAX_SSE_LINE_BYTES} bytes without a newline");
        }
        Ok(messages)
    }
}

fn join_data(lines: &mut Vec<String>) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let joined = lines
        .iter()
        .map(|line| {
            let value = line.strip_prefix("data:").unwrap_or(line);
            value.strip_prefix(' ').unwrap_or(value)
        })
        .collect::<Vec<_>>()
        .join("\n");
    lines.clear();
    Some(joined)
}

/// One decoded SSE message with its optional `event:` name and JSON `data:`.
#[derive(Debug, PartialEq, Eq)]
struct SseMessage {
    event: Option<String>,
    data: String,
}

/// Stream the gateway's public `/v1/events` hook feed as NDJSON on stdout.
///
/// Only event payloads are written to stdout — no trailing summary object is
/// ever mixed into the NDJSON contract. A successful run (including reaching
/// `--limit`) returns the success exit code; a missing or incompatible stream
/// returns a non-zero code so callers cannot mistake it for a valid feed.
pub(crate) async fn run_events(base_url: &str, args: &EventsArgs) -> Result<i32> {
    // Wildcard filters are applied locally so gateways that only filter exact
    // names cannot drop matching events before we see them.
    let url = events_url(base_url, gateway_topics(args.topics.as_deref()).as_deref())?;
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
        for message in decoder.push(&chunk)? {
            let payload = message.data.as_str();
            if !payload.starts_with('{') {
                continue;
            }
            let parsed = serde_json::from_str::<Value>(payload).ok();
            let topic = parsed
                .as_ref()
                .and_then(|event| {
                    event
                        .get("topic")
                        .or_else(|| event.get("type"))
                        .and_then(Value::as_str)
                })
                // `event: lag` (and other control messages) carry no topic, so
                // fall back to the SSE event name before applying the filter.
                .or(message.event.as_deref())
                .unwrap_or_default();
            if !topic_allowed(&filter, topic) {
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
        let block = "event: message\ndata: {\"data\":{\"skill\":\"maya-绑定\"}}\n\n";
        let mut decoder = SseLineDecoder::default();
        let mut decoded = Vec::new();
        for chunk in block.as_bytes().chunks(1) {
            decoded.extend(decoder.push(chunk).unwrap());
        }
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].event.as_deref(), Some("message"));
        assert_eq!(decoded[0].data, "{\"data\":{\"skill\":\"maya-绑定\"}}");
        assert!(!decoded[0].data.contains('\u{fffd}'));
    }

    #[test]
    fn decoder_emits_lag_with_event_name_and_no_topic() {
        let block = ": keep-alive\n\nevent: lag\ndata: {\"note\":\"event stream interrupted\"}\n\n";
        let mut decoder = SseLineDecoder::default();
        let decoded = decoder.push(block.as_bytes()).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].event.as_deref(), Some("lag"));
        assert_eq!(decoded[0].data, "{\"note\":\"event stream interrupted\"}");
        // No topic inside the JSON — the event name is the only signal.
        let parsed: Value = serde_json::from_str(&decoded[0].data).unwrap();
        assert!(parsed.get("topic").is_none() && parsed.get("type").is_none());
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
    fn topic_filter_matches_gateway_semantics() {
        let filter = parse_topics(Some("skill.*,tool.failed"));
        assert!(topic_allowed(&filter, "skill.loaded"));
        assert!(topic_allowed(&filter, "tool.failed"));
        assert!(!topic_allowed(&filter, "tool.completed"));
        assert!(topic_allowed(&filter, "lag"));
        assert!(topic_allowed(&HashSet::new(), "anything"));
    }

    #[test]
    fn gateway_topics_keeps_wildcards_local_and_forwards_exact() {
        assert_eq!(gateway_topics(Some("skill.*,tool.failed")), None);
        assert_eq!(gateway_topics(Some("*")), None);
        assert_eq!(gateway_topics(None), None);
        assert_eq!(
            gateway_topics(Some("tool.failed, skill.loaded,tool.failed")).as_deref(),
            Some("skill.loaded,tool.failed")
        );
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
        let types = canonical_dcc_types(&args).unwrap();
        let command = apply_command(&args, &types);
        assert!(command.contains("--dcc-type maya"));
        assert!(command.contains("--path '/opt/maya 2026'"));
        assert!(command.contains("--no-buddy"));
    }

    #[test]
    fn generated_command_rejects_shell_metacharacters_in_dcc_type() {
        let args = SetupArgs {
            yes: false,
            no_buddy: false,
            dcc_types: vec!["maya; touch /tmp/pwned".into()],
            paths: vec![],
        };
        let err = canonical_dcc_types(&args).unwrap_err().to_string();
        assert!(err.contains("unsupported --dcc-type"), "unexpected: {err}");
        assert!(
            !err.contains("/tmp/pwned; touch"),
            "raw value leaked: {err}"
        );
    }

    #[test]
    fn install_target_prefers_explicit_path_root() {
        let standard = DccInstallation {
            dcc_type: "maya".into(),
            display_name: "Maya".into(),
            version: None,
            executable: PathBuf::from("/opt/Autodesk/maya/bin/maya"),
            install_root: PathBuf::from("/opt/Autodesk/maya"),
            python: None,
            source: "common_path".into(),
        };
        let custom = DccInstallation {
            dcc_type: "maya".into(),
            display_name: "Maya".into(),
            version: None,
            executable: PathBuf::from("/custom/maya/bin/maya"),
            install_root: PathBuf::from("/custom/maya"),
            python: None,
            source: "extra_root".into(),
        };
        // Discovery sorts the standard path first; the operator's --path root
        // must still win so plan and apply bind to the same executable.
        let targets = install_targets(
            &["maya".to_string()],
            &[standard, custom.clone()],
            &[PathBuf::from("/custom")],
        );
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].executable.as_ref(), Some(&custom.executable));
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
