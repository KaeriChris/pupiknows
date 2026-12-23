-- 0003: Profilbilder und Logo. Nur neu kodierte PNGs aus kb-extract.

CREATE TABLE avatars (
    user_id    INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    png        BLOB    NOT NULL CHECK (length(png) BETWEEN 8 AND 2097152),
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE app_images (
    name       TEXT    PRIMARY KEY NOT NULL CHECK (name IN ('logo')),
    png        BLOB    NOT NULL CHECK (length(png) BETWEEN 8 AND 2097152),
    updated_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
