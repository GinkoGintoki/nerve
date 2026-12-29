//! Nerve server: HTTP API, live events and the voice relay, all in one process
//! backed by one SQLite file. Voice uses UDP on the same port number as HTTPS.

pub mod api;
pub mod auth;
pub mod characters;
pub mod db;
pub mod gateway;
pub mod hub;
mod pace;
pub mod pictures;
pub mod store;
pub mod tls;
pub mod updates;
pub mod voice;

use std::future::Future;
use std::sync::Arc;

use axum::Router;
use tokio::net::TcpListener;

/// Shared state handed to every request handler. Cheap to clone.
#[derive(Clone)]
pub struct AppState {
    pub db: db::Db,
    /// Without one, nothing is encrypted: only for tests on one computer.
    pub certificate: Option<Arc<tls::Certificate>>,
    pub hub: Arc<hub::Hub>,
    pub voice: Arc<voice::Voice>,
    pub login_throttle: Arc<auth::LoginThrottle>,
    pub updates: Arc<updates::Updates>,
    pub pictures: Arc<pictures::Pictures>,
}

impl AppState {
    pub fn new(db: db::Db) -> Self {
        let hub: Arc<hub::Hub> = Arc::default();
        Self {
            db,
            certificate: None,
            voice: Arc::new(voice::Voice::new(hub.clone())),
            hub,
            login_throttle: Arc::default(),
            updates: Arc::new(updates::Updates::none()),
            pictures: Arc::new(pictures::Pictures::none()),
        }
    }

    pub fn with_updates(mut self, updates: updates::Updates) -> Self {
        self.updates = Arc::new(updates);
        self
    }

    /// Where pictures in messages are kept.
    pub fn with_pictures(mut self, pictures: pictures::Pictures) -> Self {
        self.pictures = Arc::new(pictures);
        self
    }

    pub async fn server_name(&self) -> anyhow::Result<String> {
        Ok(self
            .db
            .setting("server_name")
            .await?
            .unwrap_or_else(|| "Nerve".into()))
    }

    /// Encrypt connections, and be recognized by this certificate.
    pub fn with_certificate(mut self, certificate: tls::Certificate) -> Self {
        self.certificate = Some(Arc::new(certificate));
        self
    }
}

pub fn router(state: AppState) -> Router {
    Router::new().nest("/api", api::routes()).with_state(state)
}

/// While the server has no accounts, mint a fresh single-use invite for the
/// owner and return its code. Returns `None` once anyone has signed up.
pub async fn owner_invite_if_needed(db: &db::Db) -> anyhow::Result<Option<String>> {
    db.call(|c| {
        if store::user_count(c)? > 0 {
            return Ok(None);
        }
        let code = auth::new_invite_code();
        store::reset_owner_invite(c, &code)?;
        Ok(Some(code))
    })
    .await
}

/// Serve until `shutdown` resolves, then finish in-flight requests and return.
/// Voice packets are served on the UDP port with the listener's number.
pub async fn serve(
    listener: TcpListener,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let addr = listener.local_addr()?;
    state.voice.start(addr).map_err(|err| {
        std::io::Error::new(err.kind(), format!("binding UDP {addr} for voice: {err}"))
    })?;
    let Some(certificate) = state.certificate.clone() else {
        return axum::serve(listener, router(state))
            .with_graceful_shutdown(shutdown)
            .await;
    };
    let listener = tls::Encrypted::new(listener, &certificate)?;
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}
