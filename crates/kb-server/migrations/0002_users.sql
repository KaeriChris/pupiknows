-- 0002: Benutzer, Sitzungen und Anmeldeprotokoll.

CREATE TABLE users (
    id                  INTEGER PRIMARY KEY,
    username            TEXT    NOT NULL UNIQUE CHECK (length(username) BETWEEN 3 AND 32),
    display_name        TEXT    NOT NULL CHECK (length(display_name) BETWEEN 1 AND 64),
    password_hash       TEXT    NOT NULL CHECK (length(password_hash) BETWEEN 20 AND 256),
    is_admin            INTEGER NOT NULL DEFAULT 0 CHECK (is_admin IN (0, 1)),
    disabled            INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1)),
    created_at          INTEGER NOT NULL,
    password_changed_at INTEGER NOT NULL
) STRICT;

-- Nur der SHA-256-Hash des Tokens wird gespeichert (ASVS 7.2).
CREATE TABLE sessions (
    token_hash BLOB    PRIMARY KEY NOT NULL CHECK (length(token_hash) = 32),
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    csrf_token BLOB    NOT NULL CHECK (length(csrf_token) = 32),
    created_at INTEGER NOT NULL,
    last_seen  INTEGER NOT NULL,
    client_ip  TEXT    NOT NULL CHECK (length(client_ip) <= 64),
    user_agent TEXT    NOT NULL CHECK (length(user_agent) <= 200)
) STRICT, WITHOUT ROWID;

CREATE INDEX sessions_by_user ON sessions (user_id);

-- Anmeldeversuche für bekannte Konten, damit Benutzer sie sehen (ASVS 6.3.5).
CREATE TABLE login_attempts (
    id        INTEGER PRIMARY KEY,
    user_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    at        INTEGER NOT NULL,
    client_ip TEXT    NOT NULL CHECK (length(client_ip) <= 64),
    success   INTEGER NOT NULL CHECK (success IN (0, 1))
) STRICT;

CREATE INDEX login_attempts_by_user ON login_attempts (user_id, at);
