-- 0027: Bekannte Geräte und erneute Passwortabfrage für die Verwaltung.

-- Browser, in denen sich ein Konto schon einmal angemeldet hat. Sie haben bei der
-- Anmeldung eine eigene Bremse, damit Fehlversuche anderer sie nicht aufhalten.
CREATE TABLE login_devices (
    -- Unter dieser Nummer zählt die Bremse. Sie bleibt, wenn das Token wechselt.
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    -- SHA-256 des Cookies.
    token_hash BLOB    NOT NULL CHECK (length(token_hash) = 32),
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    last_used  INTEGER NOT NULL,
    UNIQUE (token_hash, user_id)
) STRICT;

CREATE INDEX login_devices_by_user ON login_devices (user_id, last_used);

-- Wann in dieser Sitzung zuletzt das Passwort eingegeben wurde.
ALTER TABLE sessions ADD COLUMN confirmed_at INTEGER NOT NULL DEFAULT 0;
