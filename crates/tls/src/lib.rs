//! Encryption between the app and the server, without a domain name or a
//! certificate from an authority: friends reach the server at a bare address.
//!
//! The server makes its own certificate once. Its [`Identity`] is a short
//! fingerprint of that certificate. Every invite carries it, so the app knows
//! whom to expect before it sends anything, and remembers it from then on.

mod identity;
mod verify;

use std::sync::Arc;

use rustls::crypto::CryptoProvider;

pub use identity::{Identity, NotAnInvite, invite_text, read_invite};
pub use rustls;
pub use verify::{Refused, client_config, client_config_with, refused};

/// The implementation of the ciphers, for both ends.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}
