//! Dokumentarten und Ordner.
//!
//! - **Dokumentarten** pflegt nur der Admin (`/admin/ablage`).
//! - **Grundstruktur:** feste Ebenen unter jedem Bereich, Standard Dokumentart ›
//!   Jahr, vom Admin änderbar. Feste Ordner entstehen automatisch beim
//!   Einordnen; ihr Name kommt aus Dokumentart bzw. Jahr.
//! - **Freie Ordner** legen Benutzer mit „Schreiben“ unterhalb der festen
//!   Ebenen an (bei leerer Grundstruktur direkt im Bereich).
//!
//! Rechte kommen wie bei Einträgen nur vom Bereich (`spaces::require`); ein
//! Ordner ohne Zugriff verhält sich wie einer, den es nicht gibt.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    db::{self, DbError},
    spaces::{self, Denied, Role, Space},
    text, token,
};

/// Längster Name einer Dokumentart oder eines Ordners.
pub const MAX_NAME: usize = 64;
/// Tiefste Verschachtelung freier Ordner unter der festen Struktur.
pub const MAX_FREE_DEPTH: usize = 12;
/// Schutz gegen kaputte Elternketten beim Hochlaufen.
const MAX_WALK: usize = 64;
/// Schlüssel der Grundstruktur in `meta`.
const STRUCTURE_KEY: &str = "folder_levels";

// ------------------------------------------------------------ Grundstruktur

/// Eine feste Ebene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Dokumentart.
    Type,
    /// Jahr des Dokuments.
    Year,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Year => "year",
        }
    }
}

/// Die wählbaren Grundstrukturen (Schlüssel, Anzeige, Ebenen).
pub const STRUCTURES: [(&str, &str, &[Level]); 5] = [
    (
        "type,year",
        "Dokumentart › Jahr",
        &[Level::Type, Level::Year],
    ),
    (
        "year,type",
        "Jahr › Dokumentart",
        &[Level::Year, Level::Type],
    ),
    ("type", "nur Dokumentart", &[Level::Type]),
    ("year", "nur Jahr", &[Level::Year]),
    ("", "keine (freie Ordner direkt im Bereich)", &[]),
];

/// Die gültige Grundstruktur.
pub fn structure(c: &Connection) -> Result<&'static [Level], DbError> {
    let key = db::meta_get(c, STRUCTURE_KEY)?;
    Ok(structure_of(key.as_deref().unwrap_or("type,year")))
}

fn structure_of(key: &str) -> &'static [Level] {
    STRUCTURES
        .iter()
        .find(|(k, _, _)| *k == key)
        .map_or(STRUCTURES[0].2, |(_, _, l)| *l)
}

/// Schlüssel der gültigen Grundstruktur (für das Formular).
pub fn structure_key(c: &Connection) -> Result<&'static str, DbError> {
    let levels = structure(c)?;
    Ok(STRUCTURES
        .iter()
        .find(|(_, _, l)| *l == levels)
        .map_or(STRUCTURES[0].0, |(k, _, _)| *k))
}

/// Setzt die Grundstruktur (nur Admin, geprüft im Aufrufer). Gilt für alles,
/// was danach eingeordnet wird; bestehende Ordner bleiben, wie sie sind.
pub fn set_structure(c: &Connection, key: &str) -> Result<bool, DbError> {
    if !STRUCTURES.iter().any(|(k, _, _)| *k == key) {
        return Ok(false);
    }
    db::meta_set(c, STRUCTURE_KEY, Some(key))?;
    Ok(true)
}

// ------------------------------------------------------------ Dokumentarten

/// Eine Dokumentart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocType {
    /// ID.
    pub id: i64,
    /// Name.
    pub name: String,
    /// Wie oft benutzt (Einträge, Ordner und Regeln).
    pub uses: i64,
}

