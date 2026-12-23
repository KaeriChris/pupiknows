-- 0015: Zu langsame reguläre Ausdrücke anhalten.
--
-- Zählt, bei wie vielen Dateien der Ausdruck einer Regel das Zeitlimit
-- erreicht hat. Ab einer festen Zahl läuft die Regel nicht mehr, bis sie
-- jemand speichert.
ALTER TABLE rules ADD COLUMN slow INTEGER NOT NULL DEFAULT 0 CHECK (slow >= 0);
