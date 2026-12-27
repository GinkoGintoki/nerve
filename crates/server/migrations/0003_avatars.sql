-- Pictures people chose for themselves. `users.avatar` names the current one
-- (a hash of it), so the apps know when to fetch a new one.
ALTER TABLE users ADD COLUMN avatar TEXT;

CREATE TABLE avatars (
    user_id INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    picture BLOB NOT NULL
) STRICT;
