-- 0029: Vektoren für „Ähnliche Inhalte“.
--
-- Je Zeile alle Abschnitte einer Quelle hintereinander, 384 Byte je Abschnitt.
-- Eine Zeile ohne Abschnitte heißt: berechnet, aber nichts zu vergleichen. Fehlt
-- die Zeile, berechnet der Hintergrundlauf sie (similar.rs). Jede Änderung an der
-- Quelle löscht sie, damit nie ein Vektor zu einem alten Text gehört. Wer was
-- finden darf, entscheidet erst die Abfrage.

-- Angaben jedes Eintrags, bei Notizen und Karten auch ihr Text.
CREATE TABLE similar_entries (
    entry_id INTEGER PRIMARY KEY REFERENCES entries (id) ON DELETE CASCADE,
    vectors  BLOB    NOT NULL CHECK (length(vectors) % 384 = 0)
) STRICT;

-- Text aus Dateien; es gibt ihn nur mit Inhaltssuche. Verschwindet er, gehen die
-- Vektoren mit.
CREATE TABLE similar_texts (
    blob_id INTEGER PRIMARY KEY REFERENCES texts (blob_id) ON DELETE CASCADE,
    vectors BLOB    NOT NULL CHECK (length(vectors) % 384 = 0)
) STRICT;

CREATE TRIGGER similar_entries_changed
AFTER UPDATE OF title, file_name, sender, note, doc_type_id, secret ON entries
WHEN (NEW.title, NEW.file_name, NEW.sender, NEW.note, NEW.doc_type_id, NEW.secret)
    IS NOT (OLD.title, OLD.file_name, OLD.sender, OLD.note, OLD.doc_type_id, OLD.secret)
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.id;
END;
CREATE TRIGGER similar_doc_types_changed AFTER UPDATE OF name ON doc_types
BEGIN
    DELETE FROM similar_entries
    WHERE entry_id IN (SELECT id FROM entries WHERE doc_type_id = NEW.id);
END;
CREATE TRIGGER similar_tags_insert AFTER INSERT ON entry_tags
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.entry_id;
END;
CREATE TRIGGER similar_tags_delete AFTER DELETE ON entry_tags
BEGIN
    DELETE FROM similar_entries WHERE entry_id = OLD.entry_id;
END;

CREATE TRIGGER similar_notes_insert AFTER INSERT ON notes
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.entry_id;
END;
CREATE TRIGGER similar_notes_update AFTER UPDATE OF body ON notes WHEN NEW.body IS NOT OLD.body
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.entry_id;
END;
CREATE TRIGGER similar_cards_insert AFTER INSERT ON cards
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.entry_id;
END;
CREATE TRIGGER similar_cards_update AFTER UPDATE OF body ON cards WHEN NEW.body IS NOT OLD.body
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.entry_id;
END;
CREATE TRIGGER similar_comments_insert AFTER INSERT ON card_comments
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.card_id;
END;
CREATE TRIGGER similar_comments_update AFTER UPDATE OF body ON card_comments
BEGIN
    DELETE FROM similar_entries WHERE entry_id = NEW.card_id;
END;
CREATE TRIGGER similar_comments_delete AFTER DELETE ON card_comments
BEGIN
    DELETE FROM similar_entries WHERE entry_id = OLD.card_id;
END;

CREATE TRIGGER similar_texts_update AFTER UPDATE OF body ON texts
BEGIN
    DELETE FROM similar_texts WHERE blob_id = NEW.blob_id;
END;
