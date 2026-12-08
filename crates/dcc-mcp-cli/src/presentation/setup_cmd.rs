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
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::application::components::ComponentService;
use crate::application::dcc_discovery::{DccInstallation, canonical_dcc_type, supported_dcc_types};
use crate::presentation::output::ExitCode;

/// Upper bound on a single buffered SSE line. An event stream that never sends
/// a newline must not grow the client buffer without limit.
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;

/// Upper bound on the accumulated `data:` bytes of one SSE frame. A stream that
/// sends many short lines without a blank line must not grow the block buffer
/// without limit even though every individual line stays under the line cap.
const MAX_SSE_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Upstream change that first publishes lifecycle events on `/v1/events`.
/// Kept in user-visible errors so an operator can identify a gateway that
/// serves the route without the hook stream.
const EVENTS_FEATURE_REFERENCE: &str = "Core #3055";

/// Minimum gateway version that publishes lifecycle hooks on `/v1/events`.
/// The bundled SDK (v0.22.5) predates that change and only forwards internal
/// node events, so an HTTP/SSE handshake alone cannot prove compatibility.
/// Operators running a custom build can opt out of this check (see
/// [`ENV_ALLOW_UNVERSIONED_EVENTS_GATEWAY`]).
const EVENTS_MIN_GATEWAY_VERSION: &str = "0.22.6";

/// Capability of a specific gateway binary, as reported by the plan step.
///
/// `events_available` is only true when the *selected* binary's `--version`
/// parses to a release that includes [`EVENTS_FEATURE_REFERENCE`]. It must
/// never be derived from the download target: the resolver prefers a binary
/// beside the CLI or in the cache, so a stale gateway can be selected even
/// when a newer download version is configured.
fn events_readiness_for_selected(selected: Option<&GatewaySelection>) -> Value {
    let minimum = semver::Version::parse(EVENTS_MIN_GATEWAY_VERSION).expect("valid floor");
    let mut value = json!({
        "minimum_gateway_version": EVENTS_MIN_GATEWAY_VERSION,
        "events_available": false,
        "events_feature_reference": EVENTS_FEATURE_REFERENCE,
    });
    match selected {
        Some(sel) => {
            let banner = sel.version_banner.clone().unwrap_or_default();
            value["gateway_path"] = json!(sel.path);
            value["gateway_source"] = json!(sel.source);
            value["gateway_version"] = json!(banner);
            if let Some(parsed) = &sel.parsed_version {
                value["gateway_version_parsed"] = json!(parsed.to_string());
                value["events_available"] = json!(parsed >= &minimum);
            } else {
                value["version_probe_error"] = json!(sel.error.clone().unwrap_or_default());
            }
        }
        None => {
            value["gateway_version"] = Value::Null;
            value["gateway_selection"] = json!("unresolved");
        }
    }
    if value["events_available"].as_bool() != Some(true) {
        value["gateway_version_override"] =
            json!(crate::application::gateway_discovery::ENV_GATEWAY_VERSION);
        value["events_opt_out"] = json!(ENV_ALLOW_UNVERSIONED_EVENTS_GATEWAY);
    }
    value
}

/// Identify the gateway a command actually selected. `source` is the
/// discovery layer (e.g. `same_dir`, `cache`, `download`), so a caller can
/// tell a reused binary from a freshly downloaded one.
struct GatewaySelection {
    path: PathBuf,
    source: &'static str,
    version_banner: Option<String>,
    parsed_version: Option<semver::Version>,
    error: Option<String>,
}

impl GatewaySelection {
    fn from_path(path: PathBuf, source: &'static str) -> Self {
        let (version_banner, parsed_version, error) =
            crate::application::gateway_discovery::probe_binary_version_detail(&path);
        Self {
            path,
            source,
            version_banner,
            parsed_version,
            error,
        }
    }

    /// Reuse a version already probed by `diagnose_gateway_bin` so the plan
    /// step does not launch the binary a second time.
    fn from_probe(
        path: PathBuf,
        source: &'static str,
        version_banner: Option<String>,
        error: Option<String>,
    ) -> Self {
        let parsed_version = version_banner
            .as_deref()
            .and_then(crate::application::gateway_discovery::parse_binary_version);
        Self {
            path,
            source,
            version_banner,
            parsed_version,
            error,
        }
    }
}

