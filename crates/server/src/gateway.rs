//! The WebSocket at `GET /api/gateway`: identify, receive a snapshot, then live events.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use nerve_proto::{
    ChannelId, ChannelKind, ClientEvent, ServerEvent, StreamInfo, User, VoiceEnd, VoiceState,
    close_code,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::hub::Audience;
use crate::voice::{Direct, SessionId};
use crate::{AppState, auth, store};

const IDENTIFY_TIMEOUT: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(30);
/// Close the connection when nothing at all arrived for this long.
const IDLE_LIMIT: Duration = Duration::from_secs(75);
/// Ignore repeated typing events for the same channel within this window.
const TYPING_THROTTLE: Duration = Duration::from_secs(2);
/// Voice offers grow with the number of people in the channel (about 1 KB each).
const MAX_CLIENT_MESSAGE: usize = 128 * 1024;

pub async fn upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.max_message_size(MAX_CLIENT_MESSAGE)
        .on_upgrade(move |socket| run(socket, state))
}

async fn close(mut socket: WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: reason.into(),
    };
    let _ = socket.send(Message::Close(Some(frame))).await;
}

async fn run(mut socket: WebSocket, state: AppState) {
    let user = match tokio::time::timeout(IDENTIFY_TIMEOUT, identify(&mut socket, &state)).await {
        Ok(Some(user)) => user,
        _ => return close(socket, close_code::UNAUTHORIZED, "identify failed").await,
    };

    // Subscribe before taking the snapshot so no event can fall in between.
    // (An event may arrive twice that way; clients apply events idempotently.)
    let mut events = state.hub.subscribe();
    let ready = match snapshot(&state, user.clone()).await {
        Ok(ready) => ready,
        Err(err) => {
            tracing::error!("building ready snapshot: {err:#}");
            return close(socket, 1011, "internal error").await;
        }
    };
    if socket.send(Message::Text(ready.into())).await.is_err() {
        return;
    }

    state.hub.connect(user.id);
    tracing::debug!(user = user.id, "gateway connected");
    let reason = session(&mut socket, &state, &user, &mut events).await;
    state.hub.disconnect(user.id);
    tracing::debug!(user = user.id, ?reason, "gateway disconnected");

    match reason {
        End::TooSlow => close(socket, close_code::TOO_SLOW, "fell behind, resync").await,
        End::BadEvent => close(socket, close_code::BAD_EVENT, "invalid event").await,
        End::ClientGone | End::Idle => {}
    }
}

