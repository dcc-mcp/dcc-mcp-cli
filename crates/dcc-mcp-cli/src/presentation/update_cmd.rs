use clap::Subcommand;
use serde_json::Value;

use super::output::{ExitCode, OutputWriter};
use crate::application::update::policy::{
    POLICY_COMMAND, PolicyChangeError, load_policy, load_record, policy_path, set_policy_checked,
};
use crate::application::update::{
    CLI_VERSION, SkillSyncMode, UpdatePolicy, UpdateService, cached_cli_update,
    enrich_notice_fields, is_background_refresh, just_applied_status, record_cli_update,
    run_skill_sync, runtime_cli_name, spawn_cli_update_refresh,
};

#[derive(Debug, Subcommand)]
pub(crate) enum UpdateAction {
    /// Discover components in official catalogs without installing or probing hosts.
    Discover(DiscoverArgs),
    /// Inspect official releases without installing, starting services, or writing caches.
    Inspect(InspectArgs),
    /// Check whether a newer version is available.
    Check {
        #[arg(long)]
        binary: Option<String>,
        #[arg(long)]
        current_version: Option<String>,
    },
    /// Download the latest CLI version and stage it for the next launch.
    ///
    /// Retained for backward compatibility: a bare `dcc-mcp-cli update`
    /// performs the same check, download, and staging in one step.
    Apply {
        #[arg(long)]
        binary: Option<String>,
        #[arg(long)]
        current_version: Option<String>,
        /// Accepted for backward compatibility; updates no longer require a
        /// confirmation flag.
        #[arg(long)]
        yes: bool,
    },
    /// View or change the persistent CLI update policy (`ask`, `auto`, `off`).
    Policy {
        #[command(subcommand)]
        action: Option<PolicyAction>,
    },
    /// Check or refresh installed official DCC-MCP Skills from GitHub Releases.
    Skills(SkillsArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum PolicyAction {
    /// Show the current persistent update policy (default).
    Show,
    /// Set the persistent update policy (`ask`, `auto`, or `off`).
    Set {
        /// Update policy mode (`ask`, `auto`, or `off`).
        #[arg(value_enum)]
        policy: UpdatePolicy,
        /// Required confirmation flag when setting policy to `auto`.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct SkillsArgs {
    /// Only check installed official Skills without modifying files (default).
    #[arg(long, conflicts_with = "apply")]
    pub check: bool,
    /// Download, verify SHA-256, and refresh outdated installed official Skills.
    #[arg(long, conflicts_with = "check")]
    pub apply: bool,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct DiscoverArgs {
    /// Read existing verified installation metadata and bundled entries only.
    #[arg(long)]
    pub offline: bool,
    /// Search names, descriptions, requirements, and package metadata.
    #[arg(long, default_value = "")]
    pub query: String,
    /// Exact generic target, for example application:editor or dcc:blender.
    #[arg(long, value_parser = parse_discovery_target)]
    pub target: Option<dcc_mcp_catalog::CatalogTarget>,
    /// Restrict discovery to one official provider.
    #[arg(long, value_parser = crate::domain::ecosystem_discovery::PROVIDER_IDS)]
    pub provider: Option<String>,
    /// Maximum returned components across providers (1-200).
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=200))]
    pub limit: u16,
}

fn parse_discovery_target(value: &str) -> Result<dcc_mcp_catalog::CatalogTarget, String> {
    dcc_mcp_marketplace::parse_target(value)
        .map_err(|_| "expected dcc|application|game|web:ID with a non-empty ID".to_owned())
}

pub(crate) async fn run_discovery(args: DiscoverArgs) -> anyhow::Result<UpdateCommandResult> {
    let report = crate::application::ecosystem_discovery::discover(
        crate::domain::ecosystem_discovery::DiscoveryRequest {
            offline: args.offline,
            query: args.query,
            target: args.target,
            provider: args.provider,
            limit: usize::from(args.limit),
        },
    )
    .await;
    let exit_code = if report.status == "complete" {
        ExitCode::Success
    } else {
        ExitCode::Unavailable
    };
    Ok(UpdateCommandResult {
        value: serde_json::to_value(report)?,
        failed: exit_code != ExitCode::Success,
        exit_code,
    })
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct InspectArgs {
    /// Use existing observations only; never contact a release service.
    #[arg(long)]
    pub offline: bool,
    /// Release channel. This provider currently supports stable only.
    #[arg(long, default_value = "stable")]
    pub channel: String,
    /// Canonical official CLI or Core issue URL to check for exact release-note fix evidence.
    #[arg(long, value_parser = parse_official_issue)]
    pub issue: Option<String>,
}

fn parse_official_issue(value: &str) -> Result<String, String> {
    crate::domain::update_inspection::official_issue_number(value)
        .map(|_| value.to_owned())
        .ok_or_else(|| {
            "expected a canonical dcc-mcp-cli or dcc-mcp-core GitHub issue URL".to_owned()
        })
}

pub(crate) async fn run_inspection(args: InspectArgs) -> anyhow::Result<UpdateCommandResult> {
    let report = crate::application::update_inspection::inspect_current_cli(
        crate::application::update_inspection::InspectRequest {
            offline: args.offline,
            channel: args.channel,
            issue_url: args.issue,
        },
    )
    .await;
    let exit_code = if report.version_reason == "unsupported_channel" {
        ExitCode::InvalidInput
    } else if report.source.refresh_error.is_some() {
        ExitCode::Unavailable
    } else {
        ExitCode::Success
    };
    Ok(UpdateCommandResult {
        value: serde_json::to_value(report)?,
        failed: exit_code != ExitCode::Success,
        exit_code,
    })
}

pub(crate) struct UpdateCommandResult {
    pub value: Value,
    pub failed: bool,
    pub exit_code: ExitCode,
}

pub(crate) async fn run(
    base_url: &str,
    action: Option<UpdateAction>,
) -> anyhow::Result<UpdateCommandResult> {
    let (value, exit_code) = match action {
        // The executable dispatches this before cli::run(), which can apply
        // staged updates. Keep this handler free of cache writes as well.
        Some(UpdateAction::Inspect(args)) => return run_inspection(args).await,
        Some(UpdateAction::Discover(args)) => return run_discovery(args).await,
        Some(UpdateAction::Check {
            binary,
            current_version,
        }) => {
            let binary_name = binary.unwrap_or_else(|| runtime_cli_name().to_string());
            let current_version = current_version.unwrap_or_else(|| CLI_VERSION.to_string());
            let cache_default_cli =
                binary_name == runtime_cli_name() && current_version == CLI_VERSION;
            let service = UpdateService::new(base_url, &binary_name, &current_version);
            let value = service.check_update().await?;
            if cache_default_cli {
                record_cli_update(&value);
            }
            let exit_code = if value.get("error").is_some() {
                ExitCode::Unavailable
            } else {
                ExitCode::Success
            };
            (value, exit_code)
        }
        // A bare `dcc-mcp-cli update` runs the whole update (check, download,
        // stage) in one step. `update apply` stays as a backward-compatible
        // alias; its `--yes` flag is still accepted but no longer gates the
        // download. Both paths share `run_apply` and therefore the same
        // version determination as `update check`.
        None => run_apply(base_url, None, None).await?,
        Some(UpdateAction::Apply {
            yes,
            binary,
            current_version,
        }) => {
            let _ = yes;
            run_apply(base_url, binary.as_deref(), current_version.as_deref()).await?
        }
        Some(UpdateAction::Policy { action }) => return run_policy(action),
        Some(UpdateAction::Skills(args)) => return run_skills(args).await,
    };
    Ok(UpdateCommandResult {
        failed: exit_code != ExitCode::Success,
        value,
        exit_code,
    })
}

/// Check for and stage the latest CLI update. This is the single update path
/// used by both the default `dcc-mcp-cli update` and `update apply`, so the
/// version decision always comes from the gateway check performed by
/// `UpdateService::apply_update`.
async fn run_apply(
    base_url: &str,
    binary: Option<&str>,
    current_version: Option<&str>,
) -> anyhow::Result<(Value, ExitCode)> {
    let service = UpdateService::new(
        base_url,
        binary.unwrap_or_else(|| runtime_cli_name()),
        current_version.unwrap_or(CLI_VERSION),
    );
    let value = service.apply_update().await?;
    let exit_code = if value["error"].as_str().is_some() {
        ExitCode::Unavailable
    } else {
        ExitCode::Success
    };
    Ok((value, exit_code))
}

fn run_policy(action: Option<PolicyAction>) -> anyhow::Result<UpdateCommandResult> {
    let path = policy_path();
    let path_str = path.to_string_lossy().into_owned();
    match action.unwrap_or(PolicyAction::Show) {
        PolicyAction::Show => {
            let record = load_record();
            let policy = record.as_ref().map(|r| r.policy).unwrap_or_default();
            Ok(UpdateCommandResult {
                failed: false,
                exit_code: ExitCode::Success,
                value: serde_json::json!({
                    "status": "ok",
                    "schema_version": 1,
                    "policy": policy.as_str(),
                    "configured": record.is_some(),
                    "updated_at": record.map(|r| r.updated_at),
                    "path": path_str,
                    "same_major_only": true,
                    "policy_command": POLICY_COMMAND,
                }),
            })
        }
        PolicyAction::Set { policy, yes } => {
            let previous = load_policy();
            match set_policy_checked(policy, yes) {
                Ok(record) => Ok(UpdateCommandResult {
                    failed: false,
                    exit_code: ExitCode::Success,
                    value: serde_json::json!({
                        "status": "updated",
                        "schema_version": record.schema_version,
                        "policy": record.policy.as_str(),
                        "previous_policy": previous.as_str(),
                        "updated_at": record.updated_at,
                        "path": path_str,
                        "same_major_only": true,
                    }),
                }),
                Err(PolicyChangeError::ConfirmationRequired) => Ok(UpdateCommandResult {
                    failed: true,
                    exit_code: ExitCode::InvalidInput,
                    value: serde_json::json!({
                        "status": "confirmation_required",
                        "error": "confirmation_required",
                        "message": "Setting update policy to `auto` requires `--yes`.",
                        "policy": previous.as_str(),
                        "requested_policy": "auto",
                        "required_flag": "--yes",
                        "policy_command": POLICY_COMMAND,
                    }),
                }),
                Err(PolicyChangeError::Storage(err)) => Err(err),
            }
        }
    }
}

pub(crate) async fn run_skills(args: SkillsArgs) -> anyhow::Result<UpdateCommandResult> {
    let mode = if args.apply {
        SkillSyncMode::Apply
    } else {
        SkillSyncMode::Check
    };
    match run_skill_sync(mode).await {
        Ok(report) => {
            let failed = report.error.is_some();
            let exit_code = if failed {
                ExitCode::Unavailable
            } else {
                ExitCode::Success
            };
            Ok(UpdateCommandResult {
                failed,
                exit_code,
                value: serde_json::to_value(report)?,
            })
        }
        Err(err) => Ok(UpdateCommandResult {
            failed: true,
            exit_code: ExitCode::Unavailable,
            value: serde_json::json!({
                "status": if args.apply { "refresh_failed" } else { "check_failed" },
                "error": "skill_sync_failed",
                "message": err.to_string(),
                "mode": if args.apply { "apply" } else { "check" },
                "reload_required": false,
            }),
        }),
    }
}

pub(crate) fn surface_cached_cli_update(
    value: &mut Value,
    writer: &OutputWriter,
    base_url: &str,
    enabled_for_command: bool,
) -> anyhow::Result<()> {
    if !enabled_for_command || is_background_refresh() {
        return Ok(());
    }

    let cached = cached_cli_update();
    let status = just_applied_status().or(cached.notification);
    if let Some(mut status) = status {
        enrich_notice_fields(&mut status);
        if let Some(object) = value.as_object_mut() {
            object.insert("cli_update".into(), status.clone());
        }
        match status["version_status"].as_str() {
            Some("update_available") => writer.diagnostic(&format!(
                "info: dcc-mcp-cli {} -> {} is available. Run `dcc-mcp-cli update` to download and stage it; the new version activates on the next CLI launch and does not restart running servers.",
                status["current_version"].as_str().unwrap_or("unknown"),
                status["latest_version"].as_str().unwrap_or("unknown"),
            ))?,
            Some("applied") => writer.diagnostic(
                "info: the staged dcc-mcp-cli update was applied on this launch; running servers were not restarted",
            )?,
            _ => {}
        }
    }
    if cached.refresh_due {
        let _ = spawn_cli_update_refresh(base_url);
    }
    Ok(())
}
