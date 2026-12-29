//! Pictures in messages: first each one is uploaded, then a message that names
//! them is sent (`chat.rs`). Until then only whoever uploaded it can get it.

use std::io::ErrorKind;

use anyhow::Context;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use nerve_proto::{
    PICTURE_MAX_BYTES, PICTURE_NAME_MAX, PICTURES_PER_MESSAGE, Picture, PictureFormat,
    SMALL_PICTURE_MAX_BYTES, SMALL_PICTURE_SIDE,
};
use serde::Deserialize;

use super::{Error, Upload};
use crate::auth::CurrentUser;
use crate::pictures::{self, Copy, Unusable};
use crate::{AppState, pace, store};

/// Enough for two messages at the same time.
const MOST_WAITING: usize = 2 * PICTURES_PER_MESSAGE;

#[derive(Deserialize)]
pub struct Named {
    #[serde(default)]
    name: String,
}

/// The file's name without folders and anything unprintable.
fn clean_name(raw: &str) -> String {
    let name = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(PICTURE_NAME_MAX)
        .collect();
    match name.trim() {
        "" => "picture".into(),
        name => name.into(),
    }
}

fn new_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn full() -> Error {
    Error::new(
        StatusCode::INSUFFICIENT_STORAGE,
        "storage_full",
        "this server has no room for more pictures; its owner can give it more",
    )
}

fn no_such_picture() -> Error {
    Error::not_found("no such picture")
}

async fn look(content: axum::body::Bytes) -> Result<(pictures::Look, axum::body::Bytes), Error> {
    let looked = tokio::task::spawn_blocking(move || (pictures::look(&content), content));
    let (look, content) = looked.await.map_err(anyhow::Error::from)?;
    let look = look.map_err(|why| match why {
        Unusable::NotAPicture => Error::bad_request(
            "invalid_picture",
            "this isn't a PNG, JPEG, WebP or GIF picture",
        ),
        Unusable::TooManyPixels => {
            Error::bad_request("picture_too_large", "this picture is too wide or too high")
        }
    })?;
    Ok((look, content))
}

/// Put it on the disk. If that fails, `undo` what the database says.
async fn keep(
    state: &AppState,
    id: &str,
    copy: Copy,
    content: axum::body::Bytes,
    undo: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<()> + Send + 'static,
) -> Result<(), Error> {
    let folder = state.pictures.folder().ok_or_else(no_such_picture)?;
    let path = pictures::file(folder, id, copy);
    let written = tokio::task::spawn_blocking(move || pictures::write(&path, &content));
    let Err(err) = written.await.map_err(anyhow::Error::from)? else {
        return Ok(());
    };
    state.db.call(move |c| undo(c)).await?;
    pictures::tidy_now(state).await;
    if err.kind() == ErrorKind::StorageFull {
        tracing::error!("the disk is full: {err}");
        return Err(full());
    }
    Err(anyhow::Error::from(err).context("keeping a picture").into())
}

/// `POST /api/pictures?name=…` with the file as the body.
pub async fn upload(
    State(state): State<AppState>,
    me: CurrentUser,
    Query(Named { name }): Query<Named>,
    Upload(content): Upload<PICTURE_MAX_BYTES>,
) -> Result<(StatusCode, Json<Picture>), Error> {
    if state.pictures.folder().is_none() {
        return Err(Error::not_found("this server takes no pictures"));
    }
    let (look, content) = look(content).await?;
    let picture = Picture {
        id: new_id(),
        name: clean_name(&name),
        format: look.format,
        size: content.len() as u64,
        width: look.width,
        height: look.height,
        moves: look.moves,
    };
    let (owner, room, row) = (me.user.id, state.pictures.room, picture.clone());
    let reserved = state
        .db
        .call(move |c| store::insert_picture(c, owner, &row, room, MOST_WAITING))
        .await?;
    match reserved {
        store::Reserved::Yes => {}
        store::Reserved::NoRoom => return Err(full()),
        store::Reserved::TooManyWaiting => {
            return Err(Error::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_pictures",
                "send the pictures you've already chosen first",
            ));
        }
    }
    let id = picture.id.clone();
    let undo = move |c: &_| store::delete_waiting_picture(c, &id, owner).map(drop);
    keep(&state, &picture.id, Copy::Whole, content, undo).await?;
    Ok((StatusCode::CREATED, Json(picture)))
}

