-- 0004: Bereiche (Spaces) und Rollen (ASVS V8).
--
-- Privat: genau einer pro Konto, nur der Besitzer, keine Mitglieder.
-- Geteilt: Mitglieder mit Rolle read, write oder manage.

CREATE TABLE spaces (
    id         INTEGER PRIMARY KEY,
    kind       TEXT    NOT NULL CHECK (kind IN ('private', 'shared')),
    owner_id   INTEGER REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    created_at INTEGER NOT NULL,
    -- Nur private Bereiche haben einen Besitzer.
    CHECK ((kind = 'private') = (owner_id IS NOT NULL))
) STRICT;

CREATE UNIQUE INDEX spaces_one_private ON spaces (owner_id) WHERE kind = 'private';

CREATE TABLE space_members (
    space_id INTEGER NOT NULL REFERENCES spaces (id) ON DELETE CASCADE,
    user_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    role     TEXT    NOT NULL CHECK (role IN ('read', 'write', 'manage')),
    added_at INTEGER NOT NULL,
    PRIMARY KEY (space_id, user_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX space_members_by_user ON space_members (user_id);

-- Private Bereiche haben nie Mitglieder, auch nicht durch einen Fehler im Code.
CREATE TRIGGER space_members_not_private
BEFORE INSERT ON space_members
WHEN (SELECT kind FROM spaces WHERE id = NEW.space_id) IS NOT 'shared'
BEGIN
    SELECT RAISE(ABORT, 'Mitglieder nur in geteilten Bereichen');
END;

-- Jedes Konto bekommt beim Anlegen seinen privaten Bereich, im selben Schritt.
CREATE TRIGGER users_private_space
AFTER INSERT ON users
BEGIN
    INSERT INTO spaces (kind, owner_id, name, created_at)
    VALUES ('private', NEW.id, 'Privat', NEW.created_at);
END;

-- Bestehende Konten nachziehen.
INSERT INTO spaces (kind, owner_id, name, created_at)
SELECT 'private', id, 'Privat', created_at FROM users;
