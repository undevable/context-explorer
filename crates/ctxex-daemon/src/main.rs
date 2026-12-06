use clap::Parser;
use ctxex_core::config::Config;
use ctxex_daemon::server::run_daemon;
use ctxex_engine::scheduler::EngineService;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Debug, Parser)]
#[command(name = "cxd", about = "cx Local Code Context Engine Daemon")]
struct Args {
    /// Path to YAML configuration file.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Override Unix domain socket path.
    #[arg(long)]
    socket: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .json()
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    let mut cfg = Config::load(args.config.as_deref())?;
    if let Some(sock) = args.socket {
        cfg.daemon.socket = sock.display().to_string();
    }

    let socket_path = cfg.resolved_socket_path();
    let service = Arc::new(EngineService::new(cfg));
    let shutdown = Arc::new(Notify::new());

    let sd_sig = Arc::clone(&shutdown);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        sd_sig.notify_waiters();
    });

    run_daemon(service, socket_path, shutdown).await
}
