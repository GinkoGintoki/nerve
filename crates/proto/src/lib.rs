//! Everything that crosses the wire between the Nerve server and its clients.
//!
//! Both sides depend on this crate, so a change to a message shape breaks the
//! build on both ends instead of silently at runtime.
//!
//! Conventions: IDs are `i64`, timestamps are Unix milliseconds (`i64`),
//! enums are `snake_case` strings in JSON.

use serde::{Deserialize, Serialize};

/// Bumped whenever a change here is not backwards compatible.
/// Clients compare it with [`ServerInfo::protocol`] before connecting.
pub const PROTOCOL_VERSION: u32 = 1;

pub type UserId = i64;
pub type ChannelId = i64;
pub type MessageId = i64;
/// Random, so nobody can guess the next one.
pub type PictureId = String;

// ---------------------------------------------------------------------------
// Limits shared by server validation and client input fields.

pub const USERNAME_LEN: std::ops::RangeInclusive<usize> = 2..=32;
pub const DISPLAY_NAME_MAX: usize = 32;
pub const PASSWORD_LEN: std::ops::RangeInclusive<usize> = 8..=128;
pub const CHANNEL_NAME_MAX: usize = 32;
pub const MESSAGE_MAX: usize = 4000;
pub const MESSAGE_PAGE_MAX: u32 = 100;
/// Width and height of the pictures people choose for themselves.
pub const AVATAR_SIZE: u32 = 256;
/// Not even a PNG full of noise is bigger.
pub const AVATAR_MAX_BYTES: usize = 300 * 1024;
/// Pictures in messages.
pub const PICTURE_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const PICTURES_PER_MESSAGE: usize = 10;
/// Graphics cards take no more.
pub const PICTURE_MAX_SIDE: u32 = 16_384;
/// 80 MB of memory for whoever looks at it.
pub const PICTURE_MAX_PIXELS: u64 = 20_000_000;
pub const PICTURE_NAME_MAX: usize = 100;
/// The copies for the chat: at most so wide and so high.
pub const SMALL_PICTURE_SIDE: u32 = 800;
pub const SMALL_PICTURE_MAX_BYTES: usize = 1024 * 1024;

// ---------------------------------------------------------------------------
// Resources

/// Public facts about a server, served at `GET /api/info` without login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// Display name of this Nerve instance (the friend group).
    pub name: String,
    /// Server build version, e.g. `0.1.0`.
    pub version: String,
    /// Wire protocol version, see [`PROTOCOL_VERSION`].
    pub protocol: u32,
    /// What apps recognize the server by, for invites (`nerve_tls::Identity`).
    /// Only to be believed over a connection that nobody can change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
}

/// The newest app that the server hands out, at `GET /api/updates/latest`. The
/// file for one kind of computer is at `GET /api/updates/{version}/{platform}`.
/// `nerve-update` signs and reads it. Keep this as it is: apps from before a
/// new [`PROTOCOL_VERSION`] get theirs this way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRelease {
    /// JSON, kept as text because that's what was signed.
    pub release: String,
    pub signature: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Member,
    Admin,
    /// Exactly one: the person who set up the server.
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Member => "member",
            Role::Admin => "admin",
            Role::Owner => "owner",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "member" => Some(Role::Member),
            "admin" => Some(Role::Admin),
            "owner" => Some(Role::Owner),
            _ => None,
        }
    }

    /// Admins and the owner manage channels, invites and other people's messages.
    pub fn is_admin(self) -> bool {
        self >= Role::Admin
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: UserId,
    /// Unique login name, lowercase.
    pub username: String,
    /// Name shown in the UI.
    pub display_name: String,
    pub role: Role,
    pub created_at: i64,
    /// Names their picture, at `GET /api/users/{id}/avatar/{avatar}`. Another
    /// picture gets another name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// They didn't choose that picture: it's from the server's own set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub avatar_given: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Text,
    Voice,
}

impl ChannelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChannelKind::Text => "text",
            ChannelKind::Voice => "voice",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "text" => Some(ChannelKind::Text),
            "voice" => Some(ChannelKind::Voice),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
    pub kind: ChannelKind,
    /// Sort order in the sidebar, ascending.
    pub position: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "MessageOnWire", into = "MessageOnWire")]
