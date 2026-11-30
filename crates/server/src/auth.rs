//! Passwords, session tokens, invite codes, and the [`CurrentUser`] extractor.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use nerve_proto::User;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::api::Error;
use crate::{AppState, store};

/// Each Argon2 hash briefly needs ~19 MiB. Capping concurrency caps peak RAM.
static HASHING: Semaphore = Semaphore::const_new(2);

/// Verified against when the username doesn't exist, so a failed login takes
/// the same time whether or not the account exists.
static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| hash_password_blocking("not a real password").expect("hashing works"));

fn hash_password_blocking(password: &str) -> anyhow::Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("hashing password: {e}"))
}

pub async fn hash_password(password: String) -> anyhow::Result<String> {
    let _slot = HASHING.acquire().await?;
    tokio::task::spawn_blocking(move || hash_password_blocking(&password)).await?
}

/// Check `password` against a stored hash, or against a dummy hash when there is
/// no account, so both cases cost the same.
pub async fn verify_password(password: String, stored: Option<String>) -> anyhow::Result<bool> {
    let _slot = HASHING.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let found = stored.is_some();
        let hash = stored.unwrap_or_else(|| DUMMY_HASH.clone());
        let matches = Argon2::default()
            .verify_password(password.as_bytes(), hash.as_str())
            .is_ok();
        found && matches
    })
    .await
    .map_err(Into::into)
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("OS random number generator failed");
    bytes
}

/// A new session token: 256 random bits, hex encoded.
pub fn new_token() -> String {
    random_bytes::<32>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// A new invite code: 10 characters from an alphabet without look-alikes
/// (no 0/o, 1/l/i), about 50 bits of randomness.
pub fn new_invite_code() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut code = String::with_capacity(10);
    while code.len() < 10 {
        for byte in random_bytes::<16>() {
            // Rejection sampling keeps every character equally likely.
            let limit = (256 / ALPHABET.len() * ALPHABET.len()) as u8;
            if byte < limit && code.len() < 10 {
                code.push(ALPHABET[byte as usize % ALPHABET.len()] as char);
            }
        }
    }
    code
}

/// The signed-in user making this request, from `Authorization: Bearer <token>`.
/// Rejects the request with 401 when the token is missing or unknown.
pub struct CurrentUser {
    pub user: User,
    pub token_hash: Vec<u8>,
}

impl CurrentUser {
    pub fn require_admin(&self) -> Result<(), Error> {
        if self.user.role.is_admin() {
            Ok(())
        } else {
            Err(Error::forbidden("only admins can do this"))
        }
    }
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Error> {
        let token = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| Error::unauthorized("missing Authorization: Bearer <token>"))?;
        let token_hash = token_hash(token.trim());
        let user = user_for_token_hash(state, token_hash.clone())
            .await?
            .ok_or_else(|| Error::unauthorized("invalid or expired session"))?;
        Ok(Self { user, token_hash })
    }
}

pub async fn user_for_token_hash(
    state: &AppState,
    token_hash: Vec<u8>,
) -> anyhow::Result<Option<User>> {
    state
        .db
        .call(move |c| store::session_user(c, &token_hash))
        .await
}

/// Slows down password guessing: after [`LoginThrottle::MAX_FAILURES`] wrong
/// passwords for one username, further attempts are refused until the window ends.
#[derive(Default)]
pub struct LoginThrottle {
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl LoginThrottle {
    pub const MAX_FAILURES: u32 = 10;
    pub const WINDOW: Duration = Duration::from_secs(15 * 60);

    pub fn is_blocked(&self, username: &str) -> bool {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        match failures.get(username) {
            Some((_, since)) if since.elapsed() >= Self::WINDOW => {
                failures.remove(username);
                false
            }
            Some((count, _)) => *count >= Self::MAX_FAILURES,
            None => false,
        }
    }

    pub fn record_failure(&self, username: &str) {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        // Drop stale entries so the map can't grow without bound.
        failures.retain(|_, (_, since)| since.elapsed() < Self::WINDOW);
        failures
            .entry(username.to_owned())
            .or_insert((0, Instant::now()))
            .0 += 1;
    }

    pub fn record_success(&self, username: &str) {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.remove(username);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn passwords_round_trip() {
        let hash = hash_password("correct horse".into()).await.unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(
            verify_password("correct horse".into(), Some(hash.clone()))
                .await
                .unwrap()
        );
        assert!(
            !verify_password("wrong horse".into(), Some(hash))
                .await
                .unwrap()
        );
        assert!(!verify_password("anything".into(), None).await.unwrap());
    }

    #[test]
    fn tokens_and_codes_look_right() {
        let token = new_token();
        assert_eq!(token.len(), 64);
        assert_ne!(token, new_token());
        assert_eq!(token_hash(&token).len(), 32);

        let code = new_invite_code();
        assert_eq!(code.len(), 10);
        assert!(
            code.chars()
                .all(|c| "abcdefghjkmnpqrstuvwxyz23456789".contains(c))
        );
    }

    #[test]
    fn throttle_blocks_after_max_failures() {
        let throttle = LoginThrottle::default();
        for _ in 0..LoginThrottle::MAX_FAILURES {
            assert!(!throttle.is_blocked("bob"));
            throttle.record_failure("bob");
        }
        assert!(throttle.is_blocked("bob"));
        assert!(!throttle.is_blocked("alice"));
        throttle.record_success("bob");
        assert!(!throttle.is_blocked("bob"));
    }
}
