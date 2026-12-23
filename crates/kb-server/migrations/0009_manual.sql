-- 0009: Speichern unter und „manuelle Eingabe / top secret“.
--
-- Einträge mit secret = 1 werden normal abgelegt, aber nie maschinell gelesen:
-- kein Textauszug, keine Suche im Inhalt, später kein OCR und keine Regeln auf
-- den Inhalt. Gefunden werden sie nur über die eingegebenen Angaben.

ALTER TABLE entries ADD COLUMN secret INTEGER NOT NULL DEFAULT 0 CHECK (secret IN (0, 1));
ALTER TABLE entries ADD COLUMN sender TEXT CHECK (sender IS NULL OR length(sender) BETWEEN 1 AND 200);
ALTER TABLE entries ADD COLUMN note TEXT CHECK (note IS NULL OR length(note) BETWEEN 1 AND 2000);

-- Text einer Datei, die nur noch geheime Einträge nutzen, ist sofort weg: beim
-- Löschen (auch über Kaskaden von Bereichen und Konten) und beim Setzen des
-- Hakens.
CREATE TRIGGER entries_secret_text_delete AFTER DELETE ON entries
WHEN OLD.blob_id IS NOT NULL
BEGIN
  DELETE FROM texts WHERE blob_id = OLD.blob_id
    AND NOT EXISTS (SELECT 1 FROM entries WHERE blob_id = OLD.blob_id AND secret = 0);
END;
CREATE TRIGGER entries_secret_text_update AFTER UPDATE OF secret, blob_id ON entries
WHEN NEW.secret = 1 AND NEW.blob_id IS NOT NULL
BEGIN
  DELETE FROM texts WHERE blob_id = NEW.blob_id
    AND NOT EXISTS (SELECT 1 FROM entries WHERE blob_id = NEW.blob_id AND secret = 0);
END;

-- Den alten „Eingang“ gibt es nicht mehr: offen ist, was noch nicht
-- eingeordnet ist (filed_at fehlt).
DROP INDEX entries_in_inbox;
ALTER TABLE entries DROP COLUMN inbox;
CREATE INDEX entries_unfiled ON entries (id) WHERE filed_at IS NULL;
