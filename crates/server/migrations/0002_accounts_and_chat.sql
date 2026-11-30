-- Accounts, sessions, invites, text/voice channels and messages.
-- Timestamps are Unix milliseconds. AUTOINCREMENT guarantees IDs are never
-- reused after a delete, so message IDs are safe to use as sync cursors.

CREATE TABLE users (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    username      TEXT NOT NULL UNIQUE,
    display_name  TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    role          TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    created_at    INTEGER NOT NULL
) STRICT;

-- Only a SHA-256 of each session token is stored, so a leaked database
-- doesn't hand out logins.
CREATE TABLE sessions (
    token_hash BLOB PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX sessions_by_user ON sessions (user_id);

CREATE TABLE invites (
    code       TEXT PRIMARY KEY,
    created_by INTEGER REFERENCES users (id) ON DELETE SET NULL,
    role       TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    uses       INTEGER NOT NULL DEFAULT 0,
    max_uses   INTEGER,
    expires_at INTEGER,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE channels (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL CHECK (kind IN ('text', 'voice')),
    position   INTEGER NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE messages (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id INTEGER NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    author_id  INTEGER NOT NULL REFERENCES users (id),
    content    TEXT NOT NULL,
    reply_to   INTEGER REFERENCES messages (id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    edited_at  INTEGER
) STRICT;

CREATE INDEX messages_by_channel ON messages (channel_id, id);
CREATE INDEX messages_by_reply ON messages (reply_to) WHERE reply_to IS NOT NULL;

INSERT INTO channels (name, kind, position, created_at) VALUES
    ('general', 'text', 0, unixepoch() * 1000),
    ('General', 'voice', 1, unixepoch() * 1000);
