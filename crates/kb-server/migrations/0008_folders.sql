-- 0008: Dokumentarten und Ordner.
--
-- Dokumentarten pflegt nur der Admin. Ordner gehören zu einem Bereich und
-- bilden einen Baum. Feste Ordner entstehen automatisch nach der Grundstruktur
-- (Standard: Dokumentart › Jahr); ihr Name kommt aus der Dokumentart bzw. dem
-- Jahr, nicht aus der Tabelle. Freie Ordner legen Benutzer darunter an.

CREATE TABLE doc_types (
    id         INTEGER PRIMARY KEY,
    name       TEXT    NOT NULL UNIQUE COLLATE NOCASE CHECK (length(name) BETWEEN 1 AND 64),
    created_at INTEGER NOT NULL
) STRICT;

INSERT INTO doc_types (name, created_at) VALUES
    ('Rechnung', unixepoch()),
    ('Vertrag', unixepoch()),
    ('Brief', unixepoch()),
    ('Bescheid', unixepoch()),
    ('Sonstiges', unixepoch());

CREATE TABLE folders (
    id         INTEGER PRIMARY KEY,
    space_id   INTEGER NOT NULL REFERENCES spaces (id) ON DELETE CASCADE,
    -- Kaskade nur, damit das Löschen eines Bereichs geht; der Code löscht nur leere Ordner.
    parent_id  INTEGER REFERENCES folders (id) ON DELETE CASCADE,
    -- Fester Ordner: 'type' (fixed_ref = Dokumentart, NULL = ohne) oder 'year'.
    fixed      TEXT    CHECK (fixed IS NULL OR fixed IN ('type', 'year')),
    fixed_ref  INTEGER,
    -- Nur freie Ordner haben einen Namen.
    name       TEXT    CHECK (name IS NULL OR length(name) BETWEEN 1 AND 64),
    created_by INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    CHECK ((fixed IS NULL) = (name IS NOT NULL)),
    CHECK (fixed IS NOT NULL OR fixed_ref IS NULL),
    CHECK (fixed IS NOT 'year' OR fixed_ref BETWEEN 1 AND 9999)
) STRICT;

-- Je Ebene jeder Name bzw. jeder feste Wert nur einmal (NULL-Eltern als 0).
CREATE UNIQUE INDEX folders_free_name
    ON folders (space_id, coalesce(parent_id, 0), name COLLATE NOCASE) WHERE fixed IS NULL;
CREATE UNIQUE INDEX folders_fixed_value
    ON folders (space_id, coalesce(parent_id, 0), fixed, coalesce(fixed_ref, 0)) WHERE fixed IS NOT NULL;
CREATE INDEX folders_by_parent ON folders (parent_id);

-- Eine Dokumentart, die noch als Ordner dient, lässt sich nicht löschen.
CREATE TRIGGER doc_types_in_use
BEFORE DELETE ON doc_types
WHEN EXISTS (SELECT 1 FROM folders WHERE fixed = 'type' AND fixed_ref = old.id)
BEGIN
    SELECT RAISE(ABORT, 'doc type in use');
END;

ALTER TABLE entries ADD COLUMN doc_type_id INTEGER REFERENCES doc_types (id) ON DELETE RESTRICT;
-- Datum des Dokuments (JJJJ-MM-TT), sonst gilt das Ablagedatum.
ALTER TABLE entries ADD COLUMN doc_date TEXT
    CHECK (doc_date IS NULL OR (length(doc_date) = 10 AND doc_date GLOB '[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9]'));
-- Ordner; NULL: direkt im Bereich.
ALTER TABLE entries ADD COLUMN folder_id INTEGER REFERENCES folders (id) ON DELETE SET NULL;
-- Wann eingeordnet; NULL: noch nicht eingeordnet.
ALTER TABLE entries ADD COLUMN filed_at INTEGER;
CREATE INDEX entries_by_folder ON entries (folder_id);
