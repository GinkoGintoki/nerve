//! HTTP API routes under `/api`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use nerve_proto::{PROTOCOL_VERSION, ServerInfo};

use crate::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(health))
        .route("/info", get(info))
        .fallback(not_found)
}

async fn health() -> &'static str {
    "ok"
}

async fn info(State(state): State<AppState>) -> Result<Json<ServerInfo>, Error> {
    let name = state
        .db
        .setting("server_name")
        .await?
        .unwrap_or_else(|| "Nerve".into());
    Ok(Json(ServerInfo {
        name,
        version: env!("CARGO_PKG_VERSION").into(),
        protocol: PROTOCOL_VERSION,
    }))
}

async fn not_found() -> Error {
    Error::new(StatusCode::NOT_FOUND, "not_found", "no such endpoint")
}

/// An API error, rendered as [`nerve_proto::ApiError`] JSON.
#[derive(Debug)]
pub struct Error {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl Error {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

/// Unexpected failures: logged in full, reported to the client without internals.
impl From<anyhow::Error> for Error {
    fn from(err: anyhow::Error) -> Self {
        tracing::error!("internal error: {err:#}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal server error",
        )
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let body = nerve_proto::ApiError {
            code: self.code.into(),
            message: self.message,
        };
        (self.status, Json(body)).into_response()
    }
}
