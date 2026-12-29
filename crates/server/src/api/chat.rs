//! Channels and messages.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use nerve_proto::{
    Channel, ChannelKind, CreateChannelRequest, CreateMessageRequest, MESSAGE_PAGE_MAX, Message,
    PICTURES_PER_MESSAGE, ServerEvent, UpdateChannelRequest, UpdateMessageRequest,
};
use serde::Deserialize;

use super::{Body, Error, Id, validate};
use crate::AppState;
use crate::auth::CurrentUser;
use crate::hub::Audience;
use crate::pictures;
use crate::store::{self, BadPicture, NewMessage, Page};

const DEFAULT_PAGE: u32 = 50;
const NONCE_MAX: usize = 64;

async fn text_channel(state: &AppState, id: i64) -> Result<Channel, Error> {
    let channel = state
        .db
        .call(move |c| store::channel(c, id))
        .await?
        .ok_or_else(|| Error::not_found("no such channel"))?;
    if channel.kind != ChannelKind::Text {
        return Err(Error::bad_request(
            "not_text_channel",
            "voice channels don't have messages",
        ));
    }
    Ok(channel)
}

// ---------------------------------------------------------------------------
// Channels

pub async fn list_channels(
    State(state): State<AppState>,
    _me: CurrentUser,
) -> Result<Json<Vec<Channel>>, Error> {
    Ok(Json(state.db.call(|c| store::channels(c)).await?))
}

pub async fn create_channel(
    State(state): State<AppState>,
    me: CurrentUser,
    Body(req): Body<CreateChannelRequest>,
) -> Result<(StatusCode, Json<Channel>), Error> {
    me.require_admin()?;
    let name = validate::channel_name(&req.name, req.kind)?;
    let channel = state
        .db
        .call(move |c| store::insert_channel(c, &name, req.kind))
        .await?;
    state.hub.publish(
        &ServerEvent::ChannelCreated {
            channel: channel.clone(),
        },
        Audience::All,
    );
    Ok((StatusCode::CREATED, Json(channel)))
}

pub async fn update_channel(
    State(state): State<AppState>,
    me: CurrentUser,
    Id(id): Id,
    Body(req): Body<UpdateChannelRequest>,
) -> Result<Json<Channel>, Error> {
    me.require_admin()?;
    let existing = state
        .db
        .call(move |c| store::channel(c, id))
        .await?
        .ok_or_else(|| Error::not_found("no such channel"))?;
    let name = req
        .name
        .map(|n| validate::channel_name(&n, existing.kind))
        .transpose()?;
    let channel = state
        .db
        .call(move |c| store::update_channel(c, id, name.as_deref(), req.position))
        .await?
        .ok_or_else(|| Error::not_found("no such channel"))?;
    state.hub.publish(
        &ServerEvent::ChannelUpdated {
            channel: channel.clone(),
        },
        Audience::All,
    );
    Ok(Json(channel))
}

