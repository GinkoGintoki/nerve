//! Synchronous SQL queries, one function per operation.
//!
//! These run inside [`crate::db::Db::call`], i.e. on the blocking thread pool.
//! Permission checks live in the API handlers, not here.

use std::time::{SystemTime, UNIX_EPOCH};

use nerve_proto::{
    Channel, ChannelId, ChannelKind, Invite, Message, MessageId, Role, User, UserId,
};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Params, Row, params};

use crate::characters::Character;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// True when `err` is a UNIQUE/PRIMARY KEY violation.
pub fn is_unique_violation(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    ) && err.to_string().contains("UNIQUE")
}

/// Run an `INSERT/UPDATE ... RETURNING` statement and return its (single) row.
///
/// Don't use `query_row` for these: it stops after the first row and resets the
/// statement, which still commits, but SQLite only runs its automatic WAL
/// checkpoint when a statement steps to completion, so the WAL would grow forever.
fn write_returning<T>(
    c: &Connection,
    sql: &str,
    params: impl Params,
    map: impl FnOnce(&Row) -> rusqlite::Result<T>,
) -> rusqlite::Result<Option<T>> {
    let mut stmt = c.prepare_cached(sql)?;
    let mut rows = stmt.query(params)?;
    let first = match rows.next()? {
        Some(row) => Some(map(row)?),
        None => None,
    };
    while rows.next()?.is_some() {}
    Ok(first)
}

/// [`write_returning`] for statements that always produce a row, like `INSERT`.
fn write_returning_one<T>(
    c: &Connection,
    sql: &str,
    params: impl Params,
    map: impl FnOnce(&Row) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    write_returning(c, sql, params, map)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

fn bad_column(index: usize, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Text,
        format!("unexpected value {value:?}").into(),
    )
}

fn role_at(row: &Row, index: usize) -> rusqlite::Result<Role> {
    let value: String = row.get(index)?;
    Role::parse(&value).ok_or_else(|| bad_column(index, &value))
}

// ---------------------------------------------------------------------------
// Users and sessions

/// The last two: their own picture, and the one this server gives them if it
/// has a set of [characters](crate::characters). They're handed out in turn.
const USER_COLUMNS: &str = "users.id, users.username, users.display_name, users.role,
     users.created_at, users.avatar, (SELECT name FROM temp.characters
         WHERE place = (users.id - 1) % (SELECT count(*) FROM temp.characters))";

fn user_from_row(row: &Row) -> rusqlite::Result<User> {
    let own: Option<String> = row.get(5)?;
    let given: Option<String> = row.get(6)?;
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        display_name: row.get(2)?,
        role: role_at(row, 3)?,
        created_at: row.get(4)?,
        avatar_given: own.is_none() && given.is_some(),
        avatar: own.or(given),
    })
}

pub fn user_count(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("SELECT count(*) FROM users", [], |r| r.get(0))
}

pub fn user(c: &Connection, id: UserId) -> rusqlite::Result<Option<User>> {
    c.query_row(
        &format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1"),
        [id],
        user_from_row,
    )
    .optional()
}

pub fn users(c: &Connection) -> rusqlite::Result<Vec<User>> {
    let mut stmt = c.prepare_cached(&format!("SELECT {USER_COLUMNS} FROM users ORDER BY id"))?;
    stmt.query_map([], user_from_row)?.collect()
}

/// The user plus their stored password hash, for login.
pub fn user_with_password(
    c: &Connection,
    username: &str,
) -> rusqlite::Result<Option<(User, String)>> {
    c.query_row(
        &format!("SELECT {USER_COLUMNS}, password_hash FROM users WHERE username = ?1"),
        [username],
        |r| Ok((user_from_row(r)?, r.get("password_hash")?)),
    )
    .optional()
}

pub fn insert_user(
    c: &Connection,
    username: &str,
    display_name: &str,
    password_hash: &str,
    role: Role,
) -> rusqlite::Result<User> {
    write_returning_one(
        c,
        &format!(
            "INSERT INTO users (username, display_name, password_hash, role, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING {USER_COLUMNS}"
        ),
        params![
            username,
            display_name,
            password_hash,
            role.as_str(),
            now_ms()
        ],
        user_from_row,
    )
}