/// Wait for a valid `identify` and resolve its token to a user.
async fn identify(socket: &mut WebSocket, state: &AppState) -> Option<User> {
    loop {
        match socket.recv().await?.ok()? {
            Message::Text(text) => {
                let ClientEvent::Identify { token } = serde_json::from_str(&text).ok()? else {
                    return None;
                };
                return auth::user_for_token_hash(state, auth::token_hash(&token))
                    .await
                    .ok()
                    .flatten();
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return None,
        }
    }
}

async fn snapshot(state: &AppState, user: User) -> anyhow::Result<String> {
    let (users, channels) = state
        .db
        .call(|c| Ok((store::users(c)?, store::channels(c)?)))
        .await?;
    let mut online = state.hub.online();
    if !online.contains(&user.id) {
        online.push(user.id);
        online.sort_unstable();
    }
    let ready = ServerEvent::Ready {
        user,
        users,
        channels,
        online,
        voice: state.voice.states(),
    };
    Ok(serde_json::to_string(&ready)?)
}

#[derive(Debug)]
enum End {
    ClientGone,
    Idle,
    TooSlow,
    BadEvent,
}

async fn session(
    socket: &mut WebSocket,
    state: &AppState,
    user: &User,
    events: &mut tokio::sync::broadcast::Receiver<std::sync::Arc<crate::hub::Dispatch>>,
) -> End {
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.reset(); // the first tick would otherwise fire immediately
    let mut last_heard = Instant::now();
    let mut last_typing: HashMap<ChannelId, Instant> = HashMap::new();
    let (direct, mut direct_events) = mpsc::unbounded_channel();
    let mut voice = VoiceSession {
        state,
        user,
        direct,
        session: None,
    };

    loop {
        tokio::select! {
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { return End::ClientGone };
                last_heard = Instant::now();
                match message {
                    Message::Text(text) => match serde_json::from_str::<ClientEvent>(&text) {
                        Ok(ClientEvent::Typing { channel_id }) => {
                            typing(state, user, channel_id, &mut last_typing).await;
                        }
                        // Already identified; a second identify is harmless.
                        Ok(ClientEvent::Identify { .. }) => {}
                        Ok(event) => voice.handle(event).await,
                        Err(_) => return End::BadEvent,
                    },
                    Message::Close(_) => return End::ClientGone,
                    Message::Binary(_) => return End::BadEvent,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
            event = events.recv() => match event {
                Ok(dispatch) => {
                    if dispatch.audience.includes(user.id)
                        && socket.send(Message::Text(dispatch.json.clone())).await.is_err()
                    {
                        return End::ClientGone;
                    }
                }
                Err(RecvError::Lagged(_)) => return End::TooSlow,
                Err(RecvError::Closed) => return End::ClientGone,
            },
            // `voice` keeps a sender, so this never runs dry.
            Some(event) = direct_events.recv() => {
                let json = serde_json::to_string(&event).expect("events always serialize");
                if socket.send(Message::Text(json.into())).await.is_err() {
                    return End::ClientGone;
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > IDLE_LIMIT {
                    return End::Idle;
                }
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    return End::ClientGone;
                }
            }
        }
    }
}

/// This connection's part in voice. Dropping it leaves the channel.
struct VoiceSession<'a> {
    state: &'a AppState,
    user: &'a User,
    direct: Direct,
    session: Option<SessionId>,
}

impl VoiceSession<'_> {
    async fn handle(&mut self, event: ClientEvent) {
        let voice = &self.state.voice;
        if let ClientEvent::VoiceJoin {
            channel_id,
            muted,
            deafened,
        } = event
        {
            if !is_kind(self.state, channel_id, ChannelKind::Voice).await {
                let reason = VoiceEnd::NoSuchChannel;
                let _ = self.direct.send(ServerEvent::VoiceEnded { reason });
                return;
            }
            let state = VoiceState {
                user_id: self.user.id,
                channel_id,
                muted,
                deafened,
                stream: None,
            };
            self.session = Some(voice.join(state, self.direct.clone()));
            return;
        }
        // Anything else is about the current session; without one it's a
        // message that crossed with the session's end.
        let (user, Some(session)) = (self.user.id, self.session) else {
            return;
        };
        match event {
            ClientEvent::VoiceOffer {
                id,
                sdp,
                tracks,
                sending,
            } => {
                voice.offer(user, session, id, sdp, tracks, sending);
            }
            ClientEvent::VoiceStream { mut stream } => {
                if let Some(stream) = &mut stream {
                    stream.title = stream
                        .title
                        .trim()
                        .chars()
                        .take(StreamInfo::MAX_TITLE)
                        .collect();
                }
                voice.stream(user, session, stream);
            }
            ClientEvent::VoiceUpdate { muted, deafened } => {
                voice.update(user, session, muted, deafened);
            }
            ClientEvent::VoiceSpeaking { speaking } => voice.speaking(user, session, speaking),
            ClientEvent::VoiceLeave => voice.leave(user, session),
            ClientEvent::VoiceJoin { .. }
            | ClientEvent::Identify { .. }
            | ClientEvent::Typing { .. } => {}
        }
    }
}

impl Drop for VoiceSession<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.session {
            self.state.voice.leave(self.user.id, session);
        }
    }
}

async fn is_kind(state: &AppState, channel_id: ChannelId, kind: ChannelKind) -> bool {
    state
        .db
        .call(move |c| store::channel(c, channel_id))
        .await
        .ok()
        .flatten()
        .is_some_and(|ch| ch.kind == kind)
}

async fn typing(
    state: &AppState,
    user: &User,
    channel_id: ChannelId,
    last_typing: &mut HashMap<ChannelId, Instant>,
) {
    let now = Instant::now();
    if last_typing
        .get(&channel_id)
        .is_some_and(|at| now.duration_since(*at) < TYPING_THROTTLE)
    {
        return;
    }
    last_typing.insert(channel_id, now);

    if is_kind(state, channel_id, ChannelKind::Text).await {
        state.hub.publish(
            &ServerEvent::Typing {
                channel_id,
                user_id: user.id,
            },
            Audience::AllExcept(user.id),
        );
    }
}
