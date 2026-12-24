-- 0026: Dateien, die aus der Ablage verschwinden sollen.
--
-- Was die App selbst löscht, steht hier, bis die Datei wirklich weg ist; nach
-- einem Absturz holt der nächste Start das nach. Dateien, die die Datenbank gar
-- nicht kennt, kommen mit einer Frist dazu: Vielleicht ist nur die Datenbank
-- älter als sie, etwa nach dem Zurücklegen einer Kopie.

CREATE TABLE blob_removals (
    name         BLOB    PRIMARY KEY NOT NULL CHECK (length(name) = 32),
    -- Frühestens dann löschen (Unix-Sekunden).
    remove_after INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
