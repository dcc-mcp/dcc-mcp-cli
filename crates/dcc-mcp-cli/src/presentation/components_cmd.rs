use anyhow::Context;
use clap::Subcommand;
use serde_json::Value;
use std::path::PathBuf;

use crate::application::components::ComponentService;

#[derive(Debug, Subcommand)]
pub(crate) enum ComponentsAction {
    /// Install an externally qualified local package with exact byte admission.
    InstallVerified(Box<VerifiedInstallArgs>),
    /// Inspect one installed companion executable without downloading anything.
    /// Buddy status also recognizes a local Agent Buddy v2 runtime.
    Status {
        #[arg(value_parser = ["dcc-cua", "dcc-buddy"])]
        component: String,
    },
    /// Check the installed version against the official component release.
    CheckUpdate {
        #[arg(value_parser = ["dcc-cua", "dcc-buddy"])]
        component: String,
    },
    /// Install or reconcile one companion executable from its official manifest.
    Ensure {
        #[arg(value_parser = ["dcc-cua", "dcc-buddy"])]
        component: String,
        /// Install an exact stable release instead of the latest release.
        #[arg(long)]
        version: Option<String>,
        /// Confirm the filesystem mutation. This command never prompts.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, clap::Args)]
pub(crate) struct VerifiedInstallArgs {
    #[arg(value_parser = ["dcc-cua", "dcc-buddy"])]
    component: String,
    #[arg(long)]
    target_core_cli: PathBuf,
    #[arg(long)]
    expected_core_cli_sha256: String,
    #[arg(long)]
    manifest: PathBuf,
    #[arg(long)]
    manifest_sha256: String,
    #[arg(long)]
    previous_manifest: PathBuf,
    #[arg(long)]
    previous_manifest_sha256: String,
    #[arg(long)]
    source_root: PathBuf,
    #[arg(long)]
    version: String,
    #[arg(long)]
    expected_current_sha256: String,
    #[arg(long)]
    expected_new_sha256: String,
    /// Confirm the filesystem mutation. This command never prompts.
    #[arg(long)]
    yes: bool,
}

fn run_verified(args: VerifiedInstallArgs) -> anyhow::Result<Value> {
    if !args.yes {
        anyhow::bail!("components install-verified requires explicit --yes consent");
    }
    crate::application::components::verified_local::install(
        crate::application::components::verified_local::VerifiedInstallRequest {
            component: args.component,
            target_core_cli: args.target_core_cli,
            expected_core_cli_sha256: args.expected_core_cli_sha256,
            manifest: args.manifest,
            manifest_sha256: args.manifest_sha256,
            previous_manifest: args.previous_manifest,
            previous_manifest_sha256: args.previous_manifest_sha256,
            source_root: args.source_root,
            version: args.version,
            expected_current_sha256: args.expected_current_sha256,
            expected_new_sha256: args.expected_new_sha256,
        },
    )
}

pub(crate) async fn run(action: ComponentsAction) -> anyhow::Result<Value> {
    match action {
        ComponentsAction::InstallVerified(args) => run_verified(*args),
        ComponentsAction::Status { component } => ComponentService::for_current_process(&component)
            .context("failed to initialize component installer")?
            .status(),
        ComponentsAction::CheckUpdate { component } => {
            ComponentService::for_current_process(&component)
                .context("failed to initialize component version check")?
                .check_update()
                .await
        }
        ComponentsAction::Ensure {
            component,
            version,
            yes,
        } => {
            if !yes {
                anyhow::bail!("components ensure requires explicit --yes consent");
            }
            ComponentService::for_current_process(&component)
                .context("failed to initialize component installer")?
                .ensure(version.as_deref())
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(subcommand)]
        action: ComponentsAction,
    }

    #[test]
    fn parses_status_and_ensure_for_dcc_cua_and_dcc_buddy() {
        for component in ["dcc-cua", "dcc-buddy"] {
            let status = TestCli::try_parse_from(["components", "status", component]).unwrap();
            assert!(matches!(
                status.action,
                ComponentsAction::Status { component: ref c } if c == component
            ));

            let ensure = TestCli::try_parse_from([
                "components",
                "ensure",
                component,
                "--version",
                "0.2.0",
                "--yes",
            ])
            .unwrap();
            assert!(matches!(
                ensure.action,
                ComponentsAction::Ensure {
                    component: ref c,
                    version: Some(ref v),
                    yes: true,
                } if c == component && v == "0.2.0"
            ));
        }

        assert!(TestCli::try_parse_from(["components", "status", "unknown"]).is_err());
        assert!(TestCli::try_parse_from(["components", "ensure", "unknown", "--yes"]).is_err());
    }

    #[tokio::test]
    async fn ensure_requires_yes_for_both_components() {
        for component in ["dcc-cua", "dcc-buddy"] {
            let err = run(ComponentsAction::Ensure {
                component: component.to_string(),
                version: None,
                yes: false,
            })
            .await
            .unwrap_err();
            assert!(err.to_string().contains("--yes"));
        }
    }
}
