//! Everything that crosses the wire between the Nerve server and its clients.
//!
//! Both sides depend on this crate, so a change to a message shape breaks the
//! build on both ends instead of silently at runtime.

use serde::{Deserialize, Serialize};

/// Bumped whenever a change here is not backwards compatible.
/// Clients compare it with [`ServerInfo::protocol`] before connecting.
pub const PROTOCOL_VERSION: u32 = 1;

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

/// Body of every non-2xx API response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// Stable machine-readable code, e.g. `not_found`.
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
}
