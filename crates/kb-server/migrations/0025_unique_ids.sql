-- 0025: Nummern werden nie wieder vergeben.
--
-- SQLite gibt sonst die höchste Nummer nach dem Löschen noch einmal aus. Eine
-- Seite, die noch offen ist, träfe dann mit ihrem Formular etwas ganz anderes.
--
-- `last_ids` merkt sich je Tabelle die höchste Nummer, die es je gab. Wer etwas
-- anlegt, nimmt die nächste:
--     INSERT INTO entries (id, …)
--     VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'entries'), …)
-- Vergisst das jemand, lehnt der Trigger eine schon benutzte Nummer ab.

CREATE TABLE last_ids (
    name TEXT    PRIMARY KEY NOT NULL,
    id   INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

INSERT INTO last_ids (name, id)
SELECT 'users', coalesce(max(id), 0) FROM users
UNION ALL SELECT 'spaces', coalesce(max(id), 0) FROM spaces
UNION ALL SELECT 'blobs', coalesce(max(id), 0) FROM blobs
UNION ALL SELECT 'entries', coalesce(max(id), 0) FROM entries
UNION ALL SELECT 'doc_types', coalesce(max(id), 0) FROM doc_types
UNION ALL SELECT 'folders', coalesce(max(id), 0) FROM folders
UNION ALL SELECT 'rules', coalesce(max(id), 0) FROM rules
UNION ALL SELECT 'search_views', coalesce(max(id), 0) FROM search_views
UNION ALL SELECT 'boards', coalesce(max(id), 0) FROM boards
UNION ALL SELECT 'board_lists', coalesce(max(id), 0) FROM board_lists
UNION ALL SELECT 'card_checks', coalesce(max(id), 0) FROM card_checks
UNION ALL SELECT 'card_comments', coalesce(max(id), 0) FROM card_comments;

-- Wie in 0004, mit ausdrücklicher Nummer.
DROP TRIGGER users_private_space;
CREATE TRIGGER users_private_space
AFTER INSERT ON users
BEGIN
    INSERT INTO spaces (id, kind, owner_id, name, created_at)
    VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'spaces'),
            'private', NEW.id, 'Privat', NEW.created_at);
END;

CREATE TRIGGER users_new_id AFTER INSERT ON users
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'users');
    UPDATE last_ids SET id = NEW.id WHERE name = 'users';
END;

CREATE TRIGGER spaces_new_id AFTER INSERT ON spaces
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'spaces');
    UPDATE last_ids SET id = NEW.id WHERE name = 'spaces';
END;

CREATE TRIGGER blobs_new_id AFTER INSERT ON blobs
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'blobs');
    UPDATE last_ids SET id = NEW.id WHERE name = 'blobs';
END;

CREATE TRIGGER entries_new_id AFTER INSERT ON entries
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'entries');
    UPDATE last_ids SET id = NEW.id WHERE name = 'entries';
END;

CREATE TRIGGER doc_types_new_id AFTER INSERT ON doc_types
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'doc_types');
    UPDATE last_ids SET id = NEW.id WHERE name = 'doc_types';
END;

CREATE TRIGGER folders_new_id AFTER INSERT ON folders
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'folders');
    UPDATE last_ids SET id = NEW.id WHERE name = 'folders';
END;

CREATE TRIGGER rules_new_id AFTER INSERT ON rules
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'rules');
    UPDATE last_ids SET id = NEW.id WHERE name = 'rules';
END;

CREATE TRIGGER search_views_new_id AFTER INSERT ON search_views
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'search_views');
    UPDATE last_ids SET id = NEW.id WHERE name = 'search_views';
END;

CREATE TRIGGER boards_new_id AFTER INSERT ON boards
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'boards');
    UPDATE last_ids SET id = NEW.id WHERE name = 'boards';
END;

CREATE TRIGGER board_lists_new_id AFTER INSERT ON board_lists
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'board_lists');
    UPDATE last_ids SET id = NEW.id WHERE name = 'board_lists';
END;

CREATE TRIGGER card_checks_new_id AFTER INSERT ON card_checks
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'card_checks');
    UPDATE last_ids SET id = NEW.id WHERE name = 'card_checks';
END;

CREATE TRIGGER card_comments_new_id AFTER INSERT ON card_comments
BEGIN
    SELECT RAISE(ABORT, 'Nummer schon vergeben')
    WHERE NEW.id <= (SELECT id FROM last_ids WHERE name = 'card_comments');
    UPDATE last_ids SET id = NEW.id WHERE name = 'card_comments';
END;