/// Alle Dokumentarten, alphabetisch.
pub fn doc_types(c: &Connection) -> Result<Vec<DocType>, DbError> {
    let mut stmt = c.prepare(
        "SELECT d.id, d.name, \
           (SELECT count(*) FROM entries WHERE doc_type_id = d.id) \
           + (SELECT count(*) FROM folders WHERE fixed = 'type' AND fixed_ref = d.id) \
           + (SELECT count(*) FROM rules WHERE doc_type_id = d.id) \
         FROM doc_types d ORDER BY d.name COLLATE NOCASE, d.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(DocType {
                id: r.get(0)?,
                name: r.get(1)?,
                uses: r.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Gründe, aus denen eine Änderung abgelehnt wird.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Name leer, zu lang oder mit versteckten Zeichen.
    BadName,
    /// Name gibt es an dieser Stelle schon.
    Taken,
    /// Noch in Benutzung (Dokumentart) bzw. nicht leer (Ordner).
    InUse,
    /// Hier dürfen keine freien Ordner liegen (feste Ebene).
    FixedLevel,
    /// Zu tief verschachtelt.
    TooDeep,
    /// Feste Ordner lassen sich nicht umbenennen.
    Fixed,
    /// Ziel passt nicht (anderer Bereich, nicht unter dem festen Ordner).
    BadTarget,
    /// Datum ungültig.
    BadDate,
    /// Unbekannte Dokumentart.
    UnknownType,
    /// Absender zu lang oder mit versteckten Zeichen.
    BadSender,
    /// Beschreibung zu lang oder mit versteckten Zeichen.
    BadNote,
    /// Datum passt nicht zum Jahr des gewählten Ordners.
    DateNotInFolder,
}

impl Refusal {
    /// Meldung für die Seite.
    pub fn message(self) -> &'static str {
        match self {
            Self::BadName => {
                "Der Name braucht 1 bis 64 Zeichen, ohne Steuer- und Richtungszeichen."
            }
            Self::Taken => "Diesen Namen gibt es hier schon.",
            Self::InUse => {
                "Das geht nur, wenn nichts mehr darin liegt bzw. nichts mehr diese Dokumentart nutzt, auch keine Regel."
            }
            Self::FixedLevel => {
                "Auf dieser Ebene gibt es nur die feste Struktur. Freie Ordner gehen eine Ebene tiefer."
            }
            Self::TooDeep => "So tief lassen sich Ordner nicht verschachteln.",
            Self::Fixed => "Feste Ordner heißen wie ihre Dokumentart bzw. ihr Jahr.",
            Self::BadTarget => "Dieser Ordner passt nicht zum Eintrag.",
            Self::BadDate => "Das Datum ist ungültig.",
            Self::UnknownType => "Diese Dokumentart gibt es nicht.",
            Self::BadSender => "Der Absender darf höchstens 200 Zeichen ohne Steuerzeichen haben.",
            Self::BadNote => {
                "Die Beschreibung darf höchstens 2000 Zeichen ohne Steuerzeichen haben."
            }
            Self::DateNotInFolder => {
                "Das Datum passt nicht zum Jahr des gewählten Ordners. Bitte ein Datum aus diesem Jahr angeben."
            }
        }
    }
}

/// Prüft einen Namen.
pub fn normalize_name(raw: &str) -> Option<String> {
    text::line(raw, 1, MAX_NAME)
}

