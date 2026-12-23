-- 0017: Suche.
--
-- Drei Volltext-Tabellen, alle nur mit gefaltetem Text (`kb_fold`, siehe
-- fold.rs) und nur über Trigger gepflegt, damit kein Weg im Code sie vergessen
-- kann. Wer was finden darf, entscheidet erst die Abfrage (search.rs).
--
-- `secure-delete`: Gelöschter Text verschwindet sofort auch aus dem Index und
-- nicht erst, wenn SQLite ihn irgendwann neu schreibt.

-- Angaben je Eintrag (rowid = entries.id). Trigramme finden auch Wortteile
-- („rechnung“ in „Stromrechnung“). Namen von Dokumentarten und Ordnern stehen
-- nicht hier, die Abfrage sieht direkt in deren Tabellen nach.
CREATE VIRTUAL TABLE search_entries USING fts5(
    title, tags, details, note, tokenize = 'trigram case_sensitive 1'
);
INSERT INTO search_entries (search_entries, rank) VALUES ('secure-delete', 1);

-- Text aus Dateien (rowid = blobs.id); es gibt ihn nur mit Inhaltssuche.
CREATE VIRTUAL TABLE search_texts USING fts5(body, tokenize = 'unicode61 remove_diacritics 0');
INSERT INTO search_texts (search_texts, rank) VALUES ('secure-delete', 1);

-- Text der Notizen (rowid = entries.id).
CREATE VIRTUAL TABLE search_notes USING fts5(body, tokenize = 'unicode61 remove_diacritics 0');
INSERT INTO search_notes (search_notes, rank) VALUES ('secure-delete', 1);

-- Einzelne Angaben trennt ein Zeilenumbruch, den kein Suchwort enthält.
CREATE VIEW search_source AS
SELECT e.id AS entry_id,
       kb_fold(e.title) AS title,
       coalesce((SELECT group_concat(kb_fold(t.tag), ' ' || char(10) || ' ')
                 FROM entry_tags t WHERE t.entry_id = e.id), '') AS tags,
       kb_fold(coalesce(e.file_name, '')) || ' ' || char(10) || ' '
           || kb_fold(coalesce(e.sender, '')) || ' ' || char(10) || ' '
           || kb_date(coalesce(e.doc_date, date(e.created_at, 'unixepoch'))) AS details,
       kb_fold(coalesce(e.note, '')) AS note
FROM entries e;

CREATE TRIGGER search_entries_insert AFTER INSERT ON entries
BEGIN
  INSERT INTO search_entries (rowid, title, tags, details, note)
  SELECT entry_id, title, tags, details, note FROM search_source WHERE entry_id = NEW.id;
END;
CREATE TRIGGER search_entries_update
AFTER UPDATE OF title, file_name, sender, note, doc_date, created_at ON entries
-- Viele Formulare speichern auch unveränderte Angaben mit.
WHEN (NEW.title, NEW.file_name, NEW.sender, NEW.note, NEW.doc_date, NEW.created_at)
    IS NOT (OLD.title, OLD.file_name, OLD.sender, OLD.note, OLD.doc_date, OLD.created_at)
BEGIN
  UPDATE search_entries SET (title, tags, details, note) =
      (SELECT title, tags, details, note FROM search_source WHERE entry_id = NEW.id)
  WHERE rowid = NEW.id;
END;
CREATE TRIGGER search_entries_delete AFTER DELETE ON entries
BEGIN
  DELETE FROM search_entries WHERE rowid = OLD.id;
END;

CREATE TRIGGER search_tags_insert AFTER INSERT ON entry_tags
BEGIN
  UPDATE search_entries SET tags = (SELECT tags FROM search_source WHERE entry_id = NEW.entry_id)
  WHERE rowid = NEW.entry_id;
END;
-- Beim Löschen eines Eintrags gibt es ihn hier schon nicht mehr.
CREATE TRIGGER search_tags_delete AFTER DELETE ON entry_tags
WHEN EXISTS (SELECT 1 FROM entries WHERE id = OLD.entry_id)
BEGIN
  UPDATE search_entries SET tags = (SELECT tags FROM search_source WHERE entry_id = OLD.entry_id)
  WHERE rowid = OLD.entry_id;
END;

CREATE TRIGGER search_texts_insert AFTER INSERT ON texts WHEN NEW.body IS NOT NULL
BEGIN
  INSERT INTO search_texts (rowid, body) VALUES (NEW.blob_id, kb_fold(NEW.body));
END;
CREATE TRIGGER search_texts_update AFTER UPDATE ON texts
BEGIN
  DELETE FROM search_texts WHERE rowid = OLD.blob_id;
  INSERT INTO search_texts (rowid, body)
  SELECT NEW.blob_id, kb_fold(NEW.body) WHERE NEW.body IS NOT NULL;
END;
CREATE TRIGGER search_texts_delete AFTER DELETE ON texts
BEGIN
  DELETE FROM search_texts WHERE rowid = OLD.blob_id;
END;

CREATE TRIGGER search_notes_insert AFTER INSERT ON notes
BEGIN
  INSERT INTO search_notes (rowid, body) VALUES (NEW.entry_id, kb_fold(NEW.body));
END;
CREATE TRIGGER search_notes_update AFTER UPDATE ON notes
BEGIN
  UPDATE search_notes SET body = kb_fold(NEW.body) WHERE rowid = NEW.entry_id;
END;
CREATE TRIGGER search_notes_delete AFTER DELETE ON notes
BEGIN
  DELETE FROM search_notes WHERE rowid = OLD.entry_id;
END;

-- Bestand aufnehmen.
INSERT INTO search_entries (rowid, title, tags, details, note)
SELECT entry_id, title, tags, details, note FROM search_source;
INSERT INTO search_texts (rowid, body)
SELECT blob_id, kb_fold(body) FROM texts WHERE body IS NOT NULL;
INSERT INTO search_notes (rowid, body)
SELECT entry_id, kb_fold(body) FROM notes;
