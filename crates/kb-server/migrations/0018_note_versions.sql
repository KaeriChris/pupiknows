-- 0018: Versionen von Notizen.
--
-- Jede gespeicherte Fassung steht hier vollständig, auch die aktuelle (höchste
-- Nummer). `notes.body` und `entries.title` bleiben der aktuelle Stand. Mit der
-- Notiz verschwinden ihre Versionen. Alte Versionen sind nicht im Suchindex.

CREATE TABLE note_versions (
    id            INTEGER PRIMARY KEY,
    entry_id      INTEGER NOT NULL REFERENCES notes (entry_id) ON DELETE CASCADE,
    number        INTEGER NOT NULL CHECK (number >= 1),
    -- Leer: Konto gelöscht oder unbekannt (Bestand vor dieser Migration).
    saved_by      INTEGER REFERENCES users (id) ON DELETE SET NULL,
    saved_at      INTEGER NOT NULL,
    -- Nummer der Version, auf die zurückgesetzt wurde.
    restored_from INTEGER,
    title         TEXT    NOT NULL CHECK (length(title) BETWEEN 1 AND 200),
    -- Zuletzt, damit Listen den Text nicht mitlesen.
    body          TEXT    NOT NULL CHECK (length(body) <= 200000),
    UNIQUE (entry_id, number)
) STRICT;

CREATE INDEX note_versions_by_user ON note_versions (saved_by);

-- Bestand: der jetzige Stand wird Version 1. Wer zuletzt gespeichert hat, ist
-- nur bekannt, wenn die Notiz seit dem Anlegen unverändert ist.
INSERT INTO note_versions (entry_id, number, saved_by, saved_at, title, body)
SELECT e.id, 1, CASE WHEN e.updated_at = e.created_at THEN e.created_by END,
       e.updated_at, e.title, n.body
FROM notes n JOIN entries e ON e.id = n.entry_id;