/// Pure builder for the download-target readiness contract, used by tests
/// to pin the version floor without depending on the compile-time SDK tag.
#[cfg(test)]
fn events_readiness_for_download_target(version: &str) -> Value {
    let minimum = semver::Version::parse(EVENTS_MIN_GATEWAY_VERSION).expect("valid floor");
    let compatible = semver::Version::parse(version.trim_start_matches('v'))
        .map(|parsed| parsed >= minimum)
        .unwrap_or(false);
    let mut value = json!({
        "download_target_version": version,
        "minimum_gateway_version": EVENTS_MIN_GATEWAY_VERSION,
        "events_available": compatible,
        "events_feature_reference": EVENTS_FEATURE_REFERENCE,
    });
    if !compatible {
        value["gateway_version_override"] =
            json!(crate::application::gateway_discovery::ENV_GATEWAY_VERSION);
        value["events_opt_out"] = json!(ENV_ALLOW_UNVERSIONED_EVENTS_GATEWAY);
    }
    value
}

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

/// The shell a generated command is written for. Copy/paste commands are
/// rendered for the host platform: POSIX shells use single quotes, Windows
/// PowerShell uses single quotes with doubled apostrophes. `cmd.exe` cannot
/// round-trip arbitrary paths and is deliberately not targeted; the generated
/// command is labelled `powershell` so the reader knows which shell to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandShell {
    Posix,
    PowerShell,
}

impl CommandShell {
    fn for_host() -> Self {
        if cfg!(windows) {
            Self::PowerShell
        } else {
            Self::Posix
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Posix => "sh",
            Self::PowerShell => "powershell",
        }
    }

    /// Quote one argument. Safe characters are passed through; everything else
    /// is wrapped in the target shell's single-quote form. POSIX escapes an
    /// embedded apostrophe as `'\''`; PowerShell doubles it as `''`. Backticks,
    /// dollar signs and other metacharacters are literal inside single quotes
    /// in both shells, so this form cannot change the argument's meaning.
    /// A leading `@` is always quoted for PowerShell: it parses as splatting,
    /// which would expand the operator's path as a variable instead of a literal.
    fn quote(self, value: &str) -> String {
        let needs_powershell_splat_guard = self == Self::PowerShell && value.starts_with('@');
        if !needs_powershell_splat_guard
            && !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./:=+@,".contains(&b))
        {
            return value.to_string();
        }
        match self {
            Self::Posix => format!("'{}'", value.replace('\'', "'\\''")),
            Self::PowerShell => format!("'{}'", value.replace('\'', "''")),
        }
    }
}

/// Build the apply command from the *actual* plan inputs so a user confirming
/// a custom DCC path or `--no-buddy` can re-run exactly what was inspected.
/// Every value is shell-quoted and the DCC type is one of a fixed allow-list,
/// so copying the command cannot change its meaning.
fn apply_command(args: &SetupArgs, dcc_types: &[String], shell: CommandShell) -> String {
    let mut command = String::from("dccmcp setup --yes");
    if args.no_buddy {
        command.push_str(" --no-buddy");
    }
    for dcc in dcc_types {
        command.push_str(" --dcc-type ");
        command.push_str(&shell.quote(dcc));
    }
    for path in &args.paths {
        command.push_str(" --path ");
        command.push_str(&shell.quote(&path.to_string_lossy()));
    }
    command
}