fn name_taken(c: &Connection, name: &str, except: i64) -> Result<bool, DbError> {
    Ok(c.query_row(
        "SELECT 1 FROM doc_types WHERE name = ?1 COLLATE NOCASE AND id <> ?2",
        params![name, except],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

/// Legt eine Dokumentart an.
pub fn add_doc_type(c: &Connection, raw: &str) -> Result<Result<i64, Refusal>, DbError> {
    let Some(name) = normalize_name(raw) else {
        return Ok(Err(Refusal::BadName));
    };
    if name_taken(c, &name, 0)? {
        return Ok(Err(Refusal::Taken));
    }
    c.execute(
        "INSERT INTO doc_types (id, name, created_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'doc_types'), \
         ?1, ?2)",
        params![name, token::now()],
    )?;
    Ok(Ok(c.last_insert_rowid()))
}

/// Benennt eine Dokumentart um; feste Ordner heißen danach automatisch mit.
pub fn rename_doc_type(
    c: &Connection,
    id: i64,
    raw: &str,
) -> Result<Result<bool, Refusal>, DbError> {
    let Some(name) = normalize_name(raw) else {
        return Ok(Err(Refusal::BadName));
    };
    if name_taken(c, &name, id)? {
        return Ok(Err(Refusal::Taken));
    }
    let n = c.execute(
        "UPDATE doc_types SET name = ?2 WHERE id = ?1",
        params![id, name],
    )?;
    Ok(Ok(n == 1))
}

/// Löscht eine Dokumentart, wenn sie nirgends benutzt wird.
pub fn delete_doc_type(c: &mut Connection, id: i64) -> Result<Result<bool, Refusal>, DbError> {
    let tx = c.transaction()?;
    let used: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM entries WHERE doc_type_id = ?1) \
         OR EXISTS (SELECT 1 FROM folders WHERE fixed = 'type' AND fixed_ref = ?1) \
         OR EXISTS (SELECT 1 FROM rules WHERE doc_type_id = ?1)",
        [id],
        |r| r.get(0),
    )?;
    if used {
        return Ok(Err(Refusal::InUse));
    }
    let n = tx.execute("DELETE FROM doc_types WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(Ok(n == 1))
}

fn doc_type_exists(c: &Connection, id: i64) -> Result<bool, DbError> {
    Ok(
        c.query_row("SELECT 1 FROM doc_types WHERE id = ?1", [id], |_| Ok(()))
            .optional()?
            .is_some(),
    )
}

// ------------------------------------------------------------ Ordner

/// Art eines Ordners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderKind {
    /// Frei angelegt, mit Namen.
    Free(String),
    /// Feste Ebene Dokumentart (`None`: ohne Dokumentart).
    Type(Option<i64>),
    /// Feste Ebene Jahr.
    Year(i64),
}

/// Ein Ordner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// ID.
    pub id: i64,
    /// Bereich.
    pub space_id: i64,
    /// Elternordner (`None`: direkt im Bereich).
    pub parent_id: Option<i64>,
    /// Art.
    pub kind: FolderKind,
    /// Anzeigename.
    pub label: String,
}

impl Folder {
    /// Frei angelegt (umbenennbar).
    pub fn is_free(&self) -> bool {
        matches!(self.kind, FolderKind::Free(_))
    }

    fn level(&self) -> Option<Level> {
        match self.kind {
            FolderKind::Free(_) => None,
            FolderKind::Type(_) => Some(Level::Type),
            FolderKind::Year(_) => Some(Level::Year),
        }
    }
}

/// Anzeige für „ohne Dokumentart“.
pub const NO_TYPE: &str = "Ohne Dokumentart";

const FOLDER_SQL: &str = "SELECT f.id, f.space_id, f.parent_id, f.fixed, f.fixed_ref, f.name, d.name \
     FROM folders f LEFT JOIN doc_types d ON f.fixed = 'type' AND d.id = f.fixed_ref";

fn map_folder(r: &rusqlite::Row<'_>) -> rusqlite::Result<Folder> {
    let fixed: Option<String> = r.get(3)?;
    let fixed_ref: Option<i64> = r.get(4)?;
    let name: Option<String> = r.get(5)?;
    let type_name: Option<String> = r.get(6)?;
    let (kind, label) = match fixed.as_deref() {
        Some("type") => (
            FolderKind::Type(fixed_ref),
            match fixed_ref {
                Some(_) => type_name.unwrap_or_else(|| NO_TYPE.into()),
                None => NO_TYPE.into(),
            },
        ),
        Some(_) => {
            let y = fixed_ref.unwrap_or(0);
            (FolderKind::Year(y), y.to_string())
        }
        None => {
            let n = name.unwrap_or_default();
            (FolderKind::Free(n.clone()), n)
        }
    };
    Ok(Folder {
        id: r.get(0)?,
        space_id: r.get(1)?,
        parent_id: r.get(2)?,
        kind,
        label,
    })
}

fn load(c: &Connection, id: i64) -> Result<Option<Folder>, DbError> {
    Ok(
        c.query_row(&format!("{FOLDER_SQL} WHERE f.id = ?1"), [id], map_folder)
            .optional()?,
    )
}

/// Ordner, wenn er im Bereich `space` liegt (Rechte prüft der Aufrufer).
pub fn load_in(c: &Connection, space: i64, id: i64) -> Result<Option<Folder>, DbError> {
    Ok(load(c, id)?.filter(|f| f.space_id == space))
}

/// Ordner mit Rechteprüfung über seinen Bereich.
pub fn get(
    c: &Connection,
    user: i64,
    id: i64,
    need: Role,
) -> Result<Result<(Folder, Space), Denied>, DbError> {
    let Some(f) = load(c, id)? else {
        return Ok(Err(Denied::NotFound));
    };
    Ok(spaces::require(c, user, f.space_id, need)?.map(|s| (f, s)))
}

