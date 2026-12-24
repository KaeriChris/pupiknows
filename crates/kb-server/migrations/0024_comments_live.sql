-- 0024: Kommentare an Karten und Zähler für die Live-Aktualisierung.

CREATE TABLE card_comments (
    id         INTEGER PRIMARY KEY,
    card_id    INTEGER NOT NULL REFERENCES cards (entry_id) ON DELETE CASCADE,
    -- Ohne Konto bleibt der Kommentar stehen, ändern kann ihn dann niemand mehr.
    author     INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    edited_at  INTEGER,
    body       TEXT    NOT NULL CHECK (length(body) BETWEEN 1 AND 5000)
) STRICT;

CREATE INDEX card_comments_by_card ON card_comments (card_id);
-- Reicht für die Summe in `quota::usage`, ohne die Texte zu lesen.
CREATE INDEX card_comments_by_user ON card_comments (author, card_id, octet_length(body));

-- Kommentare stehen im Suchindex beim Text ihrer Karte. Einen Zeilenumbruch
-- enthält kein Suchwort, er trennt also die einzelnen Texte.
CREATE VIEW search_card_source AS
SELECT k.entry_id,
       kb_fold(k.body) || coalesce(
           (SELECT group_concat(' ' || char(10) || ' ' || kb_fold(m.body), '')
            FROM card_comments m WHERE m.card_id = k.entry_id), '') AS body
FROM cards k;

DROP TRIGGER search_cards_update;
CREATE TRIGGER search_cards_update AFTER UPDATE OF body ON cards
BEGIN
    UPDATE search_notes SET body = (SELECT body FROM search_card_source WHERE entry_id = NEW.entry_id)
    WHERE rowid = NEW.entry_id;
END;
CREATE TRIGGER search_comments_insert AFTER INSERT ON card_comments
BEGIN
    UPDATE search_notes SET body = (SELECT body FROM search_card_source WHERE entry_id = NEW.card_id)
    WHERE rowid = NEW.card_id;
END;
CREATE TRIGGER search_comments_update AFTER UPDATE OF body ON card_comments
BEGIN
    UPDATE search_notes SET body = (SELECT body FROM search_card_source WHERE entry_id = NEW.card_id)
    WHERE rowid = NEW.card_id;
END;
-- Beim Löschen einer Karte gibt es sie hier schon nicht mehr.
CREATE TRIGGER search_comments_delete AFTER DELETE ON card_comments
WHEN EXISTS (SELECT 1 FROM cards WHERE entry_id = OLD.card_id)
BEGIN
    UPDATE search_notes SET body = (SELECT body FROM search_card_source WHERE entry_id = OLD.card_id)
    WHERE rowid = OLD.card_id;
END;

-- Zählt jede Änderung. Offene Seiten erkennen daran, dass sie veraltet sind;
-- `updated_at` reicht dafür nicht, es hat nur ganze Sekunden.
ALTER TABLE boards ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;
ALTER TABLE cards ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;

-- Jede Änderung an Board, Liste, Karte oder Tags setzt eines dieser Daten neu,
-- auch wenn der Wert gleich bleibt.
CREATE TRIGGER boards_revision AFTER UPDATE OF updated_at ON boards
BEGIN
    UPDATE boards SET revision = revision + 1 WHERE id = NEW.id;
END;
CREATE TRIGGER cards_revision AFTER UPDATE OF updated_at ON entries WHEN NEW.kind = 'card'
BEGIN
    UPDATE cards SET revision = revision + 1 WHERE entry_id = NEW.id;
    UPDATE boards SET revision = revision + 1 WHERE id =
        (SELECT l.board_id FROM cards k JOIN board_lists l ON l.id = k.list_id
         WHERE k.entry_id = NEW.id);
END;
-- Zuständige fallen auch ohne Änderung an der Karte weg: wenn jemand den Bereich
-- verlässt oder das Konto gelöscht wird.
CREATE TRIGGER card_members_revision AFTER DELETE ON card_members
BEGIN
    UPDATE cards SET revision = revision + 1 WHERE entry_id = OLD.card_id;
    UPDATE boards SET revision = revision + 1 WHERE id =
        (SELECT l.board_id FROM cards k JOIN board_lists l ON l.id = k.list_id
         WHERE k.entry_id = OLD.card_id);
END;
