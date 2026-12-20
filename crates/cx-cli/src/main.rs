mod bridge;
mod config_cmd;
mod tui;
mod update;

use anyhow::Context;
use clap::{Parser, Subcommand};
use cx_core::config::Config;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "cx",
    version,
    about = "cx Local Code Context Engine CLI & MCP Bridge"
)]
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
    /// Live TUI dashboard polling `cxd` every 1s (press `q` or `Esc` to exit).
    #[command(alias = "watch")]
    Top {
        /// Polling interval in milliseconds.
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// Render a single snapshot to stdout and exit.
        #[arg(long)]
        once: bool,
    },
    /// Request graceful shutdown of the running `cxd` daemon.
    Shutdown,
    /// Upgrade cx and cxd together from the latest stable GitHub release.
    Update {
        /// Report available updates without downloading binaries or changing files.
        #[arg(long)]
        check: bool,
    },
    /// Allow workspace roots (default: current directory); applies live to a running `cxd`.
    Add { paths: Vec<PathBuf> },
    /// Remove workspace roots (default: current directory); applies live to a running `cxd`.
    #[command(alias = "rm")]
    Remove { paths: Vec<PathBuf> },
    /// List allowed workspace roots (`!` marks paths that no longer exist).
    #[command(alias = "ls")]
    List,
    /// Read or change configuration values; changes apply live to a running `cxd`.
    Config {
        #[command(subcommand)]
        action: config_cmd::ConfigCommand,
    },
    /// Make the running `cxd` re-read its config file now.
    Reload,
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
    let target = config_cmd::Target {
        config_path: Config::resolve_path(cli.config.as_deref()),
        socket_override: cli.socket.as_deref(),
    };
    // Config-editing commands must work even when the current file is invalid.
    let command = match cli.command {
        Commands::Add { paths } => return config_cmd::add(&target, &paths).await,
        Commands::Remove { paths } => return config_cmd::remove(&target, &paths).await,
        Commands::List => return config_cmd::list(&target),
        Commands::Config { action } => {
            return config_cmd::run(&target, action)
                .await
                .context("Check `cx config path` and `cx config show` for valid keys and values")
        }
        other => other,
    };

    let mut cfg = Config::load(cli.config.as_deref())
        .context("Check the YAML file reported by `cx config path`")?;
    if let Some(sock) = &cli.socket {
        cfg.daemon.socket = sock.display().to_string();
    }

    match command {
        Commands::Add { .. }
        | Commands::Remove { .. }
        | Commands::List
        | Commands::Config { .. } => {
            unreachable!("config-editing commands return early")
        }
        Commands::Reload => {
            config_cmd::reload_daemon(&cfg.resolved_socket_path(), None).await;
        }
        Commands::Update { check } => {
            update::run(check, &cfg.resolved_socket_path()).await?;
        }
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
            let val = bridge::send_control_rpc(&sock, "cx/status").await.context(
                "Connect an MCP client with `cx mcp` to start cxd, then retry `cx status`",
            )?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::Top { interval_ms, once } => {
            let sock = cfg.resolved_socket_path();
            tui::run_top(&sock, interval_ms.max(200), once).await?;
        }
        Commands::Shutdown => {
            let sock = cfg.resolved_socket_path();
            let val = bridge::send_control_rpc(&sock, "cx/shutdown")
                .await
                .context("Check `cx status` and the selected socket; cxd may already be stopped")?;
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
            // The standard Git rules need no configuration. Keep the legacy
            // extra file optional rather than advertising it in new configs.
            let mut template = serde_yaml::to_value(Config::default())?;
            if let Some(index) = template["index"].as_mapping_mut() {
                index.remove("extra_ignore_file");
            }
            let yaml = serde_yaml::to_string(&template)?;
            std::fs::write(&target, yaml)?;
            println!("Wrote default config to {}", target.display());
        }
    }

    Ok(())
}
