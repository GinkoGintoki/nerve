-- Pictures in messages. The files themselves lie in the folder `pictures`
-- next to the database, named by `id`.
CREATE TABLE pictures (
    id         TEXT PRIMARY KEY,
    owner_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- Empty until the message is sent.
    message_id INTEGER REFERENCES messages (id) ON DELETE CASCADE,
    place      INTEGER NOT NULL DEFAULT 0,
    name       TEXT NOT NULL,
    format     TEXT NOT NULL,
    size       INTEGER NOT NULL,
    -- 0 if there's no smaller copy for the chat.
    small_size INTEGER NOT NULL DEFAULT 0,
    width      INTEGER NOT NULL,
    height     INTEGER NOT NULL,
    moves      INTEGER NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE INDEX pictures_by_message ON pictures (message_id, place);
CREATE INDEX pictures_waiting ON pictures (owner_id) WHERE message_id IS NULL;

-- Whatever deletes a picture (its message, or the whole channel), the server
-- still has to remove the files.
CREATE TABLE deleted_pictures (
    id TEXT PRIMARY KEY
) STRICT;

CREATE TRIGGER pictures_deleted AFTER DELETE ON pictures BEGIN
    INSERT OR IGNORE INTO deleted_pictures (id) VALUES (old.id);
END;
