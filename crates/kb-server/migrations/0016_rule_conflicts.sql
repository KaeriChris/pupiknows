-- 0016: Widersprüche zwischen Regeln und angehaltene Automatik.
--
-- Setzen mehrere Regeln für einen Eintrag verschiedene Dokumentarten, wird
-- keine gesetzt. Stattdessen stehen hier die beteiligten Regeln, bis jemand
-- entscheidet. Welche Dokumentart eine Regel setzt, steht nur bei der Regel.
CREATE TABLE rule_conflicts (
    entry_id INTEGER NOT NULL REFERENCES entries (id) ON DELETE CASCADE,
    rule_id  INTEGER NOT NULL REFERENCES rules (id) ON DELETE CASCADE,
    PRIMARY KEY (entry_id, rule_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX rule_conflicts_by_rule ON rule_conflicts (rule_id);

-- Die Frage entfällt, sobald jemand anders entschieden hat: Dokumentart
-- gesetzt, Bereich gewechselt, freier Ordner gewählt oder „top secret“.
CREATE TRIGGER rule_conflicts_obsolete
AFTER UPDATE OF space_id, folder_id, doc_type_id, secret ON entries
WHEN NEW.space_id <> OLD.space_id OR NEW.doc_type_id IS NOT NULL OR NEW.secret = 1
    OR EXISTS (SELECT 1 FROM folders WHERE id = NEW.folder_id AND fixed IS NULL)
BEGIN
  DELETE FROM rule_conflicts WHERE entry_id = NEW.id;
END;

-- 1: „top secret“ wurde entfernt. Automatisch gelesen, sortiert oder zerlegt
-- wird erst wieder, wenn jemand „Regeln erneut anwenden“ drückt.
ALTER TABLE entries ADD COLUMN auto_paused INTEGER NOT NULL DEFAULT 0
    CHECK (auto_paused IN (0, 1));
