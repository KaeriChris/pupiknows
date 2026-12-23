-- 0012: Notizen. Der Text steht in einer eigenen Tabelle, damit Listen
-- ihn nicht mitlesen.

CREATE TABLE notes (
    entry_id INTEGER PRIMARY KEY REFERENCES entries (id) ON DELETE CASCADE,
    body     TEXT    NOT NULL CHECK (length(body) <= 200000)
) STRICT;
