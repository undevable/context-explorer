mod bridge;

use clap::{Parser, Subcommand};
use ctxex_core::config::Config;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "cx", about = "cx Local Code Context Engine CLI & MCP Bridge")]
struct Cli {
    /// Path to YAML configuration file.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Override Unix domain socket path.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the stateless MCP stdio <-> Unix-socket bridge (invoked by Claude Code / Zed / dsh).
    Mcp {
        /// Client name sent in `cx/hello`.
        #[arg(long, default_value = "mcp-client")]
        client_name: String,

        /// Explicit path to `cxd` binary.
        #[arg(long)]
        daemon_bin: Option<PathBuf>,
    },
    /// Show status and metrics of the running `cxd` daemon.
    Status,
    /// Request graceful shutdown of the running `cxd` daemon.
    Shutdown,
    /// Write a default YAML configuration file to `~/.config/cx/config.yaml` (or `--output`).
    ConfigInit {
        #[arg(long)]
        output: Option<PathBuf>,
        /// Overwrite an existing configuration file.
        #[arg(long)]
        force: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let mut cfg = Config::load(cli.config.as_deref())?;
    if let Some(sock) = cli.socket {
        cfg.daemon.socket = sock.display().to_string();
    }

    match cli.command {
        Commands::Mcp {
            client_name,
            daemon_bin,
        } => {
            bridge::run_mcp_bridge(
                &cfg,
                cli.config.as_deref(),
                daemon_bin.as_deref(),
                client_name,
            )
            .await?;
        }
        Commands::Status => {
            let sock = cfg.resolved_socket_path();
            let val = bridge::send_control_rpc(&sock, "cx/status").await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::Shutdown => {
            let sock = cfg.resolved_socket_path();
            let val = bridge::send_control_rpc(&sock, "cx/shutdown").await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::ConfigInit { output, force } => {
            let target = output.unwrap_or_else(Config::default_config_path);
            if target.exists() && !force {
                anyhow::bail!(
                    "config file already exists at {} (pass --force to overwrite)",
                    target.display()
                );
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let yaml = serde_yaml::to_string(&Config::default())?;
            std::fs::write(&target, yaml)?;
            println!("Wrote default config to {}", target.display());
        }
    }

    Ok(())
}