/// Unterordner, feste zuerst (Dokumentarten alphabetisch, Jahre absteigend),
/// dann freie alphabetisch.
pub fn children(c: &Connection, space: i64, parent: Option<i64>) -> Result<Vec<Folder>, DbError> {
    let mut stmt = c.prepare(&format!(
        "{FOLDER_SQL} WHERE f.space_id = ?1 AND f.parent_id IS ?2 \
         ORDER BY CASE f.fixed WHEN 'type' THEN 0 WHEN 'year' THEN 1 ELSE 2 END, \
           CASE WHEN f.fixed = 'year' THEN -f.fixed_ref END, \
           coalesce(d.name, f.name) COLLATE NOCASE, f.id"
    ))?;
    let rows = stmt
        .query_map(params![space, parent], map_folder)?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Weg vom Bereich bis zum Ordner (für die Brotkrumen), oberster zuerst.
pub fn path(c: &Connection, id: i64) -> Result<Vec<Folder>, DbError> {
    let mut out = Vec::new();
    let mut next = Some(id);
    while let Some(fid) = next {
        if out.len() >= MAX_WALK {
            break;
        }
        let Some(f) = load(c, fid)? else { break };
        next = f.parent_id;
        out.push(f);
    }
    out.reverse();
    Ok(out)
}

/// Ob an dieser Stelle freie Ordner (und eingeordnete Einträge) liegen dürfen:
/// unter dem letzten festen Ordner, unter freien Ordnern, oder im Bereich
/// selbst, wenn die Grundstruktur leer ist.
pub fn holds_free(levels: &[Level], at: Option<&Folder>) -> bool {
    match at {
        None => levels.is_empty(),
        Some(f) if f.is_free() => true,
        Some(f) => f.level().is_some() && f.level() == levels.last().copied(),
    }
}

fn free_depth(c: &Connection, at: Option<i64>) -> Result<usize, DbError> {
    let Some(id) = at else { return Ok(0) };
    Ok(path(c, id)?.iter().filter(|f| f.is_free()).count())
}

fn free_name_taken(
    c: &Connection,
    space: i64,
    parent: Option<i64>,
    name: &str,
    except: i64,
) -> Result<bool, DbError> {
    Ok(c.query_row(
        "SELECT 1 FROM folders WHERE space_id = ?1 AND parent_id IS ?2 AND fixed IS NULL \
             AND name = ?3 COLLATE NOCASE AND id <> ?4",
        params![space, parent, name, except],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

/// Ergebnis einer Ordner-Aktion.
pub type Outcome<T> = Result<Result<T, Refusal>, Denied>;

/// Legt einen freien Ordner an (braucht „Schreiben“).
pub fn create_free(
    c: &mut Connection,
    user: i64,
    space: i64,
    parent: Option<i64>,
    raw: &str,
) -> Result<Outcome<i64>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = spaces::require(&tx, user, space, Role::Write)? {
        return Ok(Err(d));
    }
    let at = match parent {
        Some(p) => match load(&tx, p)? {
            Some(f) if f.space_id == space => Some(f),
            _ => return Ok(Err(Denied::NotFound)),
        },
        None => None,
    };
    let Some(name) = normalize_name(raw) else {
        return Ok(Ok(Err(Refusal::BadName)));
    };
    if !holds_free(structure(&tx)?, at.as_ref()) {
        return Ok(Ok(Err(Refusal::FixedLevel)));
    }
    if free_depth(&tx, parent)? >= MAX_FREE_DEPTH {
        return Ok(Ok(Err(Refusal::TooDeep)));
    }
    if free_name_taken(&tx, space, parent, &name, 0)? {
        return Ok(Ok(Err(Refusal::Taken)));
    }
    tx.execute(
        "INSERT INTO folders (id, space_id, parent_id, name, created_by, created_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'folders'), \
         ?1, ?2, ?3, ?4, ?5)",
        params![space, parent, name, user, token::now()],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Ok(Ok(id)))
}

/// Benennt einen freien Ordner um (braucht „Schreiben“).
pub fn rename_free(
    c: &mut Connection,
    user: i64,
    id: i64,
    raw: &str,
) -> Result<Outcome<()>, DbError> {
    let tx = c.transaction()?;
    let f = match get(&tx, user, id, Role::Write)? {
        Ok((f, _)) => f,
        Err(d) => return Ok(Err(d)),
    };
    if !f.is_free() {
        return Ok(Ok(Err(Refusal::Fixed)));
    }
    let Some(name) = normalize_name(raw) else {
        return Ok(Ok(Err(Refusal::BadName)));
    };
    if free_name_taken(&tx, f.space_id, f.parent_id, &name, id)? {
        return Ok(Ok(Err(Refusal::Taken)));
    }
    tx.execute(
        "UPDATE folders SET name = ?2 WHERE id = ?1",
        params![id, name],
    )?;
    tx.commit()?;
    Ok(Ok(Ok(())))
}

/// Löscht einen leeren Ordner (braucht „Schreiben“). Gibt den Elternordner
/// zurück, damit die Seite dorthin wechseln kann.
pub fn delete(c: &mut Connection, user: i64, id: i64) -> Result<Outcome<Option<i64>>, DbError> {
    let tx = c.transaction()?;
    let f = match get(&tx, user, id, Role::Write)? {
        Ok((f, _)) => f,
        Err(d) => return Ok(Err(d)),
    };
    let busy: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM folders WHERE parent_id = ?1) \
         OR EXISTS (SELECT 1 FROM entries WHERE folder_id = ?1)",
        [id],
        |r| r.get(0),
    )?;
    if busy {
        return Ok(Ok(Err(Refusal::InUse)));
    }
    tx.execute("DELETE FROM folders WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(Ok(Ok(f.parent_id)))
}

/// Fester Ordner unter `parent`; legt ihn an, wenn er fehlt.
fn ensure_fixed(
    c: &Connection,
    space: i64,
    parent: Option<i64>,
    level: Level,
    value: Option<i64>,
    user: Option<i64>,
) -> Result<i64, DbError> {
    let found = c
        .query_row(
            "SELECT id FROM folders WHERE space_id = ?1 AND parent_id IS ?2 \
             AND fixed = ?3 AND fixed_ref IS ?4",
            params![space, parent, level.as_str(), value],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(id) = found {
        return Ok(id);
    }
    c.execute(
        "INSERT INTO folders (id, space_id, parent_id, fixed, fixed_ref, created_by, created_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'folders'), \
         ?1, ?2, ?3, ?4, ?5, ?6)",
        params![space, parent, level.as_str(), value, user, token::now()],
    )?;
    Ok(c.last_insert_rowid())
}

/// Der feste Ordner, in den ein Eintrag mit dieser Dokumentart und diesem
/// Jahr gehört; fehlende Ebenen werden angelegt. `None` bei leerer
/// Grundstruktur (dann liegt der Eintrag direkt im Bereich). `user`: für wen
/// die Ordner entstehen (`None`: Konto gelöscht).
pub fn fixed_leaf(
    c: &Connection,
    space: i64,
    doc_type: Option<i64>,
    year: i64,
    user: impl Into<Option<i64>>,
) -> Result<Option<i64>, DbError> {
    let user = user.into();
    let mut at = None;
    for level in structure(c)? {
        let value = match level {
            Level::Type => doc_type,
            Level::Year => Some(year),
        };
        at = Some(ensure_fixed(c, space, at, *level, value, user)?);
    }
    Ok(at)
}

/// Wie `fixed_leaf`, legt aber nichts an: `None`, wenn der Weg (noch) fehlt.
pub fn find_leaf(
    c: &Connection,
    space: i64,
    doc_type: Option<i64>,
    year: i64,
) -> Result<Option<Option<i64>>, DbError> {
    let mut at = None;
    for level in structure(c)? {
        let value = match level {
            Level::Type => doc_type,
            Level::Year => Some(year),
        };
        let found = c
            .query_row(
                "SELECT id FROM folders WHERE space_id = ?1 AND parent_id IS ?2 \
                 AND fixed = ?3 AND fixed_ref IS ?4",
                params![space, at, level.as_str(), value],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        match found {
            Some(id) => at = Some(id),
            None => return Ok(None),
        }
    }
    Ok(Some(at))
}

/// Weg des festen Ordners als Text, auch wenn es ihn noch nicht gibt.
pub fn leaf_label(c: &Connection, doc_type: Option<i64>, year: i64) -> Result<String, DbError> {
    let mut parts = Vec::new();
    for level in structure(c)? {
        parts.push(match (level, doc_type) {
            (Level::Year, _) => year.to_string(),
            (Level::Type, None) => NO_TYPE.to_owned(),
            (Level::Type, Some(t)) => {
                c.query_row("SELECT name FROM doc_types WHERE id = ?1", [t], |r| {
                    r.get(0)
                })?
            }
        });
    }
    Ok(parts.join(" › "))
}

/// Werte der festen Ebenen über einem Ordner: Dokumentart (`Some(None)`:
/// „ohne“, `None`: keine solche Ebene) und Jahr.
pub fn fixed_values(
    c: &Connection,
    folder: i64,
) -> Result<(Option<Option<i64>>, Option<i64>), DbError> {
    let mut doc_type = None;
    let mut year = None;
    for f in path(c, folder)? {
        match f.kind {
            FolderKind::Type(t) => doc_type = Some(t),
            FolderKind::Year(y) => year = Some(y),
            FolderKind::Free(_) => {}
        }
    }
    Ok((doc_type, year))
}

/// Alle freien Ordner eines Bereichs mit Pfad (für „Speichern unter“),
/// höchstens `limit` Stück.
pub fn free_targets(
    c: &Connection,
    space: i64,
    limit: usize,
) -> Result<Vec<(i64, String)>, DbError> {
    let mut out = Vec::new();
    walk_free(c, space, None, "", 0, limit, &mut out)?;
    Ok(out)
}

fn walk_free(
    c: &Connection,
    space: i64,
    at: Option<i64>,
    prefix: &str,
    depth: usize,
    limit: usize,
    out: &mut Vec<(i64, String)>,
) -> Result<(), DbError> {
    // Feste Ebenen plus freie Ordner darunter.
    if depth >= MAX_FREE_DEPTH + 2 {
        return Ok(());
    }
    for f in children(c, space, at)? {
        if out.len() >= limit {
            break;
        }
        let label = if prefix.is_empty() {
            f.label.clone()
        } else {
            format!("{prefix} › {}", f.label)
        };
        if f.is_free() {
            out.push((f.id, label.clone()));
        }
        walk_free(c, space, Some(f.id), &label, depth + 1, limit, out)?;
    }
    Ok(())
}

/// Mögliche Ziele unter einem festen Ordner: er selbst und alle freien Ordner
/// darunter, mit Pfad ab dem festen Ordner (für die Auswahl am Eintrag).
pub fn targets_below(
    c: &Connection,
    space: i64,
    leaf: Option<i64>,
) -> Result<Vec<(Option<i64>, String)>, DbError> {
    let mut out = vec![(leaf, String::new())];
    collect_free(c, space, leaf, "", 0, &mut out)?;
    Ok(out)
}

fn collect_free(
    c: &Connection,
    space: i64,
    at: Option<i64>,
    prefix: &str,
    depth: usize,
    out: &mut Vec<(Option<i64>, String)>,
) -> Result<(), DbError> {
    if depth >= MAX_FREE_DEPTH {
        return Ok(());
    }
    for f in children(c, space, at)?.into_iter().filter(Folder::is_free) {
        let label = if prefix.is_empty() {
            f.label.clone()
        } else {
            format!("{prefix} › {}", f.label)
        };
        out.push((Some(f.id), label.clone()));
        collect_free(c, space, Some(f.id), &label, depth + 1, out)?;
    }
    Ok(())
}

/// Ob ein Eintrag mit dieser Dokumentart und diesem Jahr in `folder` liegen
/// darf: im festen Ordner dafür oder in einem freien Ordner, dessen feste
/// Ebenen dazu passen. Die Ebenen dürfen aus einer früheren Grundstruktur
/// stammen, denn vorhandene Ordner bleiben nutzbar.
pub fn accepts(
    c: &Connection,
    space: i64,
    folder: Option<i64>,
    doc_type: Option<i64>,
    year: i64,
) -> Result<bool, DbError> {
    if find_leaf(c, space, doc_type, year)? == Some(folder) {
        return Ok(true);
    }
    let Some(id) = folder else { return Ok(false) };
    let p = path(c, id)?;
    // Unbekannter Ordner, abgebrochene Kette oder anderer Bereich: kein Ziel.
    if p.len() >= MAX_WALK
        || p.first().is_none_or(|f| f.parent_id.is_some())
        || p.iter().any(|f| f.space_id != space)
    {
        return Ok(false);
    }
    Ok(p.last().is_some_and(Folder::is_free)
        && p.iter().all(|f| match f.kind {
            FolderKind::Type(t) => t == doc_type,
            FolderKind::Year(y) => y == year,
            FolderKind::Free(_) => true,
        }))
}

/// Jahr, unter dem ein Eintrag liegt: das des Datums, ohne Datum das seines
/// Ordners, sonst das der Ablage. So bleibt ein Eintrag ohne Datum in dem
/// Jahr, in das er gelegt wurde.
pub fn filing_year(
    c: &Connection,
    doc_date: Option<&str>,
    folder: Option<i64>,
    created_at: i64,
) -> Result<i64, DbError> {
    if let (None, Some(f)) = (doc_date, folder)
        && let (_, Some(y)) = fixed_values(c, f)?
    {
        return Ok(y);
    }
    Ok(year_of(doc_date, created_at))
}

// ------------------------------------------------------------ Datum

/// Prüft ein Datum `JJJJ-MM-TT` aus einem Formular.
pub fn parse_date(raw: &str) -> Result<Option<String>, Refusal> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let mut parts = t.split('-');
    let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Refusal::BadDate);
    };
    if y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return Err(Refusal::BadDate);
    }
    // Nur Ziffern: `parse` nähme sonst auch ein Vorzeichen („+1“).
    if ![y, m, d]
        .iter()
        .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(Refusal::BadDate);
    }
    let (Ok(y), Ok(m), Ok(d)) = (y.parse::<i32>(), m.parse::<u8>(), d.parse::<u8>()) else {
        return Err(Refusal::BadDate);
    };
    let Ok(month) = time::Month::try_from(m) else {
        return Err(Refusal::BadDate);
    };
    if !(1..=9999).contains(&y) || time::Date::from_calendar_date(y, month, d).is_err() {
        return Err(Refusal::BadDate);
    }
    Ok(Some(t.to_owned()))
}

