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

// ---------------------------------------------------------------------------
// Limits shared by server validation and client input fields.

pub const USERNAME_LEN: std::ops::RangeInclusive<usize> = 2..=32;
pub const DISPLAY_NAME_MAX: usize = 32;
pub const PASSWORD_LEN: std::ops::RangeInclusive<usize> = 8..=128;
pub const CHANNEL_NAME_MAX: usize = 32;
pub const MESSAGE_MAX: usize = 4000;
pub const MESSAGE_PAGE_MAX: u32 = 100;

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
pub struct Message {
    /// Strictly increasing and never reused, so it doubles as a sync cursor.
    pub id: MessageId,
    pub channel_id: ChannelId,
    pub author_id: UserId,
    pub content: String,
    /// The message this one replies to, if it still exists.
    pub reply_to: Option<MessageId>,
    pub created_at: i64,
    pub edited_at: Option<i64>,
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
    pub content: String,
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
    fn roles_are_ordered_by_power() {
        assert!(Role::Owner.is_admin());
        assert!(Role::Admin.is_admin());
        assert!(!Role::Member.is_admin());
        for role in [Role::Member, Role::Admin, Role::Owner] {
            assert_eq!(Role::parse(role.as_str()), Some(role));
        }
    }
}
