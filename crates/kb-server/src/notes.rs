//! Notizen mit Versionen: Markdown-Text als Eintrag der Art `note`.
//!
//! Rechte wie bei jedem Eintrag nur über den Bereich: lesen mit „Lesen“,
//! anlegen, ändern und löschen mit „Schreiben“. Eine Notiz liegt eingeordnet
//! direkt im Bereich.
//!
//! Jedes Speichern legt eine Version an ([`record`]). Wer speichert, nennt die
//! Version, auf der die Änderung beruht; ist sie nicht mehr die neueste, wird
//! nichts überschrieben ([`Saved::Conflict`]).

use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    db::{self, DbError},
    entries::{self, Entry, Kind},
    spaces::{self, Denied, Role},
    token,
};

pub use crate::markdown::MAX_NOTE;

/// Prüft den Text: höchstens [`MAX_NOTE`] Zeichen, Zeilenenden als `\n`.
/// Steuerzeichen außer Zeilenumbruch und Tab werden entfernt.
pub fn normalize_body(raw: &str) -> Option<String> {
    let body: String = raw
        .replace("\r\n", "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    (body.chars().count() <= MAX_NOTE).then_some(body)
}

/// So viele Versionen bleiben je Notiz; ältere fallen beim Speichern weg.
pub const MAX_VERSIONS: i64 = 200;

/// Eine Notiz mit Text.
#[derive(Debug, Clone)]
pub struct Note {
    /// Eintrag.
    pub entry: Entry,
    /// Markdown.
    pub body: String,
    /// Nummer der aktuellen Version.
    pub version: i64,
}

/// Ergebnis des Speicherns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    /// Als neue Version gespeichert.
    Done,
    /// Titel und Text sind schon so; keine neue Version.
    Unchanged,
    /// Inzwischen gibt es eine neuere Version; nichts gespeichert.
    Conflict,
}

/// Hält den aktuellen Stand einer Notiz als neue Version fest. Gehört in
/// dieselbe Transaktion wie die Änderung; Rechte prüft der Aufrufer.
pub fn record(
    c: &Connection,
    user: i64,
    id: i64,
    restored_from: Option<i64>,
) -> Result<(), DbError> {
    c.execute(
        "INSERT INTO note_versions \
         (entry_id, number, saved_by, saved_at, restored_from, title, body) \
         SELECT n.entry_id, \
                1 + coalesce((SELECT max(number) FROM note_versions WHERE entry_id = ?1), 0), \
                ?2, ?3, ?4, e.title, n.body \
         FROM notes n JOIN entries e ON e.id = n.entry_id WHERE n.entry_id = ?1",
        params![id, user, token::now(), restored_from],
    )?;
    c.execute(
        "DELETE FROM note_versions WHERE entry_id = ?1 AND number NOT IN \
         (SELECT number FROM note_versions WHERE entry_id = ?1 \
          ORDER BY number DESC LIMIT ?2)",
        params![id, MAX_VERSIONS],
    )?;
    Ok(())
}

/// Legt eine Notiz an (braucht „Schreiben“ im Bereich).
pub fn create(
    c: &mut Connection,
    user: i64,
    space: i64,
    title: &str,
    body: &str,
) -> Result<Result<i64, Denied>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = spaces::require(&tx, user, space, Role::Write)? {
        return Ok(Err(d));
    }
    let now = token::now();
    tx.execute(
        "INSERT INTO entries (id, space_id, kind, title, created_by, created_at, updated_at, filed_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'entries'), \
         ?1, 'note', ?2, ?3, ?4, ?4, ?4)",
        params![space, title, user, now],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO notes (entry_id, body) VALUES (?1, ?2)",
        params![id, body],
    )?;
    record(&tx, user, id, None)?;
    tx.commit()?;
    Ok(Ok(id))
}