/// Jahr eines Eintrags: aus dem Dokumentdatum, sonst aus dem Ablagedatum (UTC).
pub fn year_of(doc_date: Option<&str>, created_at: i64) -> i64 {
    doc_date
        .and_then(|d| d.get(..4))
        .and_then(|y| y.parse().ok())
        .unwrap_or_else(|| {
            time::OffsetDateTime::from_unix_timestamp(created_at)
                .map_or(1970, |t| i64::from(t.year()))
        })
}

/// Prüft, ob eine Dokumentart (falls gesetzt) existiert.
pub fn check_doc_type(c: &Connection, id: Option<i64>) -> Result<Result<(), Refusal>, DbError> {
    Ok(match id {
        Some(i) if !doc_type_exists(c, i)? => Err(Refusal::UnknownType),
        _ => Ok(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_years() {
        assert_eq!(parse_date(""), Ok(None));
        assert_eq!(parse_date(" 2024-02-29 "), Ok(Some("2024-02-29".into())));
        for bad in [
            "2023-02-29",
            "2024-13-01",
            "24-01-01",
            "2024-1-01",
            "abcd-ef-gh",
            "2024-01-01-x",
            "2024-+1-01",
            "+999-01-01",
        ] {
            assert_eq!(parse_date(bad), Err(Refusal::BadDate), "{bad}");
        }
        assert_eq!(year_of(Some("1999-05-01"), 0), 1999);
        assert_eq!(year_of(None, 1_700_000_000), 2023);
    }

    #[test]
    fn free_folders_only_below_fixed_levels() {
        let leaf = |kind| Folder {
            id: 1,
            space_id: 1,
            parent_id: None,
            kind,
            label: String::new(),
        };
        let both = [Level::Type, Level::Year];
        assert!(!holds_free(&both, None));
        assert!(!holds_free(&both, Some(&leaf(FolderKind::Type(None)))));
        assert!(holds_free(&both, Some(&leaf(FolderKind::Year(2024)))));
        assert!(holds_free(&both, Some(&leaf(FolderKind::Free("x".into())))));
        assert!(holds_free(&[], None));
        assert!(!holds_free(&[], Some(&leaf(FolderKind::Year(2024)))));
        assert_eq!(structure_of("year"), &[Level::Year]);
        assert_eq!(structure_of("unbekannt"), &[Level::Type, Level::Year]);
    }
}
