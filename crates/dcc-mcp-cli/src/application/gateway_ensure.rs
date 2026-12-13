//! Gateway health check and auto-launch helpers.
//!
//! Ported from `dcc-mcp-sidecar`'s `gateway_daemon::launcher` and simplified:
//! - No version takeover (CLI is not a DCC adapter).
//! - No FileRegistry dependency.
//! - No adapter_version / adapter_dcc fields.
//!
//! Shared primitives (health check, launch lock, spawn, pidfile, process
//! utilities) live in `dcc-mcp-gateway-ensure`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use agent_buddy_client::BuddyClient;
use anyhow::Context;
use dcc_mcp_gateway_ensure as ensure;
use serde::Serialize;

use super::{buddy, gateway_discovery};

/// Idle-timeout default used when this CLI auto-launches a gateway on the
/// caller's behalf (`gateway ensure`, endpoint auto-ensure).
///
/// Re-exported from the sidecar so the CLI, the Rust sidecar launcher and the
/// Python guardian all share one auto-ensure constant rather than three
/// copies of the literal `300`.
pub const AUTO_ENSURE_IDLE_TIMEOUT_SECS: u64 =
    dcc_mcp_sidecar::gateway_daemon::AUTO_ENSURE_GATEWAY_IDLE_TIMEOUT_SECS;

/// Idle-timeout default for the gateway this CLI auto-launches for a single
/// endpoint.
///
/// Intentionally 30 s rather than [`AUTO_ENSURE_IDLE_TIMEOUT_SECS`]'s 300 s:
/// this entry point has always used 30 s, and raising it would be a
/// behaviour change (the gateway would hold its port ten times longer after
/// the last backend leaves). Kept as a named constant so the value has one
/// source, but the number itself is unchanged.
pub const CLI_AUTO_ENSURE_IDLE_TIMEOUT_SECS: u64 =
    dcc_mcp_gateway::gateway::idle_timeout::CLI_AUTO_ENSURE_DEFAULT;

/// Outcome of an `ensure_gateway_running` call.
#[derive(Debug, Clone, Serialize)]
pub struct EnsureResult {
    pub host: String,
    pub port: u16,
    pub already_running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub registry_dir: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pidfile: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_binary: Option<PathBuf>,
    pub cli_version: String,
}

/// Parameters for `ensure_gateway_running`.
#[derive(Debug, Clone)]
pub struct EnsureGatewayArgs {
    pub host: String,
    pub port: u16,
    pub name: Option<String>,
    pub registry_dir: PathBuf,
    pub remote_host: String,
    pub remote_port: u16,
    pub gateway_idle_timeout_secs: u64,
    pub gateway_bin: Option<PathBuf>,
    pub wait_timeout_secs: u64,
    /// Optional path for the PID file written after a successful start.
    pub pidfile: Option<PathBuf>,
}

/// Ensure the gateway is reachable at `host:port`, launching it once if needed.
pub async fn ensure_gateway_running(args: &EnsureGatewayArgs) -> anyhow::Result<EnsureResult> {
    ensure_gateway_running_with_buddy(args, &buddy::global_client()).await
}

pub(crate) async fn ensure_gateway_running_with_buddy(
    args: &EnsureGatewayArgs,
    buddy: &BuddyClient,
) -> anyhow::Result<EnsureResult> {
    if args.port == 0 {
        anyhow::bail!("gateway port must be non-zero");
    }

    if ensure::gateway_health_ok(&args.host, args.port).await {
        buddy::emit_gateway_healthy(buddy, &args.host, args.port, true);
        return Ok(ensure_result(
            args,
            true,
            ensure::read_pid_from_pidfile(args.pidfile.as_deref()),
            args.gateway_bin.clone(),
        ));
    }

    buddy::emit_gateway_connecting(buddy, &args.host, args.port);
    let result = ensure_gateway_running_inner(args, buddy).await;
    if let Err(err) = &result
        && buddy.is_connected()
    {
        buddy::emit_gateway_failed(buddy, &args.host, args.port, &err.to_string());
    }
    result
}

