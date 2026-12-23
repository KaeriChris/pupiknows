-- 0019: Gespeicherte Ansichten der Suche.
--
-- Eine Ansicht gehört genau einem Konto. `query` ist die Suche als Adresse
-- (`q=…&art=…`), immer vom Server selbst zusammengesetzt. Rechte stehen hier
-- keine: Jeder Aufruf prüft sie neu wie eine getippte Suche.

CREATE TABLE search_views (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL COLLATE NOCASE CHECK (length(name) BETWEEN 1 AND 64),
    query      TEXT    NOT NULL CHECK (length(query) BETWEEN 1 AND 8000),
    created_at INTEGER NOT NULL,
    UNIQUE (user_id, name)
) STRICT;