pub struct Message {
    /// Strictly increasing and never reused, so it doubles as a sync cursor.
    pub id: MessageId,
    pub channel_id: ChannelId,
    pub author_id: UserId,
    /// Empty only if there are pictures.
    pub content: String,
    /// The message this one replies to, if it still exists.
    pub reply_to: Option<MessageId>,
    pub created_at: i64,
    pub edited_at: Option<i64>,
    pub pictures: Vec<Picture>,
}

/// A [`Message`] in JSON. Apps up to 0.2.4 don't know about pictures and show
/// `content`, so with pictures that says what's missing, and what was really
/// written is in `text`.
#[derive(Serialize, Deserialize)]
struct MessageOnWire {
    id: MessageId,
    channel_id: ChannelId,
    author_id: UserId,
    content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    reply_to: Option<MessageId>,
    created_at: i64,
    edited_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pictures: Vec<Picture>,
}

impl From<MessageOnWire> for Message {
    fn from(m: MessageOnWire) -> Self {
        Self {
            id: m.id,
            channel_id: m.channel_id,
            author_id: m.author_id,
            content: m.text.unwrap_or(m.content),
            reply_to: m.reply_to,
            created_at: m.created_at,
            edited_at: m.edited_at,
            pictures: m.pictures,
        }
    }
}

impl From<Message> for MessageOnWire {
    fn from(m: Message) -> Self {
        let (content, text) = if m.pictures.is_empty() {
            (m.content, None)
        } else {
            let names: Vec<_> = m.pictures.iter().map(|p| p.name.as_str()).collect();
            let mut content = m.content.clone();
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&format!("[{}: update Nerve to see it]", names.join(", ")));
            (content, Some(m.content))
        };
        Self {
            id: m.id,
            channel_id: m.channel_id,
            author_id: m.author_id,
            content,
            text,
            reply_to: m.reply_to,
            created_at: m.created_at,
            edited_at: m.edited_at,
            pictures: m.pictures,
        }
    }
}

/// What a picture in a message is, at `GET /api/pictures/{id}`. For the chat
/// there's `GET /api/pictures/{id}/small`: a copy of at most
/// [`SMALL_PICTURE_SIDE`], or the picture itself if nobody made one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    pub id: PictureId,
    /// The file's name, for whoever saves it.
    pub name: String,
    pub format: PictureFormat,
    /// In bytes.
    pub size: u64,
    pub width: u32,
    pub height: u32,
    /// It's an animation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moves: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PictureFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl PictureFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            PictureFormat::Png => "png",
            PictureFormat::Jpeg => "jpeg",
            PictureFormat::Webp => "webp",
            PictureFormat::Gif => "gif",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "png" => Some(PictureFormat::Png),
            "jpeg" => Some(PictureFormat::Jpeg),
            "webp" => Some(PictureFormat::Webp),
            "gif" => Some(PictureFormat::Gif),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub code: String,
    pub created_by: Option<UserId>,
    /// Role the new account gets.
    pub role: Role,
    pub uses: i64,
    pub max_uses: Option<i64>,
    pub expires_at: Option<i64>,
    pub created_at: i64,
}

/// Someone's presence in a voice channel. Everybody sees these, also people
/// outside the channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceState {
    pub user_id: UserId,
    pub channel_id: ChannelId,
    /// Their microphone is off.
    pub muted: bool,
    /// They hear nobody (and their microphone is off too).
    pub deafened: bool,
    /// What they share, if anything; the others in the channel may watch it.
    #[serde(default)]
    pub stream: Option<StreamInfo>,
}

/// A screen or window someone shares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    /// What is shared, e.g. "Screen 1" or a program's name. At most
    /// [`StreamInfo::MAX_TITLE`] characters.
    pub title: String,
    /// The computer's sound comes along.
    pub sound: bool,
}

impl StreamInfo {
    pub const MAX_TITLE: usize = 100;
}

/// What one media section carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    /// Someone's microphone.
    #[default]
    Voice,
    /// The picture of a shared screen or window.
    Screen,
    /// The computer sound shared along with it.
    ScreenSound,
}

/// Whose voice or stream the client wants on one of its receiving media
/// sections (`mid`) of its WebRTC offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceTrack {
    pub mid: String,
    pub user_id: UserId,
    #[serde(default)]
    pub kind: TrackKind,
}

/// What the client sends on one of its sending media sections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingTrack {
    pub mid: String,
    pub kind: TrackKind,
}

// ---------------------------------------------------------------------------
// HTTP request and response bodies

