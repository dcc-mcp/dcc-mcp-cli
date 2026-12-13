use dcc_mcp_updater::Updater;
use serde_json::Value;

use crate::application::package_manager::PackageManagerMarker;
use crate::domain::rest::Endpoint;

mod cache;
mod cli_release;
pub mod policy;
pub mod skill_sync;

pub use cache::{
    ReadOnlyCliUpdateCache, cached_cli_update, is_background_refresh, is_update_restart,
    just_applied_status, read_cli_update_cache, record_cli_update, spawn_cli_update_refresh,
};
pub use policy::{
    POLICY_COMMAND, UpdatePolicy, is_auto_eligible, is_auto_eligible_versions,
    is_same_major_versions, load_policy, policy_path, set_policy_checked,
};
pub use skill_sync::{
    SkillSyncMode, SkillSyncReport, refresh_paired_skills_best_effort, run_skill_sync,
};

pub(crate) fn runtime_cli_name() -> &'static str {
    let name = std::env::current_exe().ok().and_then(|path| {
        path.file_stem()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
    });
    match name.as_deref() {
        Some("dcc-mcp-cli" | "dcc-mcp-cli-bin") => "dcc-mcp-cli",
        Some("dccmcp") => "dccmcp",
        _ => "dccmcp",
    }
}
pub const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The single command that checks, downloads, and stages a CLI update. Both
/// the update policy and the post-apply notification point here so the
/// advertised command cannot drift between them.
const CLI_UPDATE_COMMAND: &str = "dcc-mcp-cli update";
const UNIFIED_UPDATE_COMMAND: &str = "dccmcp update apply";

const SUCCESS_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
const FAILURE_RETRY_INTERVAL_SECS: u64 = 60 * 60;

/// Service for checking and applying binary updates through the gateway.
pub struct UpdateService {
    updater: Updater,
    cli: Option<cli_release::CliRelease>,
    current_version: String,
}

impl UpdateService {
    pub fn new(gateway_url: &str, binary_name: &str, current_version: &str) -> Self {
        Self {
            cli: matches!(binary_name, "dccmcp" | "dcc-mcp-cli")
                .then(|| cli_release::CliRelease::new(binary_name, current_version)),
            updater: Updater::new(gateway_url, binary_name, current_version),
            current_version: current_version.into(),
        }
    }

    pub fn with_endpoint(endpoint: &Endpoint, binary_name: &str, current_version: &str) -> Self {
        Self::new(&endpoint.base_url, binary_name, current_version)
    }

    fn failure(&self, error: &anyhow::Error) -> Value {
        enrich_check_payload(
            serde_json::json!({
                "status": "check_failed", "error": "update_check_failed", "message": error.to_string(),
                "update_available": false, "binary_name": self.updater.binary_name(),
                "current_version": self.current_version,
            }),
            false,
            "live",
            unix_timestamp(),
        )
    }

    pub async fn auto_update(&self) -> anyhow::Result<()> {
        if is_auto_update_blocked() {
            return Ok(());
        }
        if !Updater::has_staged_update(self.updater.binary_name())? {
            let result = self.apply_update_inner(true).await?;
            if result.get("error").is_some() {
                anyhow::bail!("{}", result["message"]);
            }
            if result["status"] == "staged" {
                let receipt = serde_json::json!({
                    "auto_applied": true,
                    "previous_version": result["current_version"],
                    "version": result["latest_version"],
                    "skills_refreshed": result["skills_refreshed"].as_u64().unwrap_or(0),
                    "reload_required": result["reload_required"].as_bool().unwrap_or(false),
                });
                eprintln!("info: auto-staged CLI update: {receipt}");
            }
        }
        Ok(())
    }