pub async fn delete_channel(
    State(state): State<AppState>,
    me: CurrentUser,
    Id(id): Id,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    if !state.db.call(move |c| store::delete_channel(c, id)).await? {
        return Err(Error::not_found("no such channel"));
    }
    state.voice.channel_deleted(id);
    state.hub.publish(
        &ServerEvent::ChannelDeleted { channel_id: id },
        Audience::All,
    );
    pictures::tidy_now(&state).await;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Messages

#[derive(Deserialize)]
pub struct HistoryQuery {
    before: Option<i64>,
    after: Option<i64>,
    limit: Option<u32>,
}

/// `GET /api/channels/{id}/messages?before=|after=&limit=`, oldest first.
pub async fn list_messages(
    State(state): State<AppState>,
    _me: CurrentUser,
    Id(channel_id): Id,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Vec<Message>>, Error> {
    let page = match (query.before, query.after) {
        (None, None) => Page::Latest,
        (Some(id), None) => Page::Before(id),
        (None, Some(id)) => Page::After(id),
        (Some(_), Some(_)) => {
            return Err(Error::bad_request(
                "invalid_query",
                "use either before or after, not both",
            ));
        }
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_PAGE)
        .clamp(1, MESSAGE_PAGE_MAX);
    text_channel(&state, channel_id).await?;
    let messages = state
        .db
        .call(move |c| store::messages(c, channel_id, page, limit))
        .await?;
    Ok(Json(messages))
}

pub async fn create_message(
    State(state): State<AppState>,
    me: CurrentUser,
    Id(channel_id): Id,
    Body(req): Body<CreateMessageRequest>,
) -> Result<(StatusCode, Json<Message>), Error> {
    let content = validate::message_content(&req.content, !req.pictures.is_empty())?;
    if req.pictures.len() > PICTURES_PER_MESSAGE {
        return Err(Error::bad_request(
            "too_many_pictures",
            format!("a message can have at most {PICTURES_PER_MESSAGE} pictures"),
        ));
    }
    if req.nonce.as_ref().is_some_and(|n| n.len() > NONCE_MAX) {
        return Err(Error::bad_request(
            "invalid_nonce",
            format!("nonce is at most {NONCE_MAX} bytes"),
        ));
    }
    text_channel(&state, channel_id).await?;
    if let Some(reply_to) = req.reply_to {
        let original = state.db.call(move |c| store::message(c, reply_to)).await?;
        if original.is_none_or(|m| m.channel_id != channel_id) {
            return Err(Error::bad_request(
                "invalid_reply",
                "replied-to message isn't in this channel",
            ));
        }
    }

    let new = NewMessage {
        channel_id,
        author_id: me.user.id,
        content,
        reply_to: req.reply_to,
        pictures: req.pictures,
    };
    let message = state
        .db
        .call(move |c| store::insert_message(c, &new))
        .await?
        .map_err(|why| match why {
            BadPicture::Unknown => Error::bad_request(
                "unknown_picture",
                "a picture isn't on the server any more; add it again",
            ),
            BadPicture::Sent => Error::conflict("already_sent", "this picture was already sent"),
        })?;
    state.hub.publish(
        &ServerEvent::MessageCreated {
            message: message.clone(),
            nonce: req.nonce,
        },
        Audience::All,
    );
    Ok((StatusCode::CREATED, Json(message)))
}

async fn existing_message(state: &AppState, id: i64) -> Result<Message, Error> {
    state
        .db
        .call(move |c| store::message(c, id))
        .await?
        .ok_or_else(|| Error::not_found("no such message"))
}

pub async fn edit_message(
    State(state): State<AppState>,
    me: CurrentUser,
    Id(id): Id,
    Body(req): Body<UpdateMessageRequest>,
) -> Result<Json<Message>, Error> {
    let original = existing_message(&state, id).await?;
    let content = validate::message_content(&req.content, !original.pictures.is_empty())?;
    if original.author_id != me.user.id {
        return Err(Error::forbidden("you can only edit your own messages"));
    }
    let message = state
        .db
        .call(move |c| store::edit_message(c, id, &content))
        .await?
        .ok_or_else(|| Error::not_found("no such message"))?;
    state.hub.publish(
        &ServerEvent::MessageUpdated {
            message: message.clone(),
        },
        Audience::All,
    );
    Ok(Json(message))
}

pub async fn delete_message(
    State(state): State<AppState>,
    me: CurrentUser,
    Id(id): Id,
) -> Result<StatusCode, Error> {
    let message = existing_message(&state, id).await?;
    if message.author_id != me.user.id && !me.user.role.is_admin() {
        return Err(Error::forbidden("you can only delete your own messages"));
    }
    if state.db.call(move |c| store::delete_message(c, id)).await? {
        state.hub.publish(
            &ServerEvent::MessageDeleted {
                channel_id: message.channel_id,
                message_id: id,
            },
            Audience::All,
        );
        if !message.pictures.is_empty() {
            pictures::tidy_now(&state).await;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}
