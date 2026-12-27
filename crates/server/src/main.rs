use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use nerve_server::{AppState, db::Db, tls::Certificate};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "nerve-server", version, about = "Nerve chat server")]
struct Args {
    /// Address and port to listen on.
    #[arg(long, env = "NERVE_LISTEN", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,

    /// Directory holding nerve.db, uploaded files and what apps recognize this
    /// server by (identity.pem, which is secret). Back this up.
    #[arg(long, env = "NERVE_DATA_DIR", default_value = "data")]
    data_dir: PathBuf,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("NERVE_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();

    std::fs::create_dir_all(&args.data_dir)
        .with_context(|| format!("creating data dir {}", args.data_dir.display()))?;
    let db = Db::open(&args.data_dir.join("nerve.db"))?;
    let certificate = Certificate::of(&args.data_dir)?;
    let identity = certificate.identity().clone();

    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        addr = %listener.local_addr()?,
        data_dir = %args.data_dir.display(),
        %identity,
        "nerve-server listening"
    );

    if let Some(code) = nerve_server::owner_invite_if_needed(&db).await? {
        let invite = nerve_tls::invite_text(&code, Some(&identity));
        tracing::warn!(
            "no accounts yet: create the owner account with invite code {invite} \
             (single use; a new one is printed on each start until someone signs up)"
        );
    }

    let state = AppState::new(db).with_certificate(certificate);
    nerve_server::serve(listener, state, shutdown_signal()).await?;
    tracing::info!("shut down cleanly");
    Ok(())
}

/// Resolves on Ctrl-C, or SIGTERM on Unix (what systemd and `kill` send).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutdown requested, finishing in-flight requests");
}
