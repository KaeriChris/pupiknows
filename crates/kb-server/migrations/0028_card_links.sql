-- 0028: Karten mit Notizen und Dateien verknüpfen.
--
-- Eine Verknüpfung gibt keine Rechte: Karte und Ziel können in verschiedenen
-- Bereichen liegen, und jede Seite zeigt die andere nur, wenn man sie lesen darf.

CREATE TABLE card_links (
    card_id  INTEGER NOT NULL REFERENCES cards (entry_id) ON DELETE CASCADE,
    -- Notiz oder Datei.
    entry_id INTEGER NOT NULL REFERENCES entries (id) ON DELETE CASCADE,
    PRIMARY KEY (card_id, entry_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX card_links_by_entry ON card_links (entry_id);

CREATE TRIGGER card_links_target BEFORE INSERT ON card_links
WHEN NOT EXISTS (SELECT 1 FROM entries WHERE id = NEW.entry_id AND kind IN ('note', 'file'))
BEGIN
    SELECT RAISE(ABORT, 'Verknüpfen lassen sich nur Notizen und Dateien');
END;

-- Offene Karten und Boards erfahren, dass eine verknüpfte Notiz oder Datei
-- umbenannt, verschoben oder gelöscht wurde. Das gilt nur, wenn sie im Bereich der
-- Karte liegt oder lag: Sonst verriete die Meldung etwas an Leser der Karte, die
-- das Ziel gar nicht sehen dürfen.
CREATE VIEW card_link_places AS
SELECT x.entry_id, x.card_id, l.board_id, e.space_id
FROM card_links x JOIN entries e ON e.id = x.card_id
JOIN cards k ON k.entry_id = x.card_id JOIN board_lists l ON l.id = k.list_id;

CREATE TRIGGER card_links_changed AFTER UPDATE OF title, space_id ON entries
WHEN NEW.kind IN ('note', 'file')
    AND (NEW.title IS NOT OLD.title OR NEW.space_id IS NOT OLD.space_id)
BEGIN
    UPDATE cards SET revision = revision + 1 WHERE entry_id IN
        (SELECT card_id FROM card_link_places
         WHERE entry_id = NEW.id AND space_id IN (OLD.space_id, NEW.space_id));
    UPDATE boards SET revision = revision + 1 WHERE id IN
        (SELECT board_id FROM card_link_places
         WHERE entry_id = NEW.id AND space_id IN (OLD.space_id, NEW.space_id));
END;

CREATE TRIGGER card_links_target_gone BEFORE DELETE ON entries
WHEN OLD.kind IN ('note', 'file')
BEGIN
    UPDATE cards SET revision = revision + 1 WHERE entry_id IN
        (SELECT card_id FROM card_link_places
         WHERE entry_id = OLD.id AND space_id = OLD.space_id);
    UPDATE boards SET revision = revision + 1 WHERE id IN
        (SELECT board_id FROM card_link_places
         WHERE entry_id = OLD.id AND space_id = OLD.space_id);
END;
