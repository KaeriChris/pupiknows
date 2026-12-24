//! Boards mit Listen. Karten stehen in [`crate::cards`].
//!
//! Ein Board gehört zu genau einem Bereich, und nur von dort kommen die Rechte:
//! ansehen mit „Lesen“, alles andere mit „Schreiben“. Jede Funktion mit einer
//! Nummer von außen prüft sie über den Bereich des Boards; Nummern ohne Zugriff
//! verhalten sich wie solche, die es nicht gibt.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    db::{self, DbError},
    spaces::{self, Denied, Role, Space},
    text, token,
};

/// Längster Name eines Boards oder einer Liste.
pub const MAX_TITLE: usize = 100;
/// Höchstzahl Boards je Bereich.
pub const MAX_BOARDS: i64 = 200;
/// Höchstzahl Listen je Board.
pub const MAX_LISTS: i64 = 30;
/// Listen, mit denen ein Board auf Wunsch beginnt.
pub const DEFAULT_LISTS: [&str; 3] = ["Offen", "In Arbeit", "Erledigt"];

pub const BAD_TITLE: &str = "Der Name braucht 1 bis 100 Zeichen ohne Steuerzeichen.";
pub const TOO_MANY_BOARDS: &str =
    "Mehr als 200 Boards je Bereich gehen nicht. Bitte zuerst eines löschen.";
pub const TOO_MANY_LISTS: &str =
    "Mehr als 30 Listen je Board gehen nicht. Bitte zuerst eine löschen.";
pub const LIST_CHANGED: &str = "In der Liste liegen inzwischen andere Karten. Bitte das Board neu laden und noch einmal prüfen.";
pub const PLACE_GONE: &str =
    "Das Board hat sich inzwischen geändert. Bitte neu laden und noch einmal verschieben.";

/// Warum eine Änderung nicht geht.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Kein Zugriff.
    Denied(Denied),
    /// Eingabe oder Stand passt nicht; Meldung für die Seite.
    No(&'static str),
}

impl From<Denied> for Refused {
    fn from(d: Denied) -> Self {
        Self::Denied(d)
    }
}

/// Ergebnis einer Änderung: Ablehnung und Datenbankfehler getrennt.
pub type Outcome<T> = Result<Result<T, Refused>, DbError>;

/// Ein Board.
#[derive(Debug, Clone)]
pub struct Board {
    /// ID.
    pub id: i64,
    /// Name.
    pub title: String,
    /// Bereich mit der eigenen Rolle.
    pub space: Space,
    /// Zählt jede Änderung am Board und an seinen Karten.
    pub revision: i64,
}

/// Eine Liste.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    /// ID.
    pub id: i64,
    /// Name.
    pub title: String,
}

/// Liest ein Board (braucht mindestens `need`).
pub fn get(
    c: &Connection,
    user: i64,
    id: i64,
    need: Role,
) -> Result<Result<Board, Denied>, DbError> {
    let found: Option<(i64, String, i64)> = c
        .query_row(
            "SELECT space_id, title, revision FROM boards WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((space, title, revision)) = found else {
        return Ok(Err(Denied::NotFound));
    };
    Ok(spaces::require(c, user, space, need)?.map(|space| Board {
        id,
        title,
        space,
        revision,
    }))
}

/// Board einer Liste, wenn `user` dort mindestens `need` darf.
pub fn of_list(
    c: &Connection,
    user: i64,
    list: i64,
    need: Role,
) -> Result<Result<Board, Denied>, DbError> {
    let board: Option<i64> = c
        .query_row(
            "SELECT board_id FROM board_lists WHERE id = ?1",
            [list],
            |r| r.get(0),
        )
        .optional()?;
    match board {
        Some(b) => get(c, user, b, need),
        None => Ok(Err(Denied::NotFound)),
    }
}