/// `POST /api/auth/register`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub invite: String,
    pub username: String,
    /// Defaults to the username.
    #[serde(default)]
    pub display_name: Option<String>,
    pub password: String,
}

/// `POST /api/auth/login`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

/// Returned by register and login. Send the token as `Authorization: Bearer <token>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResponse {
    pub token: String,
    pub user: User,
}

/// `GET /api/invites/{code}`: what someone sees before signing up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitePreview {
    pub server_name: String,
}

/// `POST /api/invites`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateInviteRequest {
    /// Unlimited when absent.
    #[serde(default)]
    pub max_uses: Option<i64>,
    /// Never expires when absent.
    #[serde(default)]
    pub expires_in_secs: Option<i64>,
}

/// `PATCH /api/users/me`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateMeRequest {
    #[serde(default)]
    pub display_name: Option<String>,
}

/// `PATCH /api/users/{id}` (owner only)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateUserRequest {
    pub role: Role,
}

/// `POST /api/channels`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateChannelRequest {
    pub name: String,
    pub kind: ChannelKind,
}

/// `PATCH /api/channels/{id}`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateChannelRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub position: Option<i64>,
}

/// `POST /api/channels/{id}/messages`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMessageRequest {
    /// May be empty if there are pictures.
    pub content: String,
    /// Uploaded before with `POST /api/pictures?name=…`, in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<PictureId>,
    #[serde(default)]
    pub reply_to: Option<MessageId>,
    /// Client-chosen tag echoed back in [`ServerEvent::MessageCreated`], so the
    /// sender can match its optimistic copy with the real one.
    #[serde(default)]
    pub nonce: Option<String>,
}

/// `PATCH /api/messages/{id}`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateMessageRequest {
    pub content: String,
}

/// Body of every non-2xx API response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// Stable machine-readable code, e.g. `not_found`.
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
}

// ---------------------------------------------------------------------------
// Live events over the WebSocket at `GET /api/gateway`
//
// Flow: client connects, sends `identify` within 10 s, server replies `ready`
// with a full snapshot, then streams events. Missed messages after a reconnect
// are fetched with `GET /api/channels/{id}/messages?after=<last id>`.

/// Client → server. JSON: `{"op": "...", "d": {...}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "d", rename_all = "snake_case")]
pub enum ClientEvent {
    Identify {
        token: String,
    },
    /// "I'm typing in this channel." Send at most every few seconds while typing.
    Typing {
        channel_id: ChannelId,
    },
    /// Enter a voice channel, leaving any other one (also on another device).
    /// Follow up with [`ClientEvent::VoiceOffer`] to start the sound.
    VoiceJoin {
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
    },
    /// WebRTC offer, without ICE candidates: the sections the client sends on
    /// (`sending`; when empty, its one audio section is its voice), plus one
    /// it receives on per entry in `tracks`. Send a new offer on the same peer
    /// connection whenever either changes.
    VoiceOffer {
        /// Client-chosen, echoed in the answer.
        id: u32,
        sdp: String,
        tracks: Vec<VoiceTrack>,
        #[serde(default)]
        sending: Vec<OutgoingTrack>,
    },
    VoiceUpdate {
        muted: bool,
        deafened: bool,
    },
    /// The microphone gate opened or closed (voice detected, or push-to-talk).
    VoiceSpeaking {
        speaking: bool,
    },
    /// Start or stop sharing (`None`), or change what's shared. The picture
    /// and sound go on the `sending` sections of the offer.
    VoiceStream {
        stream: Option<StreamInfo>,
    },
    VoiceLeave,
}