pub fn set_display_name(c: &Connection, id: UserId, name: &str) -> rusqlite::Result<Option<User>> {
    write_returning(
        c,
        &format!("UPDATE users SET display_name = ?2 WHERE id = ?1 RETURNING {USER_COLUMNS}"),
        params![id, name],
        user_from_row,
    )
}

pub fn set_role(c: &Connection, id: UserId, role: Role) -> rusqlite::Result<Option<User>> {
    write_returning(
        c,
        &format!("UPDATE users SET role = ?2 WHERE id = ?1 RETURNING {USER_COLUMNS}"),
        params![id, role.as_str()],
        user_from_row,
    )
}

/// Replace or remove someone's picture; it comes with its name.
pub fn set_avatar(
    c: &mut Connection,
    id: UserId,
    avatar: Option<(&str, &[u8])>,
) -> rusqlite::Result<Option<User>> {
    let tx = c.transaction()?;
    let (name, picture) = avatar.unzip();
    match picture {
        Some(picture) => tx.execute(
            "INSERT INTO avatars (user_id, picture) VALUES (?1, ?2)
             ON CONFLICT (user_id) DO UPDATE SET picture = excluded.picture",
            params![id, picture],
        )?,
        None => tx.execute("DELETE FROM avatars WHERE user_id = ?1", [id])?,
    };
    let user = write_returning(
        &tx,
        &format!("UPDATE users SET avatar = ?2 WHERE id = ?1 RETURNING {USER_COLUMNS}"),
        params![id, name],
        user_from_row,
    )?;
    tx.commit()?;
    Ok(user)
}

/// Someone's picture, if it still has this name.
pub fn avatar(c: &Connection, id: UserId, name: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    c.prepare_cached(
        "SELECT a.picture FROM avatars a JOIN users u ON u.id = a.user_id
         WHERE u.id = ?1 AND u.avatar = ?2
         UNION ALL SELECT picture FROM temp.characters WHERE name = ?2",
    )?
    .query_row(params![id, name], |r| r.get(0))
    .optional()
}

/// What people without their own picture get from now on. It's forgotten when
/// the server stops.
pub fn set_characters(c: &mut Connection, set: &[Character]) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    tx.execute("DELETE FROM temp.characters", [])?;
    for (place, character) in set.iter().enumerate() {
        tx.execute(
            "INSERT INTO temp.characters (place, name, picture) VALUES (?1, ?2, ?3)",
            params![place as i64, character.name, character.picture],
        )?;
    }
    tx.commit()
}

pub fn insert_session(c: &Connection, token_hash: &[u8], user_id: UserId) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO sessions (token_hash, user_id, created_at) VALUES (?1, ?2, ?3)",
        params![token_hash, user_id, now_ms()],
    )
    .map(drop)
}

pub fn session_user(c: &Connection, token_hash: &[u8]) -> rusqlite::Result<Option<User>> {
    c.prepare_cached(&format!(
        "SELECT {USER_COLUMNS} FROM sessions s JOIN users ON users.id = s.user_id
         WHERE s.token_hash = ?1"
    ))?
    .query_row([token_hash], user_from_row)
    .optional()
}

pub fn delete_session(c: &Connection, token_hash: &[u8]) -> rusqlite::Result<()> {
    c.execute("DELETE FROM sessions WHERE token_hash = ?1", [token_hash])
        .map(drop)
}

// ---------------------------------------------------------------------------
// Invites

const INVITE_COLUMNS: &str = "code, created_by, role, uses, max_uses, expires_at, created_at";

fn invite_from_row(row: &Row) -> rusqlite::Result<Invite> {
    Ok(Invite {
        code: row.get(0)?,
        created_by: row.get(1)?,
        role: role_at(row, 2)?,
        uses: row.get(3)?,
        max_uses: row.get(4)?,
        expires_at: row.get(5)?,
        created_at: row.get(6)?,
    })
}

pub fn insert_invite(
    c: &Connection,
    code: &str,
    created_by: Option<UserId>,
    role: Role,
    max_uses: Option<i64>,
    expires_at: Option<i64>,
) -> rusqlite::Result<Invite> {
    write_returning_one(
        c,
        &format!(
            "INSERT INTO invites (code, created_by, role, max_uses, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING {INVITE_COLUMNS}"
        ),
        params![
            code,
            created_by,
            role.as_str(),
            max_uses,
            expires_at,
            now_ms()
        ],
        invite_from_row,
    )
}

