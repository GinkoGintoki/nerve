//! Sign-up, login, invites and user profiles.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nerve_proto::{
    AuthResponse, CreateInviteRequest, Invite, InvitePreview, LoginRequest, RegisterRequest, Role,
    ServerEvent, UpdateMeRequest, UpdateUserRequest, User,
};

use super::{Body, Error, Id, validate};
use crate::auth::{self, CurrentUser};
use crate::hub::Audience;
use crate::{AppState, store};

fn invalid_invite() -> Error {
    Error::bad_request(
        "invalid_invite",
        "this invite is invalid, used up or expired",
    )
}

/// What is sent to friends has the server's identity after the code. That part
/// is for the app; codes themselves have no dash.
fn code_of(invite: &str) -> &str {
    let code = invite.split_once('-').map_or(invite, |(code, _)| code);
    code.trim()
}

pub async fn register(
    State(state): State<AppState>,
    Body(req): Body<RegisterRequest>,
) -> Result<(StatusCode, Json<AuthResponse>), Error> {
    let username = validate::username(&req.username)?;
    let display_name = match &req.display_name {
        Some(name) => validate::display_name(name)?,
        None => username.clone(),
    };
    validate::password(&req.password)?;
    let invite = code_of(&req.invite).to_owned();

    // Cheap check first, so a bad invite doesn't cost a password hash.
    let code = invite.clone();
    if state
        .db
        .call(move |c| store::usable_invite(c, &code))
        .await?
        .is_none()
    {
        return Err(invalid_invite());
    }

    let password_hash = auth::hash_password(req.password).await?;
    let token = auth::new_token();
    let token_hash = auth::token_hash(&token);

    // Use the invite and create the account together: if the username is
    // taken, the invite use is rolled back too.
    let user = state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let Some(invite) = store::consume_invite(&tx, &invite)? else {
                return Ok(Err(invalid_invite()));
            };
            let user = match store::insert_user(
                &tx,
                &username,
                &display_name,
                &password_hash,
                invite.role,
            ) {
                Ok(user) => user,
                Err(err) if store::is_unique_violation(&err) => {
                    return Ok(Err(Error::conflict(
                        "username_taken",
                        "that username is already taken",
                    )));
                }
                Err(err) => return Err(err),
            };
            store::insert_session(&tx, &token_hash, user.id)?;
            tx.commit()?;
            Ok(Ok(user))
        })
        .await??;

    tracing::info!(user = user.id, username = %user.username, role = ?user.role, "account created");
    state.hub.publish(
        &ServerEvent::UserJoined { user: user.clone() },
        Audience::All,
    );
    Ok((StatusCode::CREATED, Json(AuthResponse { token, user })))
}

pub async fn login(
    State(state): State<AppState>,
    Body(req): Body<LoginRequest>,
) -> Result<Json<AuthResponse>, Error> {
    let username = req.username.trim().to_lowercase();
    if state.login_throttle.is_blocked(&username) {
        return Err(Error::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many wrong passwords; try again in 15 minutes",
        ));
    }

    let name = username.clone();
    let found = state
        .db
        .call(move |c| store::user_with_password(c, &name))
        .await?;
    let (user, stored_hash) = found.map_or((None, None), |(u, h)| (Some(u), Some(h)));
    let password_ok = auth::verify_password(req.password, stored_hash).await?;

    let Some(user) = user.filter(|_| password_ok) else {
        state.login_throttle.record_failure(&username);
        return Err(Error::new(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "wrong username or password",
        ));
    };
    state.login_throttle.record_success(&username);

    let token = auth::new_token();
    let token_hash = auth::token_hash(&token);
    let user_id = user.id;
    state
        .db
        .call(move |c| store::insert_session(c, &token_hash, user_id))
        .await?;
    Ok(Json(AuthResponse { token, user }))
}