/// Server → client. JSON: `{"t": "...", "d": {...}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum ServerEvent {
    Ready {
        user: User,
        users: Vec<User>,
        channels: Vec<Channel>,
        online: Vec<UserId>,
        /// Everyone who is in a voice channel right now.
        #[serde(default)]
        voice: Vec<VoiceState>,
    },
    MessageCreated {
        message: Message,
        nonce: Option<String>,
    },
    MessageUpdated {
        message: Message,
    },
    MessageDeleted {
        channel_id: ChannelId,
        message_id: MessageId,
    },
    ChannelCreated {
        channel: Channel,
    },
    ChannelUpdated {
        channel: Channel,
    },
    ChannelDeleted {
        channel_id: ChannelId,
    },
    /// A new account was created.
    UserJoined {
        user: User,
    },
    UserUpdated {
        user: User,
    },
    Presence {
        user_id: UserId,
        online: bool,
    },
    /// Show "… is typing" for about 8 seconds unless refreshed.
    Typing {
        channel_id: ChannelId,
        user_id: UserId,
    },
    /// Someone entered a voice channel, moved to another, or (un)muted.
    VoiceState {
        state: VoiceState,
    },
    VoiceLeft {
        user_id: UserId,
    },
    VoiceSpeaking {
        user_id: UserId,
        speaking: bool,
    },
    /// Reply to [`ClientEvent::VoiceOffer`], only to the connection that sent
    /// it. The answer has no usable ICE candidate: media goes to UDP `port` on
    /// the same host the client reaches the gateway at.
    VoiceAnswer {
        id: u32,
        sdp: String,
        port: u16,
    },
    /// Who watches your stream, only to the connection that sends it: after
    /// its first offer with a stream, then on every change. While nobody
    /// does, there's no need to send it. (Servers up to 0.2.0 never say.)
    VoiceViewers {
        viewers: Vec<UserId>,
    },
    /// The server ended this connection's voice session.
    VoiceEnded {
        reason: VoiceEnd,
    },
    /// A new version of the app can be fetched, see [`SignedRelease`].
    AppReleased {
        version: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceEnd {
    /// The same account joined voice from another connection.
    JoinedElsewhere,
    /// The channel is gone or isn't a voice channel.
    NoSuchChannel,
    /// No voice packets ever reached the server (UDP blocked on the way).
    NeverConnected,
    /// Voice packets stopped arriving.
    ConnectionLost,
    /// The WebRTC offer was not usable, or the server has no voice relay.
    Failed,
}

/// WebSocket close codes the server uses.
pub mod close_code {
    /// No valid `identify` arrived in time, or the token is invalid.
    pub const UNAUTHORIZED: u16 = 4001;
    /// The client sent something that isn't a valid [`super::ClientEvent`].
    pub const BAD_EVENT: u16 = 4002;
    /// The client fell too far behind on events; reconnect and resync.
    pub const TOO_SLOW: u16 = 4008;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_use_compact_tagged_json() {
        let ev = ClientEvent::Typing { channel_id: 7 };
        assert_eq!(
            serde_json::to_string(&ev).unwrap(),
            r#"{"op":"typing","d":{"channel_id":7}}"#
        );
        let ev = ServerEvent::Presence {
            user_id: 3,
            online: true,
        };
        assert_eq!(
            serde_json::to_string(&ev).unwrap(),
            r#"{"t":"presence","d":{"user_id":3,"online":true}}"#
        );
    }

    #[test]
    fn ready_from_a_server_without_voice_still_parses() {
        let json = r#"{"t":"ready","d":{"user":{"id":1,"username":"a","display_name":"A",
            "role":"owner","created_at":0},"users":[],"channels":[],"online":[]}}"#;
        let ServerEvent::Ready { voice, .. } = serde_json::from_str(json).unwrap() else {
            panic!("not ready");
        };
        assert!(voice.is_empty());
        assert_eq!(
            serde_json::to_string(&ClientEvent::VoiceLeave).unwrap(),
            r#"{"op":"voice_leave"}"#
        );
    }

    #[test]
    fn voice_messages_from_before_screen_sharing_still_parse() {
        let state = r#"{"t":"voice_state","d":{"state":{"user_id":2,"channel_id":3,
            "muted":false,"deafened":false}}}"#;
        let ServerEvent::VoiceState { state } = serde_json::from_str(state).unwrap() else {
            panic!("not a voice state");
        };
        assert_eq!(state.stream, None);

        let offer = r#"{"op":"voice_offer","d":{"id":1,"sdp":"v=0",
            "tracks":[{"mid":"1","user_id":4}]}}"#;
        let ClientEvent::VoiceOffer {
            tracks, sending, ..
        } = serde_json::from_str(offer).unwrap()
        else {
            panic!("not an offer");
        };
        assert_eq!(tracks[0].kind, TrackKind::Voice);
        assert!(sending.is_empty());
    }

    #[test]
    fn roles_are_ordered_by_power() {
        assert!(Role::Owner.is_admin());
        assert!(Role::Admin.is_admin());
        assert!(!Role::Member.is_admin());
        for role in [Role::Member, Role::Admin, Role::Owner] {
            assert_eq!(Role::parse(role.as_str()), Some(role));
        }
    }
}