pub fn invites(c: &Connection) -> rusqlite::Result<Vec<Invite>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {INVITE_COLUMNS} FROM invites WHERE role != 'owner' ORDER BY created_at DESC"
    ))?;
    stmt.query_map([], invite_from_row)?.collect()
}

/// An invite that can still be used right now.
pub fn usable_invite(c: &Connection, code: &str) -> rusqlite::Result<Option<Invite>> {
    c.query_row(
        &format!(
            "SELECT {INVITE_COLUMNS} FROM invites WHERE code = ?1
               AND (max_uses IS NULL OR uses < max_uses)
               AND (expires_at IS NULL OR expires_at > ?2)"
        ),
        params![code, now_ms()],
        invite_from_row,
    )
    .optional()
}

/// Atomically check that an invite is usable and count one use of it.
pub fn consume_invite(c: &Connection, code: &str) -> rusqlite::Result<Option<Invite>> {
    write_returning(
        c,
        &format!(
            "UPDATE invites SET uses = uses + 1 WHERE code = ?1
               AND (max_uses IS NULL OR uses < max_uses)
               AND (expires_at IS NULL OR expires_at > ?2)
             RETURNING {INVITE_COLUMNS}"
        ),
        params![code, now_ms()],
        invite_from_row,
    )
}

pub fn delete_invite(c: &Connection, code: &str) -> rusqlite::Result<bool> {
    Ok(c.execute(
        "DELETE FROM invites WHERE code = ?1 AND role != 'owner'",
        [code],
    )? > 0)
}

/// Replace any previous owner invite with a fresh single-use one.
pub fn reset_owner_invite(c: &mut Connection, code: &str) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    tx.execute("DELETE FROM invites WHERE role = 'owner'", [])?;
    insert_invite(&tx, code, None, Role::Owner, Some(1), None)?;
    tx.commit()
}

// ---------------------------------------------------------------------------
// Channels

const CHANNEL_COLUMNS: &str = "id, name, kind, position";

fn channel_from_row(row: &Row) -> rusqlite::Result<Channel> {
    let kind: String = row.get(2)?;
    Ok(Channel {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: ChannelKind::parse(&kind).ok_or_else(|| bad_column(2, &kind))?,
        position: row.get(3)?,
    })
}

pub fn channels(c: &Connection) -> rusqlite::Result<Vec<Channel>> {
    let mut stmt = c.prepare_cached(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channels ORDER BY position, id"
    ))?;
    stmt.query_map([], channel_from_row)?.collect()
}

pub fn channel(c: &Connection, id: ChannelId) -> rusqlite::Result<Option<Channel>> {
    c.prepare_cached(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channels WHERE id = ?1"
    ))?
    .query_row([id], channel_from_row)
    .optional()
}

/// New channels go to the end of the list.
pub fn insert_channel(c: &Connection, name: &str, kind: ChannelKind) -> rusqlite::Result<Channel> {
    write_returning_one(
        c,
        &format!(
            "INSERT INTO channels (name, kind, position, created_at)
             VALUES (?1, ?2, (SELECT coalesce(max(position), -1) + 1 FROM channels), ?3)
             RETURNING {CHANNEL_COLUMNS}"
        ),
        params![name, kind.as_str(), now_ms()],
        channel_from_row,
    )
}

pub fn update_channel(
    c: &Connection,
    id: ChannelId,
    name: Option<&str>,
    position: Option<i64>,
) -> rusqlite::Result<Option<Channel>> {
    write_returning(
        c,
        &format!(
            "UPDATE channels SET name = coalesce(?2, name), position = coalesce(?3, position)
             WHERE id = ?1 RETURNING {CHANNEL_COLUMNS}"
        ),
        params![id, name, position],
        channel_from_row,
    )
}

pub fn delete_channel(c: &Connection, id: ChannelId) -> rusqlite::Result<bool> {
    Ok(c.execute("DELETE FROM channels WHERE id = ?1", [id])? > 0)
}

