-- 0011: Anhänge aus Outlook-Nachrichten als eigene Einträge.
--
-- `parent_id`: Eintrag ist ein Anhang dieser Nachricht. Wird die Nachricht
-- gelöscht, bleiben die Anhänge als normale Einträge stehen.
-- `parts_done`: Anhänge dieser Nachricht wurden gelöst (oder es ging nicht);
-- kein neuer Versuch.

ALTER TABLE entries ADD COLUMN parent_id INTEGER REFERENCES entries (id) ON DELETE SET NULL;
ALTER TABLE entries ADD COLUMN parts_done INTEGER NOT NULL DEFAULT 0 CHECK (parts_done IN (0, 1));
CREATE INDEX entries_parent ON entries (parent_id) WHERE parent_id IS NOT NULL;