/// Liest eine Notiz (braucht mindestens `need`).
pub fn get(
    c: &Connection,
    user: i64,
    id: i64,
    need: Role,
) -> Result<Result<Note, Denied>, DbError> {
    let entry = match entries::get(c, user, id, need)? {
        Ok(e) if e.kind == Kind::Note => e,
        Ok(_) => return Ok(Err(Denied::NotFound)),
        Err(d) => return Ok(Err(d)),
    };
    let (body, version) = c
        .query_row(
            "SELECT body, coalesce((SELECT max(number) FROM note_versions WHERE entry_id = ?1), 0) \
             FROM notes WHERE entry_id = ?1",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    Ok(Ok(Note {
        entry,
        body,
        version,
    }))
}

/// Nummer der aktuellen Version und eigene Rolle, ohne den Text zu lesen.
pub fn state(c: &Connection, user: i64, id: i64) -> Result<Result<(i64, Role), Denied>, DbError> {
    let entry = match entries::get(c, user, id, Role::Read)? {
        Ok(e) if e.kind == Kind::Note => e,
        Ok(_) => return Ok(Err(Denied::NotFound)),
        Err(d) => return Ok(Err(d)),
    };
    let version = c.query_row(
        "SELECT coalesce(max(number), 0) FROM note_versions WHERE entry_id = ?1",
        [id],
        |r| r.get(0),
    )?;
    Ok(spaces::require(c, user, entry.space_id, Role::Read)?.map(|s| (version, s.role)))
}

/// Ändert Titel und Text (braucht „Schreiben“). `base` ist die Version, auf
/// der die Änderung beruht.
pub fn update(
    c: &mut Connection,
    user: i64,
    id: i64,
    base: i64,
    title: &str,
    body: &str,
) -> Result<Result<Saved, Denied>, DbError> {
    let tx = c.transaction()?;
    let note = match get(&tx, user, id, Role::Write)? {
        Ok(n) => n,
        Err(d) => return Ok(Err(d)),
    };
    let saved = replace(&tx, user, &note, base, title, body, None)?;
    tx.commit()?;
    Ok(Ok(saved))
}

/// Setzt eine Notiz auf Version `number` zurück (braucht „Schreiben“). Das
/// legt eine neue Version an; dazwischen liegende bleiben. `NotFound`, wenn es
/// die Version nicht (mehr) gibt.
pub fn restore(
    c: &mut Connection,
    user: i64,
    id: i64,
    base: i64,
    number: i64,
) -> Result<Result<Saved, Denied>, DbError> {
    let tx = c.transaction()?;
    let note = match get(&tx, user, id, Role::Write)? {
        Ok(n) => n,
        Err(d) => return Ok(Err(d)),
    };
    let Some(old) = version(&tx, id, number)? else {
        return Ok(Err(Denied::NotFound));
    };
    let saved = replace(&tx, user, &note, base, &old.title, &old.body, Some(number))?;
    tx.commit()?;
    Ok(Ok(saved))
}

fn replace(
    c: &Connection,
    user: i64,
    note: &Note,
    base: i64,
    title: &str,
    body: &str,
    restored_from: Option<i64>,
) -> Result<Saved, DbError> {
    if note.entry.title == title && note.body == body {
        return Ok(Saved::Unchanged);
    }
    if note.version != base {
        return Ok(Saved::Conflict);
    }
    let id = note.entry.id;
    c.execute(
        "UPDATE entries SET title = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, title, token::now()],
    )?;
    c.execute(
        "INSERT INTO notes (entry_id, body) VALUES (?1, ?2) \
         ON CONFLICT (entry_id) DO UPDATE SET body = excluded.body",
        params![id, body],
    )?;
    record(c, user, id, restored_from)?;
    Ok(Saved::Done)
}

/// Eine Version ohne Text (Verlauf).
#[derive(Debug, Clone)]
pub struct VersionInfo {
    /// Nummer, ab 1.
    pub number: i64,
    /// Titel in dieser Version.
    pub title: String,
    /// Anzeigename; leer, wenn das Konto gelöscht oder unbekannt ist.
    pub author: Option<String>,
    /// Gespeichert (Unix-Sekunden).
    pub saved_at: i64,
    /// Zurückgesetzt auf diese Version.
    pub restored_from: Option<i64>,
}

/// Verlauf einer Notiz, neueste zuerst. Rechte prüft der Aufrufer mit [`get`].
pub fn history(c: &Connection, id: i64) -> Result<Vec<VersionInfo>, DbError> {
    let mut stmt = c.prepare(
        "SELECT v.number, v.title, u.display_name, v.saved_at, v.restored_from \
         FROM note_versions v LEFT JOIN users u ON u.id = v.saved_by \
         WHERE v.entry_id = ?1 ORDER BY v.number DESC",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok(VersionInfo {
            number: r.get(0)?,
            title: r.get(1)?,
            author: r.get(2)?,
            saved_at: r.get(3)?,
            restored_from: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Löscht eine alte Version endgültig (braucht „Schreiben“, wie das Löschen der
/// ganzen Notiz). `false`: Es ist die aktuelle, sie bleibt. `NotFound`, wenn es
/// die Version nicht (mehr) gibt. Die Nummern der anderen ändern sich nicht.
pub fn delete_version(
    c: &mut Connection,
    user: i64,
    id: i64,
    number: i64,
) -> Result<Result<bool, Denied>, DbError> {
    let tx = c.transaction()?;
    let note = match get(&tx, user, id, Role::Write)? {
        Ok(n) => n,
        Err(d) => return Ok(Err(d)),
    };
    if number == note.version {
        return Ok(Ok(false));
    }
    let gone = tx.execute(
        "DELETE FROM note_versions WHERE entry_id = ?1 AND number = ?2",
        params![id, number],
    )?;
    tx.commit()?;
    db::flush_deleted(c);
    Ok(if gone == 0 {
        Err(Denied::NotFound)
    } else {
        Ok(true)
    })
}

/// Titel und Text einer Version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content {
    /// Titel.
    pub title: String,
    /// Markdown.
    pub body: String,
}

/// Inhalt einer Version. Rechte prüft der Aufrufer mit [`get`].
pub fn version(c: &Connection, id: i64, number: i64) -> Result<Option<Content>, DbError> {
    Ok(c.query_row(
        "SELECT title, body FROM note_versions WHERE entry_id = ?1 AND number = ?2",
        params![id, number],
        |r| {
            Ok(Content {
                title: r.get(0)?,
                body: r.get(1)?,
            })
        },
    )
    .optional()?)
}

/// Löscht eine Notiz (braucht „Schreiben“); der Text geht mit.
pub fn delete(c: &mut Connection, user: i64, id: i64) -> Result<Result<(), Denied>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = get(&tx, user, id, Role::Write)? {
        return Ok(Err(d));
    }
    tx.execute("DELETE FROM entries WHERE id = ?1", [id])?;
    tx.commit()?;
    db::flush_deleted(c);
    Ok(Ok(()))
}

/// Notiz in Listen.
#[derive(Debug, Clone)]
pub struct Listed {
    /// ID.
    pub id: i64,
    /// Titel.
    pub title: String,
    /// Bereich (privat: leer).
    pub space_name: String,
    /// Privater Bereich?
    pub private: bool,
    /// Geändert (Unix-Sekunden).
    pub updated_at: i64,
}

/// Zuletzt geänderte Notizen aus allen lesbaren Bereichen.
pub fn recent(c: &Connection, user: i64, limit: i64) -> Result<Vec<Listed>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT e.id, e.title, s.name, s.kind, e.updated_at \
         FROM entries e JOIN spaces s ON s.id = e.space_id \
         WHERE e.kind = 'note' AND e.space_id IN ({}) \
         ORDER BY e.updated_at DESC, e.id DESC LIMIT ?2",
        spaces::READABLE_IDS_SQL
    ))?;
    let rows = stmt.query_map(params![user, limit], |r| {
        Ok(Listed {
            id: r.get(0)?,
            title: r.get(1)?,
            space_name: r.get(2)?,
            private: r.get::<_, String>(3)? == "private",
            updated_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, keys::MasterKey, users};

    async fn setup() -> (tempfile::TempDir, Db, i64, i64, i64) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[3; 32])).unwrap();
        let (anna, bob, space) = db
            .call(|c| {
                let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
                let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
                let space = spaces::create_shared(c, anna, "Team")?.unwrap();
                spaces::change_member(c, space, spaces::Change::Add(bob, Role::Read))?.unwrap();
                Ok((anna, bob, space))
            })
            .await
            .unwrap();
        (dir, db, anna, bob, space)
    }

    #[tokio::test]
    async fn rights_follow_the_space() {
        let (_dir, db, anna, bob, space) = setup().await;
        let res = db
            .call(move |c| {
                let id = create(c, anna, space, "Plan", "# Hallo")?.unwrap();
                // Bob darf lesen, aber nichts ändern oder anlegen.
                let read = get(c, bob, id, Role::Read)?.unwrap();
                let no_update = update(c, bob, id, 1, "x", "y")?;
                let no_restore = restore(c, bob, id, 1, 1)?;
                assert_eq!(no_restore, Err(Denied::Forbidden));
                let no_create = create(c, bob, space, "x", "y")?;
                let no_delete = delete(c, bob, id)?;
                let listed = recent(c, bob, 10)?;
                update(c, anna, id, 1, "Plan 2", "neu")?.unwrap();
                let after = get(c, anna, id, Role::Read)?.unwrap();
                // Fremde ohne Mitgliedschaft sehen nichts.
                let eve = users::create(c, "eve", "Eve", "$argon2id$dummy-hash-xx", false)?;
                let hidden = get(c, eve, id, Role::Read)?;
                let none = recent(c, eve, 10)?;
                delete(c, anna, id)?.unwrap();
                let left: i64 = c.query_row(
                    "SELECT (SELECT count(*) FROM notes) + (SELECT count(*) FROM note_versions)",
                    [],
                    |r| r.get(0),
                )?;
                Ok((
                    read.body,
                    no_update,
                    no_create.map(|_| ()),
                    no_delete,
                    listed.len(),
                    (after.entry.title, after.body),
                    hidden.map(|_| ()),
                    none.len(),
                    left,
                ))
            })
            .await
            .unwrap();
        assert_eq!(res.0, "# Hallo");
        assert_eq!(res.1, Err(Denied::Forbidden));
        assert_eq!(res.2, Err(Denied::Forbidden));
        assert_eq!(res.3, Err(Denied::Forbidden));
        assert_eq!(res.4, 1);
        assert_eq!(res.5, ("Plan 2".to_owned(), "neu".to_owned()));
        assert_eq!(res.6, Err(Denied::NotFound));
        assert_eq!(res.7, 0);
        assert_eq!(res.8, 0);
    }

    #[tokio::test]
    async fn files_are_not_notes() {
        let (_dir, db, anna, _bob, space) = setup().await;
        let id = db
            .call(move |c| {
                c.execute(
                    "INSERT INTO blobs (name, sha256, size, created_at) VALUES (zeroblob(32), zeroblob(32), 0, 0)",
                    [],
                )?;
                c.execute(
                    "INSERT INTO entries (space_id, kind, title, blob_id, created_at, updated_at) \
                     VALUES (?1, 'file', 'f', last_insert_rowid(), 0, 0)",
                    [space],
                )?;
                Ok(c.last_insert_rowid())
            })
            .await
            .unwrap();
        let res = db
            .call(move |c| {
                Ok((
                    get(c, anna, id, Role::Read)?.map(|_| ()),
                    update(c, anna, id, 0, "x", "y")?,
                    delete(c, anna, id)?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(
            res,
            (
                Err(Denied::NotFound),
                Err(Denied::NotFound),
                Err(Denied::NotFound)
            )
        );
    }

    #[tokio::test]
    async fn versions_keep_every_change() {
        let (_dir, db, anna, bob, space) = setup().await;
        db.call(move |c| {
            spaces::change_member(c, space, spaces::Change::SetRole(bob, Role::Write))?.unwrap();
            let id = create(c, anna, space, "Plan", "eins")?.unwrap();
            assert_eq!(update(c, bob, id, 1, "Plan", "zwei")?, Ok(Saved::Done));
            // Anna hat noch Version 1 offen: nichts wird überschrieben.
            assert_eq!(update(c, anna, id, 1, "Plan", "drei")?, Ok(Saved::Conflict));
            let now = get(c, anna, id, Role::Read)?.unwrap();
            assert_eq!((now.body.as_str(), now.version), ("zwei", 2));
            // Unverändert: keine neue Version, auch nicht mit altem Stand.
            assert_eq!(
                update(c, anna, id, 1, "Plan", "zwei")?,
                Ok(Saved::Unchanged)
            );
            // Zurücksetzen legt eine neue Version an.
            assert_eq!(restore(c, anna, id, 1, 1)?, Ok(Saved::Conflict));
            assert_eq!(restore(c, anna, id, 2, 1)?, Ok(Saved::Done));
            assert_eq!(restore(c, anna, id, 3, 9)?, Err(Denied::NotFound));
            // Auch ein neuer Titel zählt, aber nur auf diesem Weg.
            assert_eq!(entries::rename(c, bob, id, "X")?, Err(Denied::NotFound));
            assert_eq!(update(c, bob, id, 3, "Plan B", "eins")?, Ok(Saved::Done));
            let h: Vec<_> = history(c, id)?
                .into_iter()
                .map(|v| (v.number, v.title, v.author, v.restored_from))
                .collect();
            let row = |n, t: &str, a: &str, r| (n, t.to_owned(), Some(a.to_owned()), r);
            assert_eq!(
                h,
                [
                    row(4, "Plan B", "Bob", None),
                    row(3, "Plan", "Anna", Some(1)),
                    row(2, "Plan", "Bob", None),
                    row(1, "Plan", "Anna", None),
                ]
            );
            assert_eq!(version(c, id, 2)?.unwrap().body, "zwei");
            assert_eq!(version(c, id, 4)?.unwrap().body, "eins");
            // Ein gelöschtes Konto lässt die Version stehen.
            users::delete(c, bob)?;
            assert_eq!(history(c, id)?.first().unwrap().author, None);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn single_versions_can_be_deleted() {
        let (_dir, db, anna, bob, space) = setup().await;
        db.call(move |c| {
            let id = create(c, anna, space, "Plan", "eins")?.unwrap();
            update(c, anna, id, 1, "Plan", "geheim")?.unwrap();
            update(c, anna, id, 2, "Plan", "drei")?.unwrap();
            // Bob darf nur lesen.
            assert_eq!(delete_version(c, bob, id, 2)?, Err(Denied::Forbidden));
            // Die aktuelle bleibt, sonst passten Notiz und Verlauf nicht zusammen.
            assert_eq!(delete_version(c, anna, id, 3)?, Ok(false));
            assert_eq!(delete_version(c, anna, id, 2)?, Ok(true));
            assert_eq!(delete_version(c, anna, id, 2)?, Err(Denied::NotFound));
            assert_eq!(restore(c, anna, id, 3, 2)?, Err(Denied::NotFound));
            // Eine andere Notiz ist nicht betroffen, und die Zählung geht weiter.
            let other = create(c, anna, space, "Zwei", "x")?.unwrap();
            assert_eq!(delete_version(c, anna, other, 3)?, Err(Denied::NotFound));
            update(c, anna, id, 3, "Plan", "vier")?.unwrap();
            let numbers: Vec<_> = history(c, id)?.iter().map(|v| v.number).collect();
            assert_eq!(numbers, [4, 3, 1]);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn old_versions_fall_away() {
        let (_dir, db, anna, _bob, space) = setup().await;
        db.call(move |c| {
            let id = create(c, anna, space, "Plan", "1")?.unwrap();
            for n in 1..=MAX_VERSIONS {
                update(c, anna, id, n, "Plan", &(n + 1).to_string())?.unwrap();
            }
            let h = history(c, id)?;
            assert_eq!(h.len(), usize::try_from(MAX_VERSIONS).unwrap());
            assert_eq!(h.last().unwrap().number, 2);
            assert_eq!(h.first().unwrap().number, MAX_VERSIONS + 1);
            // Gelöschte zählen nicht mit: Danach ist wieder Platz.
            delete_version(c, anna, id, 100)?.unwrap();
            update(c, anna, id, MAX_VERSIONS + 1, "Plan", "neu")?.unwrap();
            let h = history(c, id)?;
            assert_eq!(h.len(), usize::try_from(MAX_VERSIONS).unwrap());
            assert_eq!(h.last().unwrap().number, 2);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn body_rules() {
        assert_eq!(
            normalize_body("a\r\nb\u{0}\u{7}\tc").as_deref(),
            Some("a\nb\tc")
        );
        assert!(normalize_body(&"x".repeat(MAX_NOTE)).is_some());
        assert!(normalize_body(&"x".repeat(MAX_NOTE + 1)).is_none());
    }
}
