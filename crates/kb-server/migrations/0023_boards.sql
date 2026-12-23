-- 0023: Boards mit Listen und Karten.
--
-- Ein Board gehört zu einem Bereich; die Rechte kommen nur von dort. Eine Karte
-- ist ein Eintrag der Art `card`, damit Tags und Suche für sie gelten. Ihr
-- Eintrag liegt immer im Bereich des Boards, dafür sorgen die Trigger unten.

CREATE TABLE boards (
    id         INTEGER PRIMARY KEY,
    space_id   INTEGER NOT NULL REFERENCES spaces (id) ON DELETE CASCADE,
    title      TEXT    NOT NULL CHECK (length(title) BETWEEN 1 AND 100),
    created_by INTEGER REFERENCES users (id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    -- Letzte Änderung am Board oder an einer Karte.
    updated_at INTEGER NOT NULL
) STRICT;

CREATE INDEX boards_by_space ON boards (space_id);
CREATE INDEX boards_by_user ON boards (created_by);

CREATE TABLE board_lists (
    id       INTEGER PRIMARY KEY,
    board_id INTEGER NOT NULL REFERENCES boards (id) ON DELETE CASCADE,
    title    TEXT    NOT NULL CHECK (length(title) BETWEEN 1 AND 100),
    -- Reihenfolge von links nach rechts; Lücken sind erlaubt.
    position INTEGER NOT NULL
) STRICT;

CREATE INDEX board_lists_by_board ON board_lists (board_id, position);

CREATE TABLE cards (
    entry_id INTEGER PRIMARY KEY REFERENCES entries (id) ON DELETE CASCADE,
    list_id  INTEGER NOT NULL REFERENCES board_lists (id) ON DELETE CASCADE,
    -- Reihenfolge von oben nach unten; Lücken sind erlaubt.
    position INTEGER NOT NULL,
    -- Fällig am `JJJJ-MM-TT`.
    due_date TEXT    CHECK (due_date IS NULL OR length(due_date) = 10),
    -- Erledigt seit (Unix-Sekunden).
    done_at  INTEGER,
    -- Zählt Änderungen an Titel und Beschreibung, damit niemand still überschreibt.
    version  INTEGER NOT NULL DEFAULT 1,
    -- Wer die Beschreibung zuletzt gespeichert hat; bei dem Konto zählt sie.
    body_by  INTEGER REFERENCES users (id) ON DELETE SET NULL,
    -- Zuletzt, damit Listen den Text nicht mitlesen.
    body     TEXT    NOT NULL DEFAULT '' CHECK (length(body) <= 20000)
) STRICT;

CREATE INDEX cards_by_list ON cards (list_id, position);
-- Reicht für die Summe in `quota::usage`, ohne die Texte zu lesen.
CREATE INDEX cards_by_user ON cards (body_by, entry_id, octet_length(body));

-- Zuständige.
CREATE TABLE card_members (
    card_id INTEGER NOT NULL REFERENCES cards (entry_id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    PRIMARY KEY (card_id, user_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX card_members_by_user ON card_members (user_id);

-- Checkliste, in der Reihenfolge der IDs.
CREATE TABLE card_checks (
    id         INTEGER PRIMARY KEY,
    card_id    INTEGER NOT NULL REFERENCES cards (entry_id) ON DELETE CASCADE,
    text       TEXT    NOT NULL CHECK (length(text) BETWEEN 1 AND 200),
    done       INTEGER NOT NULL DEFAULT 0 CHECK (done IN (0, 1)),
    created_by INTEGER REFERENCES users (id) ON DELETE SET NULL
) STRICT;

CREATE INDEX card_checks_by_card ON card_checks (card_id);
CREATE INDEX card_checks_by_user ON card_checks (created_by, card_id, octet_length(text));

-- Karte und Eintrag gehören zusammen, egal auf welchem Weg eines von beiden
-- verschwindet (Karte, Liste, Board, Bereich, Konto).
CREATE TRIGGER cards_delete_entry AFTER DELETE ON cards
BEGIN
    DELETE FROM entries WHERE id = OLD.entry_id;
END;

CREATE TRIGGER cards_same_space_insert BEFORE INSERT ON cards
WHEN NOT EXISTS (
    SELECT 1 FROM entries e
    JOIN board_lists l ON l.id = NEW.list_id
    JOIN boards b ON b.id = l.board_id
    WHERE e.id = NEW.entry_id AND e.kind = 'card' AND e.space_id = b.space_id)
BEGIN
    SELECT RAISE(ABORT, 'Karte und Board müssen im selben Bereich liegen');
END;

CREATE TRIGGER cards_same_board_update BEFORE UPDATE OF list_id ON cards
WHEN (SELECT board_id FROM board_lists WHERE id = NEW.list_id)
    IS NOT (SELECT board_id FROM board_lists WHERE id = OLD.list_id)
BEGIN
    SELECT RAISE(ABORT, 'Karten bleiben auf ihrem Board');
END;

CREATE TRIGGER cards_keep_space BEFORE UPDATE OF space_id ON entries
WHEN OLD.kind = 'card' AND NEW.space_id IS NOT OLD.space_id
BEGIN
    SELECT RAISE(ABORT, 'Karten wechseln den Bereich nur mit ihrem Board');
END;

-- Wer den Bereich verlässt, ist dort für nichts mehr zuständig.
CREATE TRIGGER card_members_leave AFTER DELETE ON space_members
BEGIN
    DELETE FROM card_members WHERE user_id = OLD.user_id AND card_id IN
        (SELECT id FROM entries WHERE space_id = OLD.space_id AND kind = 'card');
END;

-- Die Beschreibung steht im selben Index wie der Text der Notizen (rowid =
-- entries.id, siehe 0017).
CREATE TRIGGER search_cards_insert AFTER INSERT ON cards
BEGIN
    INSERT INTO search_notes (rowid, body) VALUES (NEW.entry_id, kb_fold(NEW.body));
END;
CREATE TRIGGER search_cards_update AFTER UPDATE OF body ON cards
BEGIN
    UPDATE search_notes SET body = kb_fold(NEW.body) WHERE rowid = NEW.entry_id;
END;
CREATE TRIGGER search_cards_delete AFTER DELETE ON cards
BEGIN
    DELETE FROM search_notes WHERE rowid = OLD.entry_id;
END;