/// `PUT /api/pictures/{id}/small`: a smaller copy for the chat, which spares
/// the server's connection. The app makes it, before it sends the message.
pub async fn upload_small(
    State(state): State<AppState>,
    me: CurrentUser,
    Path(id): Path<String>,
    Upload(content): Upload<SMALL_PICTURE_MAX_BYTES>,
) -> Result<StatusCode, Error> {
    let (look, content) = look(content).await?;
    let small = look.width.max(look.height) <= SMALL_PICTURE_SIDE;
    if !small || !matches!(look.format, PictureFormat::Png | PictureFormat::Jpeg) {
        return Err(Error::bad_request(
            "invalid_picture",
            format!("a small copy is a PNG or JPEG of at most {SMALL_PICTURE_SIDE} pixels"),
        ));
    }
    let (owner, room, size) = (me.user.id, state.pictures.room, content.len() as u64);
    let named = id.clone();
    let reserved = state
        .db
        .call(move |c| store::set_small_picture(c, &named, owner, size, room))
        .await?;
    match reserved {
        Some(store::Reserved::Yes) => {}
        Some(_) => return Err(full()),
        None => return Err(no_such_picture()),
    }
    let named = id.clone();
    let undo = move |c: &_| store::forget_small_picture(c, &named);
    keep(&state, &id, Copy::Small, content, undo).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/pictures/{id}`: it won't be sent after all.
pub async fn remove(
    State(state): State<AppState>,
    me: CurrentUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Error> {
    let owner = me.user.id;
    let deleted = state
        .db
        .call(move |c| store::delete_waiting_picture(c, &id, owner))
        .await?;
    if !deleted {
        return Err(no_such_picture());
    }
    pictures::tidy_now(&state).await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get(
    state: State<AppState>,
    me: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    send(state, me, id, Copy::Whole).await
}

/// The picture itself if there's no smaller copy.
pub async fn get_small(
    state: State<AppState>,
    me: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    send(state, me, id, Copy::Small).await
}

async fn send(
    State(state): State<AppState>,
    me: CurrentUser,
    id: String,
    copy: Copy,
) -> Result<Response, Error> {
    let who = me.user.id;
    let picture = state
        .db
        .call(move |c| store::picture_for(c, &id, who))
        .await?;
    let kept = picture.ok_or_else(no_such_picture)?;
    let folder = state.pictures.folder().ok_or_else(no_such_picture)?;
    let small = copy == Copy::Small && kept.has_small;
    let copy = if small { Copy::Small } else { Copy::Whole };
    let path = pictures::file(folder, &kept.picture.id, copy);
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        // Deleted just now, or the folder wasn't in the backup.
        Err(err) if err.kind() == ErrorKind::NotFound => {
            tracing::warn!("{} is missing", path.display());
            return Err(no_such_picture());
        }
        Err(err) => return Err(anyhow::Error::from(err).context("opening a picture").into()),
    };
    let size = file.metadata().await.context("reading a picture")?.len();
    let kind = match kept.picture.format {
        // Which of the two it is doesn't matter to any app.
        _ if small => "application/octet-stream",
        PictureFormat::Png => "image/png",
        PictureFormat::Jpeg => "image/jpeg",
        PictureFormat::Webp => "image/webp",
        PictureFormat::Gif => "image/gif",
    };
    let mut headers = HeaderMap::new();
    let fixed = [
        (header::CONTENT_TYPE, kind),
        // Another picture has another ID.
        (
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    for (name, value) in fixed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(header::CONTENT_LENGTH, size.into());
    let voice = state.voice.clone();
    let body = pace::paced(file, state.pictures.pace.clone(), move || {
        voice.somebody_shares()
    });
    Ok((headers, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_only_names() {
        assert_eq!(clean_name("cat.png"), "cat.png");
        assert_eq!(clean_name("C:\\Users\\me\\кот.png"), "кот.png");
        assert_eq!(clean_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_name("a\u{0}b\n.gif"), "ab.gif");
        assert_eq!(clean_name("  "), "picture");
        assert_eq!(clean_name("folder/"), "picture");
        let long = clean_name(&"я".repeat(500));
        assert_eq!(long.chars().count(), PICTURE_NAME_MAX);
    }
}
