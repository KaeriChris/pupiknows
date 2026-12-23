-- 0007: Extrahierter Text.
--
-- Wie die Vorschaubilder gehört der Text zum Blob: gleiche Dateien teilen ihn.
-- Er stammt aus dem isolierten Hilfsprozess (TXT, JSON, PDF) und liegt in der
-- verschlüsselten DB. `body` NULL: die Datei ließ sich nicht als Text lesen
-- (kein neuer Versuch). Die Suche baut darauf auf.

CREATE TABLE texts (
    blob_id    INTEGER PRIMARY KEY REFERENCES blobs (id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('text', 'json', 'pdf')),
    body       TEXT,
    created_at INTEGER NOT NULL
) STRICT;
