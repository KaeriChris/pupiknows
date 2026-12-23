-- 0006: Eingang und Vorschaubilder.
--
-- Neue Dateien liegen im Eingang, bis jemand sie anfasst (umbenennen,
-- verschieben oder „erledigt“). Vorschaubilder gehören zum Blob, nicht zum
-- Eintrag: gleiche Dateien teilen sich die Vorschau. Beide Bilder sind neu
-- kodiert (PNG ohne Metadaten) und liegen in der verschlüsselten DB. Fehlen
-- beide, ließ sich die Datei nicht als Bild lesen (kein neuer Versuch).

ALTER TABLE entries ADD COLUMN inbox INTEGER NOT NULL DEFAULT 0 CHECK (inbox IN (0, 1));
UPDATE entries SET inbox = 1 WHERE kind = 'file';
CREATE INDEX entries_in_inbox ON entries (created_at) WHERE inbox = 1;

CREATE TABLE previews (
    blob_id    INTEGER PRIMARY KEY REFERENCES blobs (id) ON DELETE CASCADE,
    thumb      BLOB,
    view       BLOB,
    created_at INTEGER NOT NULL,
    CHECK ((thumb IS NULL) = (view IS NULL))
) STRICT;
