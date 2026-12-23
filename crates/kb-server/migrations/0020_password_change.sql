-- 0020: Fremd gesetzte Passwörter und Kontingent je Konto.
--
-- `must_change_password`: Ein Admin hat das Passwort gesetzt. Bis die Person ein
-- eigenes wählt, lässt die App sie nur auf die Seite dafür.

ALTER TABLE users ADD COLUMN must_change_password INTEGER NOT NULL DEFAULT 0
    CHECK (must_change_password IN (0, 1));

-- Für die Summe je Konto bei jedem Speichern.
CREATE INDEX entries_by_creator ON entries (created_by);
