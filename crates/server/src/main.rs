use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use nerve_server::pictures::{self, Pictures};
use nerve_server::updates::{self, GitHub, Updates};
use nerve_server::{AppState, characters, db::Db, store, tls::Certificate};
use nerve_update::PublicKey;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "nerve-server", version = nerve_update::VERSION, about = "Nerve chat server")]
struct Args {
    /// Address and port to listen on.
    #[arg(long, env = "NERVE_LISTEN", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,

    /// Directory holding nerve.db, the pictures people send (its folder
    /// "pictures") and what apps recognize this server by (identity.pem, which
    /// is secret). Back this up. Pictures in its folder "characters" are given
    /// to people who haven't chosen their own.
    #[arg(long, env = "NERVE_DATA_DIR", default_value = "data")]
    data_dir: PathBuf,

    /// Where on GitHub the server looks for new versions of the app, to hand
    /// them out. Nowhere if this is empty.
    #[arg(long, env = "NERVE_GITHUB_REPO", default_value = "GinkoGintoki/nerve")]
    github_repo: String,

    /// Only for a private repository: a fine-grained token that may read its
    /// contents.
    #[arg(long, env = "NERVE_GITHUB_TOKEN", hide_env_values = true)]
    github_token: Option<String>,

    /// How much of the connection new versions of the app may take while they
    /// go out, for everyone together, in Mbit/s.
    #[arg(long, env = "NERVE_UPDATE_MBIT", default_value_t = updates::DEFAULT_MBIT)]
    update_mbit: u32,

    /// How much room the pictures that people send may take, in GB. When it's
    /// used up, nobody can send more until some are deleted.
    #[arg(long, env = "NERVE_PICTURES_GB", default_value_t = pictures::DEFAULT_GB)]
    pictures_gb: u32,

    /// How much of the connection pictures may take while somebody shares a
    /// screen, for everyone together, in Mbit/s. Otherwise as much as there is.
    #[arg(long, env = "NERVE_PICTURE_MBIT", default_value_t = pictures::DEFAULT_MBIT)]
    picture_mbit: u32,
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
    let characters = characters::of(&args.data_dir.join("characters"));
    if !characters.is_empty() {
        tracing::info!(
            pictures = characters.len(),
            "this server has its own characters"
        );
        db.call(move |c| store::set_characters(c, &characters))
            .await?;
    }
    let certificate = Certificate::of(&args.data_dir)?;
    let identity = certificate.identity().clone();

    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!(
        version = nerve_update::VERSION,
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

    let folder = args.data_dir.join("updates");
    let updates = Updates::of(folder, PublicKey::of_releases(), args.update_mbit);
    let pictures = Pictures::of(
        args.data_dir.join("pictures"),
        u64::from(args.pictures_gb) * 1_000_000_000,
        args.picture_mbit,
    );
    let state = AppState::new(db)
        .with_certificate(certificate)
        .with_updates(updates)
        .with_pictures(pictures);
    tokio::spawn(pictures::keep_tidy(state.clone()));
    let github = (!args.github_repo.trim().is_empty())
        .then(|| GitHub::new(&args.github_repo, args.github_token.as_deref()));
    if github.is_none() {
        tracing::info!("NERVE_GITHUB_REPO is empty: not looking for new versions on GitHub");
    }
    tokio::spawn(updates::keep_checking(state.clone(), github));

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