// ---------------------------------------------------------------------------
// Messages

const MESSAGE_COLUMNS: &str = "id, channel_id, author_id, content, reply_to, created_at, edited_at";

fn message_from_row(row: &Row) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        channel_id: row.get(1)?,
        author_id: row.get(2)?,
        content: row.get(3)?,
        reply_to: row.get(4)?,
        created_at: row.get(5)?,
        edited_at: row.get(6)?,
    })
}

pub fn message(c: &Connection, id: MessageId) -> rusqlite::Result<Option<Message>> {
    c.prepare_cached(&format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1"
    ))?
    .query_row([id], message_from_row)
    .optional()
}

pub fn insert_message(
    c: &Connection,
    channel_id: ChannelId,
    author_id: UserId,
    content: &str,
    reply_to: Option<MessageId>,
) -> rusqlite::Result<Message> {
    write_returning_one(
        c,
        &format!(
            "INSERT INTO messages (channel_id, author_id, content, reply_to, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING {MESSAGE_COLUMNS}"
        ),
        params![channel_id, author_id, content, reply_to, now_ms()],
        message_from_row,
    )
}

/// Which slice of a channel's history to load.
#[derive(Debug, Clone, Copy)]
pub enum Page {
    /// The newest messages.
    Latest,
    /// Messages older than this ID (scrolling up).
    Before(MessageId),
    /// Messages newer than this ID (catching up after a reconnect).
    After(MessageId),
}

/// Up to `limit` messages, always returned oldest first.
pub fn messages(
    c: &Connection,
    channel_id: ChannelId,
    page: Page,
    limit: u32,
) -> rusqlite::Result<Vec<Message>> {
    let (filter, order, cursor) = match page {
        Page::Latest => ("", "DESC", None),
        Page::Before(id) => ("AND id < ?3", "DESC", Some(id)),
        Page::After(id) => ("AND id > ?3", "ASC", Some(id)),
    };
    let sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages WHERE channel_id = ?1 {filter}
         ORDER BY id {order} LIMIT ?2"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let rows = match cursor {
        Some(cursor) => stmt.query_map(params![channel_id, limit, cursor], message_from_row)?,
        None => stmt.query_map(params![channel_id, limit], message_from_row)?,
    };
    let mut list = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if order == "DESC" {
        list.reverse();
    }
    Ok(list)
}

pub fn edit_message(
    c: &Connection,
    id: MessageId,
    content: &str,
) -> rusqlite::Result<Option<Message>> {
    write_returning(
        c,
        &format!(
            "UPDATE messages SET content = ?2, edited_at = ?3 WHERE id = ?1 RETURNING {MESSAGE_COLUMNS}"
        ),
        params![id, content, now_ms()],
        message_from_row,
    )
}

pub fn delete_message(c: &Connection, id: MessageId) -> rusqlite::Result<bool> {
    Ok(c.execute("DELETE FROM messages WHERE id = ?1", [id])? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    /// Regression: `RETURNING` writes once skipped WAL checkpoints entirely, so
    /// 2000 chat messages left a 26 MB WAL and an empty main database file.
    #[tokio::test]
    async fn returning_writes_keep_the_wal_small() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nerve.db");
        let db = Db::open(&path).unwrap();
        let user = db
            .call(|c| insert_user(c, "u", "u", "hash", Role::Member))
            .await
            .unwrap();
        for i in 0..3000 {
            db.call(move |c| {
                let msg = insert_message(
                    c,
                    1,
                    user.id,
                    &format!("message {i} {}", "x".repeat(500)),
                    None,
                )?;
                edit_message(c, msg.id, "edited")
            })
            .await
            .unwrap();
        }
        let wal = std::fs::metadata(dir.path().join("nerve.db-wal"))
            .unwrap()
            .len();
        let main = std::fs::metadata(&path).unwrap().len();
        assert!(wal < 8 << 20, "WAL grew to {wal} bytes (main db {main})");
        // Edited messages are tiny, so the data itself is ~200 KB; an
        // un-checkpointed main file would still be its initial 4 KB.
        assert!(
            main > 64 << 10,
            "nothing checkpointed into main db ({main} bytes)"
        );
    }
}