/// Listen eines Boards von links nach rechts. Rechte prüft der Aufrufer.
pub fn lists(c: &Connection, board: i64) -> Result<Vec<List>, DbError> {
    let mut stmt =
        c.prepare("SELECT id, title FROM board_lists WHERE board_id = ?1 ORDER BY position, id")?;
    let rows = stmt.query_map([board], |r| {
        Ok(List {
            id: r.get(0)?,
            title: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Merkt sich, dass sich am Board etwas geändert hat.
pub fn touch(c: &Connection, board: i64) -> Result<(), DbError> {
    c.execute(
        "UPDATE boards SET updated_at = ?2 WHERE id = ?1",
        params![board, token::now()],
    )?;
    Ok(())
}

fn normalize_title(raw: &str) -> Option<String> {
    text::line(raw, 1, MAX_TITLE)
}

fn insert_list(c: &Connection, board: i64, title: &str) -> Result<i64, DbError> {
    c.execute(
        "INSERT INTO board_lists (id, board_id, title, position) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'board_lists'), \
         ?1, ?2, \
         1 + coalesce((SELECT max(position) FROM board_lists WHERE board_id = ?1), 0))",
        params![board, title],
    )?;
    Ok(c.last_insert_rowid())
}

/// Legt ein Board mit den Listen `lists` an (braucht „Schreiben“ im Bereich).
pub fn create(
    c: &mut Connection,
    user: i64,
    space: i64,
    title: &str,
    lists: &[&str],
) -> Outcome<i64> {
    let tx = c.transaction()?;
    if let Err(d) = spaces::require(&tx, user, space, Role::Write)? {
        return Ok(Err(d.into()));
    }
    let Some(title) = normalize_title(title) else {
        return Ok(Err(Refused::No(BAD_TITLE)));
    };
    let have: i64 = tx.query_row(
        "SELECT count(*) FROM boards WHERE space_id = ?1",
        [space],
        |r| r.get(0),
    )?;
    if have >= MAX_BOARDS {
        return Ok(Err(Refused::No(TOO_MANY_BOARDS)));
    }
    tx.execute(
        "INSERT INTO boards (id, space_id, title, created_by, created_at, updated_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'boards'), \
         ?1, ?2, ?3, ?4, ?4)",
        params![space, title, user, token::now()],
    )?;
    let id = tx.last_insert_rowid();
    for l in lists {
        insert_list(&tx, id, l)?;
    }
    tx.commit()?;
    Ok(Ok(id))
}

/// Benennt ein Board um (braucht „Schreiben“).
pub fn rename(c: &mut Connection, user: i64, id: i64, title: &str) -> Outcome<()> {
    let tx = c.transaction()?;
    if let Err(d) = get(&tx, user, id, Role::Write)? {
        return Ok(Err(d.into()));
    }
    let Some(title) = normalize_title(title) else {
        return Ok(Err(Refused::No(BAD_TITLE)));
    };
    tx.execute(
        "UPDATE boards SET title = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, title, token::now()],
    )?;
    tx.commit()?;
    Ok(Ok(()))
}

/// Löscht ein Board mit allen Listen und Karten (braucht „Schreiben“). Die
/// Einträge der Karten löscht ein Trigger mit (Migration 0023).
pub fn delete(c: &mut Connection, user: i64, id: i64) -> Outcome<()> {
    let tx = c.transaction()?;
    if let Err(d) = get(&tx, user, id, Role::Write)? {
        return Ok(Err(d.into()));
    }
    tx.execute("DELETE FROM boards WHERE id = ?1", [id])?;
    tx.commit()?;
    db::flush_deleted(c);
    Ok(Ok(()))
}

/// Hängt rechts eine Liste an (braucht „Schreiben“).
pub fn add_list(c: &mut Connection, user: i64, board: i64, title: &str) -> Outcome<i64> {
    let tx = c.transaction()?;
    if let Err(d) = get(&tx, user, board, Role::Write)? {
        return Ok(Err(d.into()));
    }
    let Some(title) = normalize_title(title) else {
        return Ok(Err(Refused::No(BAD_TITLE)));
    };
    let have: i64 = tx.query_row(
        "SELECT count(*) FROM board_lists WHERE board_id = ?1",
        [board],
        |r| r.get(0),
    )?;
    if have >= MAX_LISTS {
        return Ok(Err(Refused::No(TOO_MANY_LISTS)));
    }
    let id = insert_list(&tx, board, &title)?;
    touch(&tx, board)?;
    tx.commit()?;
    Ok(Ok(id))
}

/// Benennt eine Liste um (braucht „Schreiben“). Liefert das Board.
pub fn rename_list(c: &mut Connection, user: i64, list: i64, title: &str) -> Outcome<i64> {
    let tx = c.transaction()?;
    let board = match of_list(&tx, user, list, Role::Write)? {
        Ok(b) => b.id,
        Err(d) => return Ok(Err(d.into())),
    };
    let Some(title) = normalize_title(title) else {
        return Ok(Err(Refused::No(BAD_TITLE)));
    };
    tx.execute(
        "UPDATE board_lists SET title = ?2 WHERE id = ?1",
        params![list, title],
    )?;
    touch(&tx, board)?;
    tx.commit()?;
    Ok(Ok(board))
}

/// Setzt `id` in `order` vor `before`, ohne `before` ans Ende. `None`, wenn es
/// `before` dort nicht gibt.
pub fn place(order: &mut Vec<i64>, id: i64, before: Option<i64>) -> Option<()> {
    if before == Some(id) {
        return None;
    }
    order.retain(|x| *x != id);
    let at = match before {
        Some(b) => order.iter().position(|x| *x == b)?,
        None => order.len(),
    };
    order.insert(at, id);
    Some(())
}

/// Stellt eine Liste vor die Liste `before`, ohne Angabe ganz nach rechts
/// (braucht „Schreiben“). Liefert das Board.
pub fn move_list(c: &mut Connection, user: i64, list: i64, before: Option<i64>) -> Outcome<i64> {
    let tx = c.transaction()?;
    let board = match of_list(&tx, user, list, Role::Write)? {
        Ok(b) => b.id,
        Err(d) => return Ok(Err(d.into())),
    };
    let mut order: Vec<i64> = lists(&tx, board)?.into_iter().map(|l| l.id).collect();
    if place(&mut order, list, before).is_none() {
        return Ok(Err(Refused::No(PLACE_GONE)));
    }
    for (i, id) in (1_i64..).zip(&order) {
        tx.execute(
            "UPDATE board_lists SET position = ?2 WHERE id = ?1 AND position <> ?2",
            params![id, i],
        )?;
    }
    touch(&tx, board)?;
    tx.commit()?;
    Ok(Ok(board))
}

/// Löscht eine Liste mit ihren Karten (braucht „Schreiben“). `seen` sind
/// die Karten, die beim Bestätigen zu sehen waren; liegen dort inzwischen
/// andere, passiert nichts. Liefert das Board.
pub fn delete_list(c: &mut Connection, user: i64, list: i64, seen: &[i64]) -> Outcome<i64> {
    let tx = c.transaction()?;
    let board = match of_list(&tx, user, list, Role::Write)? {
        Ok(b) => b.id,
        Err(d) => return Ok(Err(d.into())),
    };
    let have: HashSet<i64> = tx
        .prepare("SELECT entry_id FROM cards WHERE list_id = ?1")?
        .query_map([list], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    if have != seen.iter().copied().collect() {
        return Ok(Err(Refused::No(LIST_CHANGED)));
    }
    tx.execute("DELETE FROM board_lists WHERE id = ?1", [list])?;
    touch(&tx, board)?;
    tx.commit()?;
    db::flush_deleted(c);
    Ok(Ok(board))
}

/// Board in der Übersicht.
#[derive(Debug, Clone)]
pub struct Listed {
    /// ID.
    pub id: i64,
    /// Name.
    pub title: String,
    /// Bereich.
    pub space_name: String,
    /// Privater Bereich?
    pub private: bool,
    /// Karten, die nicht erledigt sind.
    pub open: i64,
    /// Geändert (Unix-Sekunden).
    pub updated_at: i64,
}

/// Zuletzt geänderte Boards aus allen lesbaren Bereichen oder nur aus `space`.
pub fn recent(
    c: &Connection,
    user: i64,
    space: Option<i64>,
    limit: i64,
) -> Result<Vec<Listed>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT b.id, b.title, s.name, s.kind = 'private', b.updated_at, \
                (SELECT count(*) FROM board_lists l JOIN cards k ON k.list_id = l.id \
                 WHERE l.board_id = b.id AND k.done_at IS NULL) \
         FROM boards b JOIN spaces s ON s.id = b.space_id \
         WHERE b.space_id IN ({}) AND (?3 IS NULL OR b.space_id = ?3) \
         ORDER BY b.updated_at DESC, b.id DESC LIMIT ?2",
        spaces::READABLE_IDS_SQL
    ))?;
    let rows = stmt.query_map(params![user, limit, space], |r| {
        Ok(Listed {
            id: r.get(0)?,
            title: r.get(1)?,
            space_name: r.get(2)?,
            private: r.get(3)?,
            updated_at: r.get(4)?,
            open: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