/// An install command that pins the discovered host path instead of relying
/// on ambient discovery, so a custom DCC install survives into `--yes`.
fn install_command(inst: &DccInstallation, shell: CommandShell) -> String {
    format!(
        "dccmcp install --dcc-type {} --dcc-path {} --execute",
        shell.quote(&inst.dcc_type),
        shell.quote(&inst.executable.to_string_lossy())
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

/// Normalize a path into native components for comparison. Discovery
/// canonicalizes discovered executables, but `--path` roots arrive verbatim;
/// they can be relative, pass through symlinks, or carry a Windows `\\?\`
/// prefix and different casing. Resolving both sides to canonical components
/// keeps a custom install from losing priority over a standard install
/// discovered at a different spelling.
///
/// Components — not a flattened string — keep the comparison correct at two
/// edges: a Windows drive root (`C:\` → `C:/`) must not grow a double slash
/// when a child is appended, and a POSIX backslash is a literal filename byte
/// that must not be conflated with a separator.
fn comparable_components(path: &Path) -> Vec<String> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    comparable_components_from_text(&canonical.to_string_lossy(), cfg!(windows))
}

/// Pure component split, kept separate so both native path styles can be
/// tested on any host. `windows_style` controls both separator folding and
/// case folding.
fn comparable_components_from_text(text: &str, windows_style: bool) -> Vec<String> {
    let trimmed = text.strip_prefix(r"\\?\").unwrap_or(text);
    let normalized = if windows_style {
        trimmed.replace('\\', "/")
    } else {
        trimmed.to_string()
    };
    // Splitting on `/` drops repeated separators, including a doubled one at a
    // drive root, without merging a POSIX `a\b` directory with `a/b`.
    normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| {
            if windows_style {
                part.to_ascii_lowercase()
            } else {
                part.to_string()
            }
        })
        .collect()
}

/// Whether a discovered installation lives under one of the operator-provided
/// `--path` roots. Comparing whole components prevents `/foo/bar` from
/// matching a root of `/foo/bar2`, even when the root is a filesystem root.
fn installation_in_custom_root(inst: &DccInstallation, paths: &[PathBuf]) -> bool {
    let executable = comparable_components(&inst.executable);
    paths.iter().any(|root| {
        let root = comparable_components(root);
        executable.starts_with(&root)
    })
}

pub(crate) async fn run_setup(args: SetupArgs) -> Result<SetupOutcome> {
    let env_get = |k: &str| std::env::var(k).ok();
    let headless = headless_reason(&env_get, in_container());
    let want_buddy = !args.no_buddy && headless.is_none();
    let command_shell = CommandShell::for_host();

    // Validate before doing any work: arbitrary --dcc-type strings must never
    // reach a generated command or an install request.
    let dcc_types = canonical_dcc_types(&args)?;

    // Resolve operator-provided scan roots once. Relative paths are resolved
    // against the current directory and canonicalized so they compare equal to
    // the canonicalized executables returned by discovery.
    let search_roots: Vec<PathBuf> = args
        .paths
        .iter()
        .map(|root| std::env::current_dir().unwrap_or_default().join(root))
        .collect();

    // 1. Gateway / server binary. Readiness is derived from the binary that is
    //    actually selected (same-dir/cache), not from the download target.
    let gateway_before = crate::application::gateway_discovery::diagnose_gateway_bin(None);
    let plan_selection = gateway_before.path.clone().map(|path| {
        GatewaySelection::from_probe(
            path,
            gateway_before.source,
            gateway_before.version.clone(),
            gateway_before.error.clone(),
        )
    });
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
        crate::application::dcc_discovery::discover_dcc_installations(None, &search_roots);
    let targets = install_targets(&dcc_types, &discovery.installations, &search_roots);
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
            "install_command": install_command(inst, command_shell),
            "install_command_shell": command_shell.label(),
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
                "events_readiness": events_readiness_for_selected(plan_selection.as_ref()),
                "components": components,
                "dcc_installations": dccs,
                "next": {
                    "code": "confirm_with_user",
                    "apply_command": apply_command(&args, &dcc_types, command_shell),
                    "apply_command_shell": command_shell.label(),
                    "install_targets": targets,
                },
            }),
            exit_code: 0,
        });
    }

    // Apply. A failed download must not be reported as an installed gateway:
    // the strict resolver never falls back to the CLI's own executable.
    let mut exit_code = 0;
    let resolved =
        crate::application::gateway_discovery::resolve_gateway_bin_for_install(None).await;
    let resolved_selection = match &resolved {
        Ok(path) => Some(GatewaySelection::from_path(path.clone(), "resolved")),
        Err(_) => {
            record_failure(&mut exit_code, ExitCode::Unavailable.as_i32());
            None
        }
    };
    let gateway_after = match &resolved_selection {
        Some(sel) => json!({"status": "ok", "path": sel.path, "version": sel.version_banner}),
        None => json!({
            "status": "failed",
            "message": resolved.as_ref().err().map(|e| e.to_string()).unwrap_or_default(),
            "events_feature_reference": EVENTS_FEATURE_REFERENCE,
        }),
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
            "events_readiness": events_readiness_for_selected(resolved_selection.as_ref()),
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

/// Environment override for operators running a custom or pre-release gateway
/// that is known to publish lifecycle events but cannot be version-checked.
const ENV_ALLOW_UNVERSIONED_EVENTS_GATEWAY: &str = "DCC_MCP_ALLOW_UNVERSIONED_EVENTS_GATEWAY";

/// Read the gateway version from its public OpenAPI document. The version is
/// reported by every released gateway, so it lets us reject a known-incompatible
/// one before it silently serves an empty hook stream. A missing/unparseable
/// version is not treated as incompatible — the SSE handshake still applies —
/// but an explicitly older version is.
async fn gateway_version(client: &reqwest::Client, base_url: &str) -> Option<semver::Version> {
    let url = format!("{}/v1/openapi.json", base_url.trim_end_matches('/'));
    let response = client
        .get(&url)
        .send()
        .await
        .ok()
        .filter(|r| r.status().is_success())?;
    let doc: Value = response.json().await.ok()?;
    let raw = doc.get("info")?.get("version")?.as_str()?;
    semver::Version::parse(raw.trim().trim_start_matches('v')).ok()
}

/// Reject a gateway known not to publish lifecycle events on `/v1/events`.
/// Gateways older than [`EVENTS_MIN_GATEWAY_VERSION`](self) serve the SSE route
/// but only forward internal node events; an HTTP 200 with a text/event-stream
/// content type cannot distinguish them from a compatible gateway.
async fn ensure_events_gateway(client: &reqwest::Client, base_url: &str) -> Result<()> {
    let allow_unversioned = std::env::var(ENV_ALLOW_UNVERSIONED_EVENTS_GATEWAY)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if allow_unversioned {
        return Ok(());
    }
    let minimum = semver::Version::parse(EVENTS_MIN_GATEWAY_VERSION).expect("valid floor");
    if let Some(version) = gateway_version(client, base_url).await
        && version < minimum
    {
        bail!(
            "gateway {version} does not publish lifecycle events on /v1/events; \
             a gateway >= {EVENTS_MIN_GATEWAY_VERSION} with {EVENTS_FEATURE_REFERENCE} is required"
        );
    }
    Ok(())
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
    // Bytes accumulated by `data:` lines in the current frame, reset on the
    // blank line that terminates it. Bounds short-line floods that no
    // per-event `--limit` could ever stop.
    block_data_bytes: usize,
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
                self.block_data_bytes = 0;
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
                let line_bytes = line.len();
                self.block_data_bytes = self
                    .block_data_bytes
                    .checked_add(line_bytes)
                    .filter(|total| *total <= MAX_SSE_FRAME_BYTES)
                    .ok_or_else(|| {
                        anyhow::anyhow!("SSE frame data exceeds {MAX_SSE_FRAME_BYTES} bytes")
                    })?;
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
    ensure_events_gateway(&client, base_url).await?;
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
            if !payload.trim_start().starts_with('{') {
                continue;
            }
            // Only successfully parsed JSON is emitted, and always as a single
            // compact line. A frame may carry several `data:` lines joined by
            // newlines; writing the raw payload would break the NDJSON contract
            // into invalid records. Malformed records are skipped, never echoed.
            let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            let topic = parsed
                .get("topic")
                .or_else(|| parsed.get("type"))
                .and_then(Value::as_str)
                // `event: lag` (and other control messages) carry no topic, so
                // fall back to the SSE event name before applying the filter.
                .or(message.event.as_deref())
                .unwrap_or_default();
            if !topic_allowed(&filter, topic) {
                continue;
            }
            let compact = serde_json::to_string(&parsed)?;
            let mut out = stdout.lock();
            writeln!(out, "{compact}")?;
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

    fn selection_from_banner(banner: Option<&str>, source: &'static str) -> GatewaySelection {
        GatewaySelection::from_probe(
            PathBuf::from("dcc-mcp-server"),
            source,
            banner.map(str::to_owned),
            None,
        )
    }

    #[test]
    fn events_readiness_reports_download_target_capability_gap() {
        // The download target is informational; the bundled SDK predates the
        // hook stream and must point operators at the pin and the opt-out.
        let old = events_readiness_for_download_target("0.22.5");
        assert_eq!(old["events_available"], false);
        assert_eq!(old["minimum_gateway_version"], "0.22.6");
        assert_eq!(old["gateway_version_override"], "DCC_MCP_GATEWAY_VERSION");
        assert_eq!(
            old["events_opt_out"],
            "DCC_MCP_ALLOW_UNVERSIONED_EVENTS_GATEWAY"
        );

        let current = events_readiness_for_download_target("v0.22.6");
        assert_eq!(current["events_available"], true);
        assert!(current.get("gateway_version_override").is_none());
        assert!(current.get("events_opt_out").is_none());
    }

    #[test]
    fn events_readiness_uses_selected_gateway_not_download_target() {
        // Regression: a stale same-dir binary must NOT be reported as events
        // capable just because a newer download target is configured.
        let reused = selection_from_banner(Some("dcc-mcp-server 0.22.5"), "same_dir");
        let readiness = events_readiness_for_selected(Some(&reused));
        assert_eq!(readiness["events_available"], false);
        assert_eq!(readiness["gateway_source"], "same_dir");
        assert_eq!(readiness["gateway_version"], "dcc-mcp-server 0.22.5");
        assert_eq!(readiness["gateway_version_parsed"], "0.22.5");
        assert_eq!(
            readiness["gateway_version_override"],
            "DCC_MCP_GATEWAY_VERSION"
        );

        let fresh = selection_from_banner(Some("dcc-mcp-server 0.22.6"), "download");
        let readiness = events_readiness_for_selected(Some(&fresh));
        assert_eq!(readiness["events_available"], true);
        assert_eq!(readiness["gateway_source"], "download");
        assert!(readiness.get("gateway_version_override").is_none());
    }

    #[test]
    fn events_readiness_never_claims_capability_without_probe() {
        // An unparseable banner or a failed probe must fail closed so setup
        // cannot advertise events on an unverified gateway.
        let unknown = selection_from_banner(Some("custom build"), "explicit");
        let readiness = events_readiness_for_selected(Some(&unknown));
        assert_eq!(readiness["events_available"], false);
        assert!(readiness.get("version_probe_error").is_some());

        let none = events_readiness_for_selected(None);
        assert_eq!(none["events_available"], false);
        assert_eq!(none["gateway_selection"], "unresolved");
    }

    #[test]
    fn parse_binary_version_handles_released_banner_format() {
        // The binary downloaded from the official release prints exactly this.
        assert_eq!(
            crate::application::gateway_discovery::parse_binary_version("dcc-mcp-server 0.22.5"),
            Some(semver::Version::new(0, 22, 5))
        );
        assert_eq!(
            crate::application::gateway_discovery::parse_binary_version("v0.22.6-rc.1"),
            Some(semver::Version::parse("0.22.6-rc.1").unwrap())
        );
        assert_eq!(
            crate::application::gateway_discovery::parse_binary_version("no version here"),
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
    fn decoder_bounds_accumulated_frame_data() {
        // Many short `data:` lines never breach the per-line cap, but the whole
        // frame must still be bounded because no event is emitted until a blank
        // line terminates it.
        let mut decoder = SseLineDecoder::default();
        let line = "data: xxxxxxxxxxxx\n";
        // `block_data_bytes` counts the full `data:` line without its newline.
        let bytes_per_line = line.len() - 1;
        let repeats = MAX_SSE_FRAME_BYTES / bytes_per_line + 2;
        let stream = line.repeat(repeats);
        let err = decoder.push(stream.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("SSE frame data exceeds"));
    }

    #[test]
    fn decoder_resets_frame_data_after_blank_line() {
        let mut decoder = SseLineDecoder::default();
        let frame = "data: abc\ndata: def\n\ndata: ghi\n\n";
        let decoded = decoder.push(frame.as_bytes()).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].data, "abc\ndef");
        assert_eq!(decoded[1].data, "ghi");
        assert_eq!(decoder.block_data_bytes, 0);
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
        let shell = CommandShell::for_host();
        assert!(install_command(&inst, shell).contains(&format!(
            "--dcc-path {}",
            shell.quote("/opt/maya 2026/bin/maya")
        )));
        let args = SetupArgs {
            yes: false,
            no_buddy: true,
            dcc_types: vec!["maya".into()],
            paths: vec![PathBuf::from("/opt/maya 2026")],
        };
        let types = canonical_dcc_types(&args).unwrap();
        let command = apply_command(&args, &types, shell);
        assert!(command.contains("--dcc-type maya"));
        assert!(command.contains(&format!("--path {}", shell.quote("/opt/maya 2026"))));
        assert!(command.contains("--no-buddy"));
    }

    #[test]
    fn powershell_quote_handles_apostrophe_in_path() {
        // A Windows path containing an apostrophe must stay a single argument
        // under PowerShell; POSIX single-quote escaping breaks it there.
        let value = "C:\\Program Files\\O'Brien\\maya.exe";
        let quoted = CommandShell::PowerShell.quote(value);
        assert_eq!(quoted, "'C:\\Program Files\\O''Brien\\maya.exe'");
        assert!(
            !quoted.contains("'\\''"),
            "POSIX escape leaked into PowerShell"
        );
    }

    #[test]
    fn posix_quote_handles_apostrophe_in_path() {
        let value = "/opt/O'Brien/maya";
        let quoted = CommandShell::Posix.quote(value);
        assert_eq!(quoted, "'/opt/O'\\''Brien/maya'");
    }

    #[test]
    fn powershell_quote_forces_literal_for_at_prefixed_path() {
        // PowerShell parses a bare leading `@` as splatting, which expands the
        // operator's path as a variable. It must always be single-quoted.
        assert_eq!(CommandShell::PowerShell.quote("@custom"), "'@custom'");
        assert_eq!(
            CommandShell::PowerShell.quote("@custom\\maya"),
            "'@custom\\maya'"
        );
        // POSIX has no splatting; a leading `@` in a safe path stays literal.
        assert_eq!(CommandShell::Posix.quote("@custom"), "@custom");
    }

    #[test]
    fn comparable_components_treat_drive_root_as_prefix_without_double_slash() {
        let root = comparable_components_from_text("C:/", true);
        let child = comparable_components_from_text("C:/Program Files/Maya/bin/maya", true);
        assert_eq!(root, vec!["c:"]);
        assert!(
            child.starts_with(&root),
            "drive root must match its children"
        );

        // The drive itself must not be confused with a sibling prefix.
        let other = comparable_components_from_text("D:/maya/bin/maya", true);
        assert!(!other.starts_with(&root));
    }

    #[test]
    fn comparable_components_keeps_posix_backslash_distinct_from_separator() {
        // On POSIX a backslash is a valid filename byte, not a separator. A
        // directory named `a\b` must not match one named `a/b`.
        let backslash = comparable_components_from_text("/roots/a\\b/maya", false);
        let slash = comparable_components_from_text("/roots/a/b/maya", false);
        assert_eq!(backslash, vec!["roots", "a\\b", "maya"]);
        assert!(!backslash.starts_with(&slash));
        assert!(!slash.starts_with(&backslash));
    }

    #[test]
    fn comparable_components_windows_folds_separators_and_case() {
        let windows = comparable_components_from_text(r"\\?\C:\Program Files\Maya", true);
        assert_eq!(windows, vec!["c:", "program files", "maya"]);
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
