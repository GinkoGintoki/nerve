-- Server-wide key/value settings (server name, etc.).
CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

INSERT INTO settings (key, value) VALUES ('server_name', 'Nerve');