pub async fn logout(State(state): State<AppState>, me: CurrentUser) -> Result<StatusCode, Error> {
    state
        .db
        .call(move |c| store::delete_session(c, &me.token_hash))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Invites

pub async fn list_invites(
    State(state): State<AppState>,
    me: CurrentUser,
) -> Result<Json<Vec<Invite>>, Error> {
    me.require_admin()?;
    Ok(Json(state.db.call(|c| store::invites(c)).await?))
}

pub async fn create_invite(
    State(state): State<AppState>,
    me: CurrentUser,
    Body(req): Body<CreateInviteRequest>,
) -> Result<(StatusCode, Json<Invite>), Error> {
    me.require_admin()?;
    if req.max_uses.is_some_and(|n| n < 1) {
        return Err(Error::bad_request(
            "invalid_max_uses",
            "max_uses must be at least 1",
        ));
    }
    if req.expires_in_secs.is_some_and(|s| s < 1) {
        return Err(Error::bad_request(
            "invalid_expiry",
            "expires_in_secs must be positive",
        ));
    }
    let expires_at = req
        .expires_in_secs
        .map(|secs| store::now_ms().saturating_add(secs.saturating_mul(1000)));
    let code = auth::new_invite_code();
    let created_by = me.user.id;
    let invite = state
        .db
        .call(move |c| {
            store::insert_invite(
                c,
                &code,
                Some(created_by),
                Role::Member,
                req.max_uses,
                expires_at,
            )
        })
        .await?;
    Ok((StatusCode::CREATED, Json(invite)))
}

/// Public: lets the sign-up screen show which server an invite is for.
pub async fn preview_invite(
    State(state): State<AppState>,
    Path(code): Path<String>,
) -> Result<Json<InvitePreview>, Error> {
    let found = state
        .db
        .call(move |c| store::usable_invite(c, code_of(&code)))
        .await?;
    if found.is_none() {
        return Err(Error::not_found(
            "this invite is invalid, used up or expired",
        ));
    }
    Ok(Json(InvitePreview {
        server_name: state.server_name().await?,
    }))
}

pub async fn delete_invite(
    State(state): State<AppState>,
    me: CurrentUser,
    Path(code): Path<String>,
) -> Result<StatusCode, Error> {
    me.require_admin()?;
    if state
        .db
        .call(move |c| store::delete_invite(c, &code))
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::not_found("no such invite"))
    }
}

// ---------------------------------------------------------------------------
// Users

pub async fn list_users(
    State(state): State<AppState>,
    _me: CurrentUser,
) -> Result<Json<Vec<User>>, Error> {
    Ok(Json(state.db.call(|c| store::users(c)).await?))
}

pub async fn me(me: CurrentUser) -> Json<User> {
    Json(me.user)
}

pub async fn update_me(
    State(state): State<AppState>,
    me: CurrentUser,
    Body(req): Body<UpdateMeRequest>,
) -> Result<Json<User>, Error> {
    let Some(name) = req.display_name else {
        return Ok(Json(me.user));
    };
    let name = validate::display_name(&name)?;
    let id = me.user.id;
    let user = state
        .db
        .call(move |c| store::set_display_name(c, id, &name))
        .await?
        .ok_or_else(|| Error::not_found("no such user"))?;
    state.hub.publish(
        &ServerEvent::UserUpdated { user: user.clone() },
        Audience::All,
    );
    Ok(Json(user))
}

/// Owner only: promote someone to admin or back to member.
pub async fn update_user(
    State(state): State<AppState>,
    me: CurrentUser,
    Id(id): Id,
    Body(req): Body<UpdateUserRequest>,
) -> Result<Json<User>, Error> {
    if me.user.role != Role::Owner {
        return Err(Error::forbidden("only the owner can change roles"));
    }
    if id == me.user.id {
        return Err(Error::bad_request(
            "cannot_change_self",
            "you can't change your own role",
        ));
    }
    if req.role == Role::Owner {
        return Err(Error::bad_request(
            "invalid_role",
            "there is only one owner",
        ));
    }
    let user = state
        .db
        .call(move |c| store::set_role(c, id, req.role))
        .await?
        .ok_or_else(|| Error::not_found("no such user"))?;
    state.hub.publish(
        &ServerEvent::UserUpdated { user: user.clone() },
        Audience::All,
    );
    Ok(Json(user))
}
