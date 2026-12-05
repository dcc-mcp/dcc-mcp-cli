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

use std::path::PathBuf;

use serde_json::{Value, json};

use crate::application::components::ComponentService;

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

pub(crate) async fn run_setup(args: SetupArgs) -> anyhow::Result<Value> {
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
            "install_command": format!("dccmcp install --dcc-type {} --execute", inst.dcc_type),
        }));
    }

    if !args.yes {
        return Ok(json!({
            "schema_version": 1,
            "mode": "plan",
            "headless": headless,
            "gateway_binary": gateway_before,
            "components": components,
            "dcc_installations": dccs,
            "next": {
                "code": "confirm_with_user",
                "apply_command": "dccmcp setup --yes [--dcc-type <type>]... [--no-buddy]",
            },
        }));
    }

    // Apply.
    let gateway_after = match crate::application::gateway_discovery::resolve_gateway_bin(None).await
    {
        Ok(path) => json!({"status": "ok", "path": path}),
        Err(e) => json!({"status": "failed", "message": e.to_string()}),
    };
    let mut applied =
        vec![json!({"component": "dcc-cua", "result": ensure_component("dcc-cua").await})];
    if want_buddy {
        applied
            .push(json!({"component": "dcc-buddy", "result": ensure_component("dcc-buddy").await}));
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
                dcc_path: None,
                plugin_source: None,
                adobe_debug_root: None,
            },
            // --yes is the consent; never prompt a second time.
            true,
        );
        adapters.push(json!({"dcc_type": dcc, "exit_code": report.exit_code, "report": serde_json::to_value(&report)?}));
    }
    Ok(json!({
        "schema_version": 1,
        "mode": "apply",
        "headless": headless,
        "gateway_binary": gateway_after,
        "components": applied,
        "adapters": adapters,
        "dcc_installations": dccs,
        "next": {"code": "verify", "command": "dccmcp doctor"},
    }))
}

/// Stream the gateway's public `/v1/events` hook feed as NDJSON on stdout.
pub(crate) async fn run_events(base_url: &str, args: EventsArgs) -> anyhow::Result<Value> {
    use std::io::Write;
    let mut url = format!("{}/v1/events", base_url.trim_end_matches('/'));
    if let Some(filter) = args.topics.as_deref() {
        url.push_str("?topics=");
        url.push_str(&filter.replace(',', "%2C").replace('*', "%2A"));
    }
    let client = reqwest::Client::builder().build()?;
    let mut resp = client
        .get(&url)
        .header("accept", "text/event-stream")
        .send()
        .await?
        .error_for_status()?;
    let mut buf = String::new();
    let mut count = 0usize;
    let stdout = std::io::stdout();
    while let Some(chunk) = resp.chunk().await? {
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(pos) = buf.find('\n') {
            let line: String = buf.drain(..=pos).collect();
            let line = line.trim_end();
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim_start();
                if data.is_empty() || !data.starts_with('{') {
                    continue;
                }
                let mut out = stdout.lock();
                writeln!(out, "{data}")?;
                out.flush()?;
                count += 1;
                if args.limit > 0 && count >= args.limit {
                    return Ok(json!({"schema_version": 1, "events": count}));
                }
            }
        }
    }
    Ok(json!({"schema_version": 1, "events": count, "closed": true}))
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
}
