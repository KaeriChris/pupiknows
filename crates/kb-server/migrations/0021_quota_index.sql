-- 0021: Verbrauch eines Kontos ohne die Texte der Notizen berechnen.
--
-- Der Index enthält alles, was die Summe braucht (`quota::usage`). Mit dem alten
-- wurde bei jedem Speichern jede Fassung des Kontos einzeln nachgeschlagen.

DROP INDEX note_versions_by_user;
CREATE INDEX note_versions_by_user ON note_versions (saved_by, entry_id, octet_length(body));