    /// Check for available updates and return the stable agent-facing contract.
    pub async fn check_update(&self) -> anyhow::Result<Value> {
        let checked = if let Some(cli) = &self.cli {
            cli.check().await.map(|body| (body, true))
        } else {
            self.updater
                .check_update_json()
                .await
                .map(|result| {
                    let ok = result.success && result.body.get("error").is_none();
                    (result.body, ok)
                })
                .map_err(anyhow::Error::from)
        };
        let (payload, success) = match checked {
            Ok(checked) => checked,
            Err(error) => (
                serde_json::json!({
                    "status": "check_failed",
                    "error": "update_check_failed",
                    "message": error.to_string(),
                    "update_available": false,
                    "binary_name": self.updater.binary_name(),
                    "current_version": self.current_version,
                }),
                false,
            ),
        };
        Ok(enrich_check_payload(
            payload,
            success,
            "live",
            unix_timestamp(),
        ))
    }

    /// Check for and stage an update (download + verify; applied on relaunch).
    ///
    /// `dcc-mcp-cli update` performs the whole update in one step: it reuses
    /// the same release source as `update check`, then downloads and
    /// stages the release without requiring a separate confirmation flag.
    /// Self-update is enabled for every install, package-managed ones
    /// included: it replaces the running binary on the next launch and is the
    /// supported flow everywhere. Nothing has been applied yet when this
    /// returns, so the payload says `staged` and the advisory speaks in the
    /// future tense. When a package manager installed this copy, the result
    /// carries an advisory naming the version that manager still records,
    /// because the staged update will move the binary past it.
    pub async fn apply_update(&self) -> anyhow::Result<Value> {
        self.apply_update_inner(false).await
    }

    async fn apply_update_inner(&self, require_auto_eligible: bool) -> anyhow::Result<Value> {
        let package_manager = crate::application::package_manager::detect();

        if let Some(cli) = &self.cli {
            let value = match cli.apply_with_guard(require_auto_eligible).await {
                Ok(value) => value,
                Err(error) => return Ok(self.failure(&error)),
            };
            let staged = value["update_available"] == true && value["staged"] != Value::Bool(false);
            let mut value = enrich_check_payload(value, true, "live", unix_timestamp());
            if staged {
                value["status"] = "staged".into();
                value["version_status"] = "staged".into();
                if let Some(marker) = package_manager {
                    value["package_manager"] = package_manager_advisory(&marker);
                }
                let skills_refresh = skill_sync::refresh_paired_skills_best_effort().await;
                value["skills_refreshed"] = serde_json::json!(skills_refresh.skills_refreshed);
                value["reload_required"] = Value::Bool(skills_refresh.reload_required);
                value["skills_refresh"] = serde_json::to_value(&skills_refresh)?;
            } else {
                value["skills_refreshed"] = serde_json::json!(0);
                value["reload_required"] = Value::Bool(false);
            }
            return Ok(value);
        }

        let info = match self.updater.check_update().await {
            Ok(info) => info,
            Err(error) => {
                return Ok(enrich_check_payload(
                    serde_json::json!({
                        "status": "check_failed",
                        "error": "update_check_failed",
                        "message": error.to_string(),
                        "update_available": false,
                        "binary_name": self.updater.binary_name(),
                        "current_version": self.current_version,
                    }),
                    false,
                    "live",
                    unix_timestamp(),
                ));
            }
        };

        if !info.update_available {
            return Ok(enrich_check_payload(
                serde_json::json!({
                    "status": "up-to-date",
                    "current_version": info.current_version,
                    "latest_version": info.latest_version,
                    "update_available": false,
                    "binary_name": self.updater.binary_name(),
                    "message": "Already running the latest version."
                }),
                true,
                "live",
                unix_timestamp(),
            ));
        }

        if require_auto_eligible
            && !policy::is_auto_eligible_versions(&info.current_version, &info.latest_version)
        {
            return Ok(enrich_check_payload(
                serde_json::json!({
                    "status": "auto_skipped",
                    "current_version": info.current_version,
                    "latest_version": info.latest_version,
                    "update_available": true,
                    "staged": false,
                    "binary_name": self.updater.binary_name(),
                    "message": "Automatic update skipped: release requires explicit confirmation (major upgrade or prerelease).",
                }),
                true,
                "live",
                unix_timestamp(),
            ));
        }

        // Download and verify the update binary.
        let downloaded = self.updater.download_verified_update(&info).await?;

        // Stage it for replacement on next launch
        Updater::stage_verified_update(
            downloaded.path(),
            self.updater.binary_name(),
            downloaded.sha256(),
        )?;

        let mut payload = enrich_check_payload(
            serde_json::json!({
                "status": "staged",
                "current_version": info.current_version,
                "latest_version": info.latest_version,
                "update_available": true,
                "binary_name": self.updater.binary_name(),
                "staged_at": downloaded.path().to_string_lossy(),
                "message": "Update downloaded and staged. It will be applied on the next CLI launch.",
            }),
            true,
            "live",
            unix_timestamp(),
        );
        if let Some(marker) = package_manager {
            payload["package_manager"] = package_manager_advisory(&marker);
        }
        payload["version_status"] = Value::String("staged".into());
        Ok(payload)
    }
}

