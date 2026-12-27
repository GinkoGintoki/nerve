//! HTTP API routes under `/api`, plus the shared error type and extractors.

mod accounts;
pub(crate) mod avatars;
mod chat;
mod validate;

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use nerve_proto::{AVATAR_MAX_BYTES, PROTOCOL_VERSION, ServerInfo};
use serde::de::DeserializeOwned;

use crate::{AppState, gateway, updates};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(health))
        .route("/info", get(info))
        .route("/gateway", get(gateway::upgrade))
        .route("/auth/register", post(accounts::register))
        .route("/auth/login", post(accounts::login))
        .route("/auth/logout", post(accounts::logout))
        .route(
            "/invites",
            get(accounts::list_invites).post(accounts::create_invite),
        )
        .route(
            "/invites/{code}",
            get(accounts::preview_invite).delete(accounts::delete_invite),
        )
        .route("/users", get(accounts::list_users))
        .route("/users/me", get(accounts::me).patch(accounts::update_me))
        .route(
            "/users/me/avatar",
            put(avatars::set)
                .delete(avatars::remove)
                .layer(DefaultBodyLimit::max(AVATAR_MAX_BYTES)),
        )
        .route("/users/{id}", patch(accounts::update_user))
        .route("/users/{id}/avatar/{name}", get(avatars::get))
        .route(
            "/channels",
            get(chat::list_channels).post(chat::create_channel),
        )
        .route(
            "/channels/{id}",
            patch(chat::update_channel).delete(chat::delete_channel),
        )
        .route(
            "/channels/{id}/messages",
            get(chat::list_messages).post(chat::create_message),
        )
        .route(
            "/messages/{id}",
            patch(chat::edit_message).delete(chat::delete_message),
        )
        .route("/updates/latest", get(updates::latest))
        .route("/updates/{version}/{platform}", get(updates::file))
        .fallback(not_found)
}

async fn health() -> &'static str {
    "ok"
}

async fn info(State(state): State<AppState>) -> Result<Json<ServerInfo>, Error> {
    Ok(Json(ServerInfo {
        name: state.server_name().await?,
        version: nerve_update::VERSION.into(),
        protocol: PROTOCOL_VERSION,
        identity: state.certificate.map(|c| c.identity().to_string()),
    }))
}

async fn not_found() -> Error {
    Error::not_found("no such endpoint")
}

// ---------------------------------------------------------------------------
// Errors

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

    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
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

// ---------------------------------------------------------------------------
// Extractors that report bad input as `ApiError` JSON instead of plain text.

/// A JSON request body.
pub struct Body<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = Error;

    async fn from_request(req: Request, state: &S) -> Result<Self, Error> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(value)| Body(value))
            .map_err(|rejection: JsonRejection| {
                Error::new(rejection.status(), "invalid_body", rejection.body_text())
            })
    }
}

/// A numeric ID from the URL path.
pub struct Id(pub i64);

impl<S: Send + Sync> FromRequestParts<S> for Id {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Error> {
        Path::<i64>::from_request_parts(parts, state)
            .await
            .map(|Path(id)| Id(id))
            .map_err(|_: PathRejection| Error::bad_request("invalid_id", "IDs are integers"))
    }
}
