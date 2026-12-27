//! Pictures people chose for themselves. The app crops and shrinks them before
//! they come here; this only makes sure that it did.

use std::io::Cursor;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use image::{ImageFormat, ImageReader, Limits};
use nerve_proto::{AVATAR_MAX_BYTES, AVATAR_SIZE, ServerEvent, User, UserId};
use sha2::{Digest, Sha256};

use super::Error;
use crate::auth::CurrentUser;
use crate::hub::Audience;
use crate::{AppState, store};

/// The request's body, of at most [`AVATAR_MAX_BYTES`].
pub struct Picture(Bytes);

impl<S: Send + Sync> FromRequest<S> for Picture {
    type Rejection = Error;

    async fn from_request(req: Request, state: &S) -> Result<Self, Error> {
        let body = Bytes::from_request(req, state).await.map_err(|err| {
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                let most = AVATAR_MAX_BYTES / 1024;
                let text = format!("pictures can have at most {most} KB");
                Error::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", text)
            } else {
                Error::new(err.status(), "invalid_body", err.body_text())
            }
        })?;
        Ok(Self(body))
    }
}

/// PNG or JPEG, or nothing we want to pass on to everyone's app.
fn format(picture: &[u8]) -> Option<ImageFormat> {
    image::guess_format(picture)
        .ok()
        .filter(|f| matches!(f, ImageFormat::Png | ImageFormat::Jpeg))
}

/// Whether it's a whole picture of the right size.
fn is_fine(picture: &[u8]) -> bool {
    let Some(format) = format(picture) else {
        return false;
    };
    let mut reader = ImageReader::with_format(Cursor::new(picture), format);
    let mut limits = Limits::default();
    // Few bytes can claim to be a huge picture.
    limits.max_image_width = Some(AVATAR_SIZE);
    limits.max_image_height = Some(AVATAR_SIZE);
    limits.max_alloc = Some(4 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .is_ok_and(|p| (p.width(), p.height()) == (AVATAR_SIZE, AVATAR_SIZE))
}

pub(crate) fn name_of(picture: &[u8]) -> String {
    let hash = Sha256::digest(picture);
    hash[..16].iter().map(|b| format!("{b:02x}")).collect()
}

pub async fn set(
    state: State<AppState>,
    me: CurrentUser,
    Picture(picture): Picture,
) -> Result<Json<User>, Error> {
    let checked = tokio::task::spawn_blocking(move || is_fine(&picture).then_some(picture));
    let picture = checked.await.map_err(anyhow::Error::from)?.ok_or_else(|| {
        Error::bad_request(
            "invalid_avatar",
            format!("this isn't a PNG or JPEG picture of {AVATAR_SIZE}×{AVATAR_SIZE}"),
        )
    })?;
    change(state, me, Some(picture)).await
}

pub async fn remove(state: State<AppState>, me: CurrentUser) -> Result<Json<User>, Error> {
    change(state, me, None).await
}

async fn change(
    State(state): State<AppState>,
    me: CurrentUser,
    picture: Option<Bytes>,
) -> Result<Json<User>, Error> {
    let id = me.user.id;
    let user = state
        .db
        .call(move |c| {
            let picture = picture.as_deref().map(|p| (name_of(p), p));
            store::set_avatar(c, id, picture.as_ref().map(|(name, p)| (name.as_str(), *p)))
        })
        .await?
        .ok_or_else(|| Error::not_found("no such user"))?;
    let event = ServerEvent::UserUpdated { user: user.clone() };
    state.hub.publish(&event, Audience::All);
    Ok(Json(user))
}

/// `name` is [`User::avatar`]: another picture has another address, so apps
/// can keep this one for good.
pub async fn get(
    State(state): State<AppState>,
    _me: CurrentUser,
    Path((id, name)): Path<(UserId, String)>,
) -> Result<impl IntoResponse, Error> {
    let picture = state
        .db
        .call(move |c| store::avatar(c, id, &name))
        .await?
        .ok_or_else(|| Error::not_found("no such picture"))?;
    let kind = format(&picture).map_or("application/octet-stream", |f| f.to_mime_type());
    let headers = [
        (header::CONTENT_TYPE, kind),
        (
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, picture))
}
