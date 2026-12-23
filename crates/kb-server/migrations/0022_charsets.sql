-- 0022: Texte mit falschem Zeichensatz neu lesen.
--
-- Bisher galt jede Textdatei als UTF-8 und 8-Bit-Text in Nachrichten als
-- Latin-1. Betroffen sind Texte mit Ersatzzeichen, abgelehnte Textdateien
-- (UTF-16) und Nachrichten, denen man es nicht ansieht. Sie entstehen im
-- Hintergrund neu.

DELETE FROM texts
WHERE kind = 'msg'
   OR (kind = 'text' AND (body IS NULL OR instr(body, char(65533)) > 0));
