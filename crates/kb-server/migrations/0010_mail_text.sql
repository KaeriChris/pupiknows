-- 0010: Text aus Outlook-Nachrichten: neue Art 'msg' für texts.kind.
--
-- SQLite kann CHECK nicht ändern: Tabelle neu anlegen und umkopieren. Die
-- Trigger aus 0009 nennen `texts`; sie werden dafür kurz entfernt und gleich
-- wieder angelegt (alles in derselben Transaktion).

DROP TRIGGER entries_secret_text_delete;
DROP TRIGGER entries_secret_text_update;

CREATE TABLE texts_new (
    blob_id    INTEGER PRIMARY KEY REFERENCES blobs (id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('text', 'json', 'pdf', 'msg')),
    body       TEXT,
    created_at INTEGER NOT NULL
) STRICT;
INSERT INTO texts_new (blob_id, kind, body, created_at)
    SELECT blob_id, kind, body, created_at FROM texts;
DROP TABLE texts;
ALTER TABLE texts_new RENAME TO texts;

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