fn enrich_check_payload(
    mut payload: Value,
    success: bool,
    source: &str,
    checked_at_unix_secs: u64,
) -> Value {
    let Some(object) = payload.as_object_mut() else {
        return payload;
    };
    let update_available = object
        .get("update_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let binary_name = object
        .get("binary_name")
        .and_then(Value::as_str)
        .unwrap_or(runtime_cli_name())
        .to_string();
    let version_status = if !success {
        "check_failed"
    } else if update_available {
        "update_available"
    } else {
        "up_to_date"
    };
    object.insert(
        "version_status".into(),
        Value::String(version_status.into()),
    );
    object.insert(
        "check".into(),
        serde_json::json!({
            "source": source,
            "checked_at_unix_secs": checked_at_unix_secs,
            "cache_age_secs": 0,
            "next_check_after_secs": if success {
                SUCCESS_CHECK_INTERVAL_SECS
            } else {
                FAILURE_RETRY_INTERVAL_SECS
            },
        }),
    );
    object.insert(
        "compatibility".into(),
        serde_json::json!({
            "status": if !success {
                "unknown"
            } else if update_available {
                "eligible"
            } else {
                "current"
            },
            "target": platform_target(),
            "basis": if update_available {
                "gateway_manifest_asset"
            } else {
                "version_check"
            },
        }),
    );
    let manager = crate::application::package_manager::detect().map(|marker| marker.manager);
    object.insert(
        "update_policy".into(),
        update_policy(&binary_name, manager.as_deref()),
    );
    if !object.contains_key("current_version") {
        object.insert("current_version".into(), Value::String(CLI_VERSION.into()));
    }
    if !object.contains_key("skills_refreshed") {
        object.insert("skills_refreshed".into(), serde_json::json!(0));
    }
    if !object.contains_key("reload_required") {
        object.insert("reload_required".into(), Value::Bool(false));
    }
    enrich_notice_fields(&mut payload);
    payload
}

pub fn is_auto_update_blocked() -> bool {
    cache::is_ci_env()
        || cache::is_update_check_disabled()
        || is_background_refresh()
        || is_update_restart()
        || policy::load_policy() == UpdatePolicy::Off
}

pub fn enrich_notice_fields(payload: &mut Value) {
    enrich_notice_fields_with_policy(payload, policy::load_policy());
}

pub(super) fn enrich_notice_fields_with_policy(payload: &mut Value, active_policy: UpdatePolicy) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    let binary_name = object
        .get("binary_name")
        .and_then(Value::as_str)
        .unwrap_or(runtime_cli_name())
        .to_owned();
    let is_cli = matches!(binary_name.as_str(), "dccmcp" | "dcc-mcp-cli");
    let current = object
        .get("current_version")
        .and_then(Value::as_str)
        .unwrap_or(CLI_VERSION)
        .to_owned();
    let latest = object
        .get("latest_version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let same_major = if latest.is_empty() {
        false
    } else {
        policy::is_same_major_versions(&current, &latest)
    };
    let auto_eligible = is_cli
        && active_policy == UpdatePolicy::Auto
        && !latest.is_empty()
        && policy::is_auto_eligible_versions(&current, &latest);
    let update_command = if is_cli {
        UNIFIED_UPDATE_COMMAND.to_owned()
    } else {
        format!("dccmcp update apply --binary {binary_name}")
    };
    object.insert(
        "policy".into(),
        Value::String(active_policy.as_str().into()),
    );
    object.insert("same_major".into(), Value::Bool(same_major));
    object.insert("auto_eligible".into(), Value::Bool(auto_eligible));
    object.insert("update_command".into(), Value::String(update_command));
    object.insert(
        "policy_command".into(),
        Value::String(policy::POLICY_COMMAND.into()),
    );
    object.insert("refreshes_skills".into(), Value::Bool(is_cli));
}

