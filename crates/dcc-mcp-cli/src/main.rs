use dcc_mcp_cli::presentation::cancellation::until_interrupt;
use dcc_mcp_cli::presentation::cli;
use dcc_mcp_cli::presentation::output::{ErrorEnvelope, ExitCode, OutputWriter};

#[tokio::main]
async fn main() {
    // Drop the command future before exiting so active calls report an
    // unverified result and release their resources (ADR 018).
    let result = until_interrupt(run_command(), tokio::signal::ctrl_c()).await;
    let Some(result) = result else {
        let writer = OutputWriter::new(dcc_mcp_cli::presentation::output::OutputFormat::Human);
        let envelope = ErrorEnvelope::new(
            "CANCELLED",
            "operation cancelled by signal (SIGINT)",
            ExitCode::Cancelled,
        );
        let _ = writer.write_error(&envelope);
        std::process::exit(ExitCode::Cancelled.as_i32());
    };

    match result {
        Ok(code) => std::process::exit(code.as_i32()),
        Err(e) => {
            // Error already handled in run_with_args; fallback for uncaught errors.
            let writer = OutputWriter::new(dcc_mcp_cli::presentation::output::OutputFormat::Human);
            let envelope =
                ErrorEnvelope::new("INTERNAL_ERROR", format!("{e:#}"), ExitCode::GeneralError);
            let _ = writer.write_error(&envelope);
            std::process::exit(ExitCode::GeneralError.as_i32());
        }
    }
}

async fn run_command() -> anyhow::Result<ExitCode> {
    // Read-only inspection precedes staged updates or background maintenance.
    if let Some(code) = dcc_mcp_cli::presentation::read_only::run().await? {
        return Ok(code);
    }
    cli::run().await?;
    Ok(ExitCode::Success)
}
