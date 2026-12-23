-- 0014: Regeln je Bereich.
--
-- Regeln laufen beim einmaligen Lesen nach dem Hochladen (nie bei
-- „top secret“) und setzen Tags und Dokumentart. Der gelesene Text wird
-- danach verworfen; gespeichert wird er nur mit Inhaltssuche (texts).

CREATE TABLE rules (
    id          INTEGER PRIMARY KEY,
    space_id    INTEGER NOT NULL REFERENCES spaces (id) ON DELETE CASCADE,
    name        TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    enabled     INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    -- Bedingung auf den Inhalt: keine, ein Wort, alle Wörter, genauer Wortlaut, Regex.
    match_kind  TEXT    NOT NULL CHECK (match_kind IN ('none', 'any', 'all', 'exact', 'regex')),
    pattern     TEXT    NOT NULL DEFAULT '' CHECK (length(pattern) <= 500),
    file_type   TEXT    CHECK (file_type IN ('pdf', 'text', 'json', 'msg', 'image')),
    name_has    TEXT    CHECK (length(name_has) BETWEEN 1 AND 200),
    sender_has  TEXT    CHECK (length(sender_has) BETWEEN 1 AND 200),
    -- Aktionen: Tags (Komma-Liste, geprüft wie beim Hochladen) und Dokumentart.
    add_tags    TEXT    NOT NULL DEFAULT '' CHECK (length(add_tags) <= 1600),
    doc_type_id INTEGER REFERENCES doc_types (id) ON DELETE SET NULL,
    created_by  INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
) STRICT;
CREATE INDEX rules_by_space ON rules (space_id, id);

-- 0: Regeln für diesen Eintrag stehen noch aus. Bestehende gelten als erledigt.
ALTER TABLE entries ADD COLUMN rules_done INTEGER NOT NULL DEFAULT 0 CHECK (rules_done IN (0, 1));
UPDATE entries SET rules_done = 1;
CREATE INDEX entries_rules_open ON entries (id) WHERE rules_done = 0;