pub(super) fn mark_cached(mut payload: Value, cache_age_secs: u64) -> Value {
    if let Some(check) = payload.get_mut("check").and_then(Value::as_object_mut) {
        check.insert("source".into(), Value::String("cache".into()));
        check.insert("cache_age_secs".into(), cache_age_secs.into());
    }
    enrich_notice_fields(&mut payload);
    payload
}

/// Describe how an update may be applied for one binary.
///
/// `manager` is passed in rather than re-detected so callers can describe a
/// package-managed install without one being present on the current process.
fn update_policy(binary_name: &str, manager: Option<&str>) -> Value {
    let is_cli = matches!(binary_name, "dccmcp" | "dcc-mcp-cli");
    // Self-update works for package-managed installs too; `manager` only
    // records provenance so callers can re-sync the manager's metadata.
    // A single `dcc-mcp-cli update` checks, downloads, and stages the release,
    // so no separate user-confirmation step is required.
    let apply_supported = is_cli;
    serde_json::json!({
        "requires_user_confirmation": false,
        "apply_supported_by_this_command": apply_supported,
        "apply_command": apply_supported.then_some(CLI_UPDATE_COMMAND),
        "staged_for_next_launch": true,
        "running_server_restarted": false,
        "managed_by_package_manager": manager,
    })
}

/// Describe the package manager that installed this copy.
///
/// Attached to a staged self-update so callers can re-sync the manager's
/// metadata: the update will replace the binary in place on the next
/// launch, so the version the manager recorded falls behind it.
fn package_manager_advisory(marker: &PackageManagerMarker) -> Value {
    serde_json::json!({
        "manager": marker.manager,
        "distribution": marker.distribution,
        "recorded_version": marker.version,
        "marker": crate::application::package_manager::MARKER_FILE_NAME,
        "advisory": marker.advisory_message(),
    })
}

