use clap::{Parser, Subcommand};
use ratls::common::logging::{self, LogLevel};
#[path = "ratls/client.rs"]
mod client;
#[path = "ratls/server.rs"]
mod server;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "HTTP reverse proxy with TLS and online GTA attestation"
)]
struct Cli {
    /// Override the YAML log level. Logs go to stderr, never payload stdout.
    #[arg(long, global = true)]
    log_level: Option<LogLevel>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Run the HTTP/HTTPS ingress service with one reusable RATLS connection.
    ClientServe {
        #[arg(long, default_value = "/etc/ratls/client.yaml")]
        config: PathBuf,
        #[arg(long, visible_alias = "policy-ids", value_delimiter = ',')]
        policyids: Vec<String>,
        #[arg(long = "ref_value_id", visible_alias = "ref-value-id")]
        ref_value_id: Option<String>,
    },
    Serve {
        /// Server settings, including listening address and port.
        #[arg(long, default_value = "/etc/ratls/server.yaml")]
        config: PathBuf,
    },
}
#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let command = match &cli.command {
        Command::ClientServe { .. } => "client-serve",
        Command::Serve { .. } => "serve",
    };
    let result = match cli.command {
        Command::ClientServe {
            config,
            policyids,
            ref_value_id,
        } => {
            client::serve(
                &config,
                ratls::core::client::AttestationOptions {
                    policy_ids: policyids,
                    ref_value_id,
                },
                cli.log_level,
            )
            .await
        }
        Command::Serve { config } => server::run(&config, cli.log_level).await,
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // Config loading can fail before a command initializes its logger.
            let _ = logging::init(cli.log_level.unwrap_or_default());
            tracing::error!(command, category = %logging::error_category(&error), reason = %logging::error_summary(&error), "command failed");
            std::process::ExitCode::FAILURE
        }
    }
}
