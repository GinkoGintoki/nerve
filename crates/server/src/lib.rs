//! Nerve server: HTTP API, live events and (later) the voice/video relay,
//! all in one process backed by one SQLite file.

pub mod api;
pub mod db;

use std::future::Future;

use axum::Router;
use tokio::net::TcpListener;

/// Shared state handed to every request handler. Cheap to clone.
#[derive(Clone)]
pub struct AppState {
    pub db: db::Db,
}

pub fn router(state: AppState) -> Router {
    Router::new().nest("/api", api::routes()).with_state(state)
}

/// Serve until `shutdown` resolves, then finish in-flight requests and return.
pub async fn serve(
    listener: TcpListener,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}