fn platform_target() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_checks_expose_agent_update_contract() {
        let payload = enrich_check_payload(
            serde_json::json!({
                "update_available": true,
                "current_version": "0.20.22",
                "latest_version": "0.20.23",
                "binary_name": runtime_cli_name(),
                "download_url": "https://example.invalid/dcc-mcp-cli",
                "sha256": "a".repeat(64),
            }),
            true,
            "live",
            42,
        );

        assert_eq!(payload["version_status"], "update_available");
        assert_eq!(payload["check"]["source"], "live");
        assert_eq!(payload["check"]["checked_at_unix_secs"], 42);
        assert_eq!(payload["compatibility"]["status"], "eligible");
        assert_eq!(
            payload["update_policy"]["requires_user_confirmation"],
            false
        );
        assert_eq!(
            payload["update_policy"]["apply_command"],
            "dcc-mcp-cli update"
        );
        assert_eq!(payload["update_policy"]["running_server_restarted"], false);
    }

    #[test]
    fn package_managed_installs_still_allow_apply() {
        let marker = crate::application::package_manager::PackageManagerMarker {
            schema_version: crate::application::package_manager::MARKER_SCHEMA_VERSION,
            distribution: "dcc-mcp-cli".into(),
            manager: "pypi".into(),
            version: "0.20.34".into(),
            platform: "windows-x86_64".into(),
            binary: "dcc-mcp-cli-bin.exe".into(),
        };

        // `update check` must keep pointing agents at the one-command update
        // even when a package manager installed this copy.
        let policy = update_policy(runtime_cli_name(), Some(&marker.manager));
        assert_eq!(policy["apply_supported_by_this_command"], true);
        assert_eq!(policy["apply_command"], "dcc-mcp-cli update");
        assert_eq!(policy["requires_user_confirmation"], false);
        assert_eq!(policy["managed_by_package_manager"], "pypi");

        // A staged self-update reports the version the manager still records.
        let advisory = package_manager_advisory(&marker);
        assert_eq!(advisory["manager"], "pypi");
        assert_eq!(advisory["recorded_version"], "0.20.34");
        assert_eq!(
            advisory["marker"],
            crate::application::package_manager::MARKER_FILE_NAME
        );
        assert!(
            advisory["advisory"]
                .as_str()
                .unwrap()
                .contains("uv tool upgrade dcc-mcp-cli"),
            "{}",
            advisory["advisory"]
        );
    }

    #[test]
    fn failed_checks_are_structured_and_retry_sooner() {
        let payload = enrich_check_payload(
            serde_json::json!({
                "status": "manifest_error",
                "error": "failed_to_fetch_update_manifest",
                "message": "offline",
                "update_available": false,
            }),
            false,
            "live",
            42,
        );

        assert_eq!(payload["version_status"], "check_failed");
        assert_eq!(
            payload["check"]["next_check_after_secs"],
            FAILURE_RETRY_INTERVAL_SECS
        );
        assert_eq!(payload["compatibility"]["status"], "unknown");
        assert_eq!(payload["current_version"], CLI_VERSION);
        assert_eq!(payload["skills_refreshed"], 0);
        assert_eq!(payload["reload_required"], false);
    }

    #[test]
    fn non_cli_checks_scope_update_command_and_refreshes_skills() {
        let mut payload = enrich_check_payload(
            serde_json::json!({
                "update_available": true,
                "current_version": "0.18.16",
                "latest_version": "0.18.17",
                "binary_name": "dcc-mcp-server",
            }),
            true,
            "live",
            42,
        );
        enrich_notice_fields_with_policy(&mut payload, UpdatePolicy::Auto);
        assert_eq!(
            payload["update_command"],
            "dccmcp update apply --binary dcc-mcp-server"
        );
        assert_eq!(payload["refreshes_skills"], false);
        assert_eq!(payload["auto_eligible"], false);
    }

    #[tokio::test]
    async fn auto_apply_guard_enforces_same_major_against_single_manifest_fetch() {
        use axum::{Json, Router, routing::get};
        use tokio::sync::oneshot;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let manifest_url = format!("http://{addr}/manifest.json");
        let app = Router::new().route(
            "/manifest.json",
            get(move || async move {
                Json(serde_json::json!({
                    "dccmcp": {
                        "version": "99.0.0",
                        "url": "http://127.0.0.1:1/never-fetched",
                        "sha256": "a".repeat(64),
                    }
                }))
            }),
        );
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let release = cli_release::CliRelease::with_manifest_url(
            "dccmcp",
            CLI_VERSION,
            reqwest::Url::parse(&manifest_url).unwrap(),
        );
        let guarded = release.apply_with_guard(true).await.unwrap();
        assert_eq!(guarded["status"], "auto_skipped");
        assert_eq!(guarded["staged"], false);

        let _ = tx.send(());
        let _ = server.await;
    }
}
