-- 0013: Lesemodi und Tags.
--
-- Text einer Datei wird nur noch gespeichert, wenn für mindestens einen
-- Eintrag mit ihr die Inhaltssuche aktiviert ist und er nicht „top secret“ ist.
-- Standard ist aus. Bisher gespeicherte Texte entfallen (noch kein Altbestand).

ALTER TABLE entries ADD COLUMN content_search INTEGER NOT NULL DEFAULT 0
    CHECK (content_search IN (0, 1));

DROP TRIGGER entries_secret_text_delete;
DROP TRIGGER entries_secret_text_update;

CREATE TRIGGER entries_text_delete AFTER DELETE ON entries
WHEN OLD.blob_id IS NOT NULL
BEGIN
  DELETE FROM texts WHERE blob_id = OLD.blob_id
    AND NOT EXISTS (SELECT 1 FROM entries WHERE blob_id = OLD.blob_id
                    AND secret = 0 AND content_search = 1);
END;
CREATE TRIGGER entries_text_update AFTER UPDATE OF secret, content_search, blob_id ON entries
WHEN NEW.blob_id IS NOT NULL AND (NEW.secret = 1 OR NEW.content_search = 0)
BEGIN
  DELETE FROM texts WHERE blob_id = NEW.blob_id
    AND NOT EXISTS (SELECT 1 FROM entries WHERE blob_id = NEW.blob_id
                    AND secret = 0 AND content_search = 1);
END;

DELETE FROM texts;

-- Tags gehören zum Eintrag; es gibt keine bereichsübergreifende Tag-Liste,
-- damit niemand Tags aus fremden Bereichen sieht.
CREATE TABLE entry_tags (
    entry_id INTEGER NOT NULL REFERENCES entries (id) ON DELETE CASCADE,
    -- Vergleichsschlüssel: in Rust kleingeschrieben (Unicode), weil NOCASE nur
    -- ASCII faltet; „Ärger“ und „ärger“ sind derselbe Tag.
    key      TEXT    NOT NULL CHECK (length(key) BETWEEN 1 AND 200),
    -- Schreibweise wie eingegeben.
    tag      TEXT    NOT NULL CHECK (length(tag) BETWEEN 1 AND 50),
    PRIMARY KEY (entry_id, key)
) STRICT, WITHOUT ROWID;
CREATE INDEX entry_tags_by_key ON entry_tags (key, entry_id);