async fn ensure_gateway_running_inner(
    args: &EnsureGatewayArgs,
    buddy: &BuddyClient,
) -> anyhow::Result<EnsureResult> {
    std::fs::create_dir_all(&args.registry_dir)
        .with_context(|| format!("creating registry dir {}", args.registry_dir.display()))?;
    let lock_path = args.registry_dir.join("gateway-launch.lock");
    let started = Instant::now();
    match ensure::acquire_launch_lock(&lock_path) {
        Ok(_lock) => {
            // Double-check after acquiring the lock (race protection).
            if ensure::gateway_health_ok(&args.host, args.port).await {
                buddy::emit_gateway_healthy(buddy, &args.host, args.port, true);
                return Ok(ensure_result(
                    args,
                    true,
                    ensure::read_pid_from_pidfile(args.pidfile.as_deref()),
                    args.gateway_bin.clone(),
                ));
            }

            let exe = resolve_gateway_bin(args).await?;
            let cmd_args = ensure::gateway_command_args(
                &args.host,
                args.port,
                args.name.as_deref(),
                &args.remote_host,
                args.remote_port,
                args.gateway_idle_timeout_secs,
            );
            let context = ensure::GatewayLaunchContext::gateway(
                &args.host,
                args.port,
                &args.remote_host,
                args.remote_port,
                args.gateway_idle_timeout_secs,
            );
            let launch = ensure::spawn_detached_gateway_with_context(
                &exe,
                &cmd_args,
                &args.registry_dir,
                context,
            )?;

            ensure::wait_gateway_ready_with_diagnostics(
                &args.host,
                args.port,
                Duration::from_secs(ensure::resolve_ensure_timeout_secs(args.wait_timeout_secs)),
                ensure::GatewayReadyDiagnostics {
                    registry_dir: Some(&args.registry_dir),
                    launch_lock: Some(&lock_path),
                    launch: Some(&launch),
                    started: Some(started),
                    gateway_idle_timeout_secs: Some(args.gateway_idle_timeout_secs),
                    remote_host: Some(&args.remote_host),
                    remote_port: Some(args.remote_port),
                },
            )
            .await?;

            // Release lock after gateway is confirmed ready.
            drop(_lock);

            // Write PID file so stop/status commands can find the process.
            if let Some(ref pidfile) = args.pidfile {
                ensure::write_pidfile(pidfile, launch.pid)?;
            }

            buddy::emit_gateway_healthy(buddy, &args.host, args.port, false);
            Ok(ensure_result(args, false, Some(launch.pid), Some(exe)))
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another process holds the launch lock — wait for its winner to
            // finish and check whether the gateway becomes healthy (mirrors
            // Python `_wait_gateway_ready` on lock-loser path).
            let timeout =
                Duration::from_secs(ensure::resolve_ensure_timeout_secs(args.wait_timeout_secs));
            ensure::wait_gateway_ready_with_diagnostics(
                &args.host,
                args.port,
                timeout,
                ensure::GatewayReadyDiagnostics {
                    registry_dir: Some(&args.registry_dir),
                    launch_lock: Some(&lock_path),
                    launch: None,
                    started: Some(started),
                    gateway_idle_timeout_secs: Some(args.gateway_idle_timeout_secs),
                    remote_host: Some(&args.remote_host),
                    remote_port: Some(args.remote_port),
                },
            )
            .await?;
            buddy::emit_gateway_healthy(buddy, &args.host, args.port, true);
            Ok(ensure_result(
                args,
                true,
                ensure::read_pid_from_pidfile(args.pidfile.as_deref()),
                args.gateway_bin.clone(),
            ))
        }
        Err(err) => {
            Err(err).with_context(|| format!("creating launch lock {}", lock_path.display()))?
        }
    }
}

fn ensure_result(
    args: &EnsureGatewayArgs,
    already_running: bool,
    pid: Option<u32>,
    launch_binary: Option<PathBuf>,
) -> EnsureResult {
    EnsureResult {
        host: args.host.clone(),
        port: args.port,
        already_running,
        pid,
        registry_dir: args.registry_dir.clone(),
        pidfile: args.pidfile.clone(),
        launch_binary,
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

// ── Binary resolution (CLI-specific: uses gateway_discovery) ────────────────

async fn resolve_gateway_bin(args: &EnsureGatewayArgs) -> anyhow::Result<PathBuf> {
    gateway_discovery::resolve_gateway_bin(args.gateway_bin.as_ref()).await
}

// ── Re-exports for convenience ──────────────────────────────────────────────

pub use ensure::{
    default_registry_dir, gateway_health_ok, is_process_alive, read_pid_from_pidfile,
    remove_pidfile, stop_process,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gateway_command_args_minimal() {
        let argv: Vec<String> =
            ensure::gateway_command_args("127.0.0.1", 9765, None, "0.0.0.0", 59765, 30)
                .into_iter()
                .map(|s| s.to_string_lossy().to_string())
                .collect();
        assert!(argv[0] == "gateway");
        assert!(argv.contains(&"--port".to_string()));
        assert!(argv.contains(&"9765".to_string()));
    }

    #[test]
    fn test_default_registry_dir_is_not_empty() {
        let dir = default_registry_dir().unwrap();
        assert!(!dir.as_os_str().is_empty());
        assert!(dir.is_absolute());
    }

    #[tokio::test]
    async fn ensure_gateway_emits_connecting_and_idle_or_failed_to_buddy() {
        use agent_buddy_protocol::{BuddyEvent, BuddyStatus};
        use axum::{Json, Router, routing::get};
        use serde_json::json;

        let app = Router::new().route("/health", get(|| async { Json(json!({"ok": true})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let reg = tempfile::tempdir().unwrap();
        let (buddy, frames) = buddy::test_support::recording_client();
        let args = EnsureGatewayArgs {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            name: None,
            registry_dir: reg.path().to_path_buf(),
            remote_host: "127.0.0.1".to_string(),
            remote_port: 59765,
            gateway_idle_timeout_secs: 30,
            gateway_bin: None,
            wait_timeout_secs: 2,
            pidfile: None,
        };
        let res = ensure_gateway_running_with_buddy(&args, &buddy)
            .await
            .unwrap();
        assert!(res.already_running);

        let events = buddy::test_support::decode_events(&frames, 1);
        assert!(matches!(
            &events[0],
            BuddyEvent::Status {
                status: BuddyStatus::Idle,
                ..
            }
        ));

        // Now point at a closed port and a non-existent binary so launch fails -> Connecting + Failed
        server.abort();
        let dead_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let (buddy2, frames2) = buddy::test_support::recording_client();
        let fail_args = EnsureGatewayArgs {
            port: dead_port,
            gateway_bin: Some(reg.path().join("missing-gateway-bin")),
            ..args
        };
        assert!(
            ensure_gateway_running_with_buddy(&fail_args, &buddy2)
                .await
                .is_err()
        );
        let fail_events = buddy::test_support::decode_events(&frames2, 2);
        assert!(matches!(
            &fail_events[0],
            BuddyEvent::Status {
                status: BuddyStatus::Connecting,
                ..
            }
        ));
        assert!(matches!(
            &fail_events[1],
            BuddyEvent::Status {
                status: BuddyStatus::Failed,
                ..
            }
        ));
    }
}
