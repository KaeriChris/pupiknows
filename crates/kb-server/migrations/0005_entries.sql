-- 0005: Einträge und Dateiablage.
--
-- Jeder Eintrag gehört zu genau einem Bereich; die Rechte kommen nur vom Bereich.
-- Dateien liegen verschlüsselt unter /data/blobs; hier stehen nur Name (HMAC),
-- Prüfsumme und Größe. Gleiche Dateien teilen sich einen Blob.

CREATE TABLE blobs (
    id         INTEGER PRIMARY KEY,
    name       BLOB    NOT NULL UNIQUE CHECK (length(name) = 32),
    sha256     BLOB    NOT NULL UNIQUE CHECK (length(sha256) = 32),
    size       INTEGER NOT NULL CHECK (size >= 0),
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE entries (
    id         INTEGER PRIMARY KEY,
    space_id   INTEGER NOT NULL REFERENCES spaces (id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('file', 'note', 'card', 'mail')),
    title      TEXT    NOT NULL CHECK (length(title) BETWEEN 1 AND 200),
    blob_id    INTEGER REFERENCES blobs (id) ON DELETE RESTRICT,
    file_name  TEXT    CHECK (file_name IS NULL OR length(file_name) BETWEEN 1 AND 255),
    media_type TEXT    CHECK (media_type IS NULL OR length(media_type) BETWEEN 3 AND 100),
    created_by INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    -- Dateien haben immer einen Blob, andere Arten (vorerst) keinen.
    CHECK ((kind = 'file') = (blob_id IS NOT NULL))
) STRICT;

CREATE INDEX entries_by_space ON entries (space_id, created_at);
CREATE INDEX entries_by_blob ON entries (blob_id);
