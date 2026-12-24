//! Einträge: das gemeinsame Datenmodell für Dateien, Notizen, Karten und Mails.
//!
//! Jeder Eintrag gehört zu genau einem Bereich. **Rechte kommen nur vom Bereich**
//! und werden ausschließlich über `spaces::require` geprüft; ein Eintrag in einem
//! Bereich ohne Zugriff verhält sich wie einer, den es nicht gibt.
//!
//! Dateien: Upload verschlüsselt in die Ablage (`blobs`), dann unter der
//! Ablage-Sperre abschließen und den Eintrag schreiben. Die Doppel-Erkennung
//! meldet nur gleiche Dateien in Bereichen, die das Konto lesen darf; dass eine
//! Datei woanders schon liegt, bleibt unsichtbar (gespeichert wird sie trotzdem
//! nur einmal).

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};
use tokio::io::AsyncRead;

use crate::{
    blobs::{BlobError, Guard, Stored},
    db::{Db, DbError},
    folders::{self, Refusal},
    quota::{self, Full, Quota, Usage},
    spaces::{self, Denied, Role},
    token,
};

/// Art eines Eintrags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Hochgeladene Datei.
    File,
    /// Notiz.
    Note,
    /// Karte auf einem Board.
    Card,
    /// E-Mail.
    Mail,
}

impl Kind {
    /// Wert in der DB.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Note => "note",
            Self::Card => "card",
            Self::Mail => "mail",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        [Self::File, Self::Note, Self::Card, Self::Mail]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

/// Ein Eintrag.
#[derive(Debug, Clone)]
pub struct Entry {
    /// ID.
    pub id: i64,
    /// Bereich.
    pub space_id: i64,
    /// Art.
    pub kind: Kind,
    /// Titel.
    pub title: String,
    /// Ursprünglicher Dateiname (nur Anzeige, nie als Pfad benutzt).
    pub file_name: Option<String>,
    /// Medientyp, vom Server erkannt.
    pub media_type: Option<String>,
    /// Datei in der Ablage.
    pub blob: Option<Stored>,
    /// Angelegt von (fehlt, wenn das Konto gelöscht wurde).
    pub created_by: Option<i64>,
    /// Angelegt (Unix-Sekunden).
    pub created_at: i64,
    /// Geändert (Unix-Sekunden).
    pub updated_at: i64,
    /// Dokumentart.
    pub doc_type_id: Option<i64>,
    /// Datum des Dokuments `JJJJ-MM-TT`.
    pub doc_date: Option<String>,
    /// Ordner (`None`: direkt im Bereich).
    pub folder_id: Option<i64>,
    /// Eingeordnet?
    pub filed: bool,
    /// „Manuelle Eingabe / top secret“: nie maschinell lesen.
    pub secret: bool,
    /// Inhaltssuche aktiv: Text wird gespeichert.
    pub content_search: bool,
    /// Absender (manuelle Angabe).
    pub sender: Option<String>,
    /// Beschreibung (manuelle Angabe).
    pub note: Option<String>,
}

const ENTRY_COLS: &str = "e.id, e.space_id, e.kind, e.title, e.file_name, e.media_type, \
     b.name, b.sha256, b.size, e.created_by, e.created_at, e.updated_at, \
     e.doc_type_id, e.doc_date, e.folder_id, e.filed_at IS NOT NULL, \
     e.secret, e.sender, e.note, e.content_search";
/// Spalten nach `ENTRY_COLS` beginnen bei diesem Index.
const AFTER_ENTRY: usize = 20;
const ENTRY_FROM: &str = "entries e LEFT JOIN blobs b ON b.id = e.blob_id";

fn blob32(v: Option<Vec<u8>>) -> Option<[u8; 32]> {
    v.and_then(|v| v.try_into().ok())
}

fn map_entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Entry>> {
    let kind: String = r.get(2)?;
    let Some(kind) = Kind::parse(&kind) else {
        return Ok(None);
    };
    let blob = match (
        blob32(r.get(6)?),
        blob32(r.get(7)?),
        r.get::<_, Option<i64>>(8)?,
    ) {
        (Some(name), Some(sha256), Some(size)) => Some(Stored {
            name,
            sha256,
            size: u64::try_from(size).unwrap_or(0),
        }),
        _ => None,
    };
    Ok(Some(Entry {
        id: r.get(0)?,
        space_id: r.get(1)?,
        kind,
        title: r.get(3)?,
        file_name: r.get(4)?,
        media_type: r.get(5)?,
        blob,
        created_by: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
        doc_type_id: r.get(12)?,
        doc_date: r.get(13)?,
        folder_id: r.get(14)?,
        filed: r.get(15)?,
        secret: r.get(16)?,
        sender: r.get(17)?,
        note: r.get(18)?,
        content_search: r.get(19)?,
    }))
}

/// Höchstlänge eines Titels in Zeichen.
pub const MAX_TITLE: usize = 200;

/// Prüft einen Titel: 1 bis [`MAX_TITLE`] Zeichen, keine Steuerzeichen.
pub fn normalize_title(raw: &str) -> Option<String> {
    crate::text::line(raw, 1, MAX_TITLE)
}

/// Macht aus einem vom Browser gemeldeten Dateinamen einen reinen Anzeigenamen:
/// nur der letzte Pfadteil, ohne Steuerzeichen, höchstens 255 Zeichen.
pub fn normalize_file_name(raw: &str) -> Option<String> {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = crate::text::strip_hidden(last).take(255).collect();
    let clean = clean.trim();
    (!clean.is_empty() && clean != "." && clean != "..").then(|| clean.to_owned())
}

/// Erlaubter Medientyp: `typ/untertyp` aus Kleinbuchstaben, Ziffern und `+-.`.
pub fn valid_media_type(s: &str) -> bool {
    let ok = |p: &str| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+-.".contains(&b))
    };
    s.len() <= 100 && s.split_once('/').is_some_and(|(a, b)| ok(a) && ok(b))
}

/// Compound File (OLE2): .msg, alte Office-Dateien. Was genau, zeigt erst der
/// Hilfsprozess.
pub const CFB: &str = "application/x-cfb";
/// Vom Hilfsprozess bestätigte Outlook-Nachricht.
pub const OUTLOOK_MSG: &str = "application/vnd.ms-outlook";

/// Erkennt einige Dateiarten am Inhalt (erste Bytes). Was der Browser als Typ
/// oder Endung schickt, wird nie übernommen.
pub fn sniff(head: &[u8]) -> Option<&'static str> {
    const TYPES: [(&[u8], &str); 6] = [
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF8", "image/gif"),
        (b"%PDF-", "application/pdf"),
        (b"PK\x03\x04", "application/zip"),
        (b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1", CFB),
    ];
    if head.len() >= 12 && head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    TYPES
        .iter()
        .find(|(magic, _)| head.starts_with(magic))
        .map(|(_, t)| *t)
}

/// Gleiche Datei in einem lesbaren Bereich.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicate {
    /// Eintrag.
    pub entry_id: i64,
    /// Titel.
    pub title: String,
    /// Bereich.
    pub space_id: i64,
}

/// Einträge mit derselben Datei in Bereichen, die `user` lesen darf.
pub fn duplicates(c: &Connection, user: i64, sha256: &[u8; 32]) -> Result<Vec<Duplicate>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT e.id, e.title, e.space_id FROM entries e JOIN blobs b ON b.id = e.blob_id \
         WHERE b.sha256 = ?2 AND e.space_id IN ({}) ORDER BY e.id",
        spaces::READABLE_IDS_SQL
    ))?;
    let rows = stmt.query_map(params![user, sha256.as_slice()], |r| {
        Ok(Duplicate {
            entry_id: r.get(0)?,
            title: r.get(1)?,
            space_id: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Angaben zu einer neuen Datei.
#[derive(Debug, Clone)]
pub struct NewFile {
    /// Zielbereich.
    pub space_id: i64,
    /// Titel (geprüft mit [`normalize_title`]).
    pub title: String,
    /// Anzeigename (geprüft mit [`normalize_file_name`]).
    pub file_name: Option<String>,
    /// Medientyp (geprüft mit [`valid_media_type`]).
    pub media_type: Option<String>,
    /// Einordnung beim Hochladen; `None`: noch nicht eingeordnet.
    pub place: Option<Details>,
    /// Anhang dieser Nachricht: übernimmt deren Einordnung, in derselben
    /// Transaktion. Ist die Nachricht weg, „top secret“ oder in einem anderen
    /// Bereich, wird nichts angelegt ([`Denied::NotFound`]).
    pub parent: Option<i64>,
}

/// Angaben zum Einordnen: beim Hochladen und auf der Eintragsseite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    /// Dokumentart.
    pub doc_type: Option<i64>,
    /// Datum `JJJJ-MM-TT` (geprüft mit `folders::parse_date`).
    pub doc_date: Option<String>,
    /// Ordner; `None`: fester Ordner nach Dokumentart und Jahr.
    pub folder: Option<i64>,
    /// Jahr des gewählten Ordners, wenn kein Datum angegeben ist (setzt
    /// [`fill_from_folder`]).
    pub folder_year: Option<i64>,
    /// Nie maschinell lesen.
    pub secret: bool,
    /// Absender (geprüft mit [`normalize_sender`]).
    pub sender: Option<String>,
    /// Beschreibung (geprüft mit [`normalize_note`]).
    pub note: Option<String>,
    /// Nur beim Ablegen: Inhaltssuche aktivieren (bei `secret` aus).
    pub content_search: bool,
    /// Nur beim Ablegen: Tags (geprüft mit [`crate::tags::normalize`]).
    pub tags: Vec<String>,
}

/// Längster Absender.
pub const MAX_SENDER: usize = 200;
/// Längste Beschreibung.
pub const MAX_NOTE: usize = 2000;

/// Absender: leer = keiner, sonst eine Zeile ohne versteckte Zeichen.
pub fn normalize_sender(raw: &str) -> Result<Option<String>, Refusal> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    crate::text::line(raw, 1, MAX_SENDER)
        .map(Some)
        .ok_or(Refusal::BadSender)
}

/// Beschreibung: leer = keine; Zeilenumbrüche erlaubt, sonst keine versteckten Zeichen.
pub fn normalize_note(raw: &str) -> Result<Option<String>, Refusal> {
    let t = raw.trim().replace("\r\n", "\n");
    if t.is_empty() {
        return Ok(None);
    }
    let ok =
        t.chars().count() <= MAX_NOTE && !t.chars().any(|c| c != '\n' && crate::text::is_hidden(c));
    if ok {
        Ok(Some(t))
    } else {
        Err(Refusal::BadNote)
    }
}

/// Ergänzt Dokumentart und Jahr aus einem gewählten Ordner und prüft, ob die
/// eingegebenen Werte dazu passen (für „Speichern unter“ beim Hochladen).
pub fn fill_from_folder(
    c: &Connection,
    space: i64,
    d: &mut Details,
    now: i64,
) -> Result<Result<(), Refusal>, DbError> {
    let Some(folder) = d.folder else {
        return Ok(Ok(()));
    };
    match folders::load_in(c, space, folder)? {
        Some(f) if f.is_free() => {}
        _ => return Ok(Err(Refusal::BadTarget)),
    }
    let (doc_type, year) = folders::fixed_values(c, folder)?;
    if let Some(t) = doc_type {
        match d.doc_type {
            None => d.doc_type = t,
            Some(mine) if Some(mine) == t => {}
            Some(_) => return Ok(Err(Refusal::BadTarget)),
        }
    }
    if let Some(y) = year {
        match d.doc_date.as_deref() {
            // Ohne Datum gilt das Jahr des Ordners.
            None => d.folder_year = Some(y),
            Some(date) if folders::year_of(Some(date), now) != y => {
                return Ok(Err(Refusal::DateNotInFolder));
            }
            Some(_) => {}
        }
    }
    Ok(Ok(()))
}

/// Prüft die Einordnung im Bereich `space` und liefert den Ordner. Fehlende
/// feste Ordner werden angelegt (nur in einer Transaktion mit Schreibrecht).
pub fn resolve_folder(
    c: &Connection,
    user: i64,
    space: i64,
    d: &Details,
    created_at: i64,
) -> Result<Result<Option<i64>, Refusal>, DbError> {
    if let Err(r) = folders::check_doc_type(c, d.doc_type)? {
        return Ok(Err(r));
    }
    let year = match (d.doc_date.as_deref(), d.folder_year) {
        (None, Some(y)) => y,
        (date, _) => folders::year_of(date, created_at),
    };
    if d.folder.is_none() {
        return Ok(Ok(folders::fixed_leaf(c, space, d.doc_type, year, user)?));
    }
    Ok(if folders::accepts(c, space, d.folder, d.doc_type, year)? {
        Ok(d.folder)
    } else {
        Err(Refusal::BadTarget)
    })
}

/// Ergebnis beim Anlegen.
#[derive(Debug, Clone)]
pub struct Added {
    /// Neuer Eintrag.
    pub id: i64,
    /// Gleiche Dateien, die das Konto schon sehen konnte (ohne den neuen Eintrag).
    pub duplicates: Vec<Duplicate>,
    /// Einordnung gewünscht, aber nicht mehr möglich (z. B. Ordner inzwischen
    /// gelöscht): der Eintrag liegt dann unter „noch nicht eingeordnet“.
    pub unfiled: bool,
}

/// Warum eine Datei nicht eingetragen wird.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Kein Zugriff.
    Denied(Denied),
    /// Kontingent des Kontos erreicht.
    Full(Full),
}

impl From<Denied> for Refused {
    fn from(d: Denied) -> Self {
        Self::Denied(d)
    }
}

/// Schreibt den Eintrag zu einer fertig abgelegten Datei. Prüft „Schreiben“ im
/// Zielbereich und das Kontingent in derselben Transaktion.
pub fn insert_file(
    c: &mut Connection,
    user: i64,
    f: &NewFile,
    s: &Stored,
    quota: Quota,
) -> Result<Result<Added, Refused>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = spaces::require(&tx, user, f.space_id, Role::Write)? {
        return Ok(Err(d.into()));
    }
    let add = Usage {
        bytes: s.size,
        entries: 1,
    };
    if let Err(full) = quota::check(&tx, user, quota, add)? {
        return Ok(Err(Refused::Full(full)));
    }
    let dups = duplicates(&tx, user, &s.sha256)?;
    let now = token::now();
    let size = i64::try_from(s.size).unwrap_or(i64::MAX);
    // Nur saubere Medientypen speichern, alles andere bleibt „unbekannt“.
    let media_type = f.media_type.as_deref().filter(|t| valid_media_type(t));
    tx.execute(
        "INSERT INTO blobs (id, name, sha256, size, created_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'blobs'), \
         ?1, ?2, ?3, ?4) \
         ON CONFLICT (name) DO NOTHING",
        params![s.name.as_slice(), s.sha256.as_slice(), size, now],
    )?;
    let blob_id: i64 = tx.query_row(
        "SELECT id FROM blobs WHERE name = ?1",
        [s.name.as_slice()],
        |r| r.get(0),
    )?;
    // Anhang: Einordnung der Nachricht übernehmen (Dokumentart, Datum, Ordner).
    let inherited = match f.parent {
        Some(p) => {
            let row = tx
                .query_row(
                    "SELECT doc_type_id, doc_date, folder_id, filed_at, content_search \
                     FROM entries WHERE id = ?1 AND space_id = ?2 AND secret = 0",
                    params![p, f.space_id],
                    |r| {
                        Ok((
                            (
                                r.get::<_, Option<i64>>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, Option<i64>>(2)?,
                                r.get::<_, Option<i64>>(3)?,
                            ),
                            r.get::<_, bool>(4)?,
                        ))
                    },
                )
                .optional()?;
            match row {
                Some(r) => Some(r),
                None => return Ok(Err(Denied::NotFound.into())),
            }
        }
        None => None,
    };
    let details = f.place.clone().unwrap_or_default();
    let folder = match &f.place {
        Some(d) => resolve_folder(&tx, user, f.space_id, d, now)?.ok(),
        None => None,
    };
    // `Some(None)`: eingeordnet direkt im Bereich (leere Grundstruktur).
    let filed = folder.is_some();
    let unfiled = f.place.is_some() && !filed;
    // Dokumentart und Datum bleiben auch, wenn der Ordner nicht mehr passt.
    let doc_type_ok = folders::check_doc_type(&tx, details.doc_type)?.is_ok();
    // Anhänge übernehmen die Inhaltssuche der Nachricht.
    let content_search = match &inherited {
        Some((_, cs)) => *cs,
        None => details.content_search && !details.secret,
    };
    let (doc_type, doc_date, folder_id, filed_at) = match inherited {
        Some((i, _)) => i,
        None => (
            details.doc_type.filter(|_| doc_type_ok),
            details.doc_date.clone(),
            folder.flatten(),
            filed.then_some(now),
        ),
    };
    tx.execute(
        "INSERT INTO entries (id, space_id, kind, title, blob_id, file_name, media_type, \
         created_by, created_at, updated_at, doc_type_id, doc_date, folder_id, \
         filed_at, secret, sender, note, parent_id, parts_done, content_search) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'entries'), \
         ?1, 'file', ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, \
         ?15, ?16, ?17)",
        params![
            f.space_id,
            f.title,
            blob_id,
            f.file_name,
            media_type,
            user,
            now,
            doc_type,
            doc_date,
            folder_id,
            filed_at,
            details.secret,
            details.sender,
            details.note,
            f.parent,
            // Anhänge werden nie weiter zerlegt (Tiefe 1), auch wenn die
            // Nachricht später gelöscht wird.
            f.parent.is_some(),
            content_search,
        ],
    )?;
    let id = tx.last_insert_rowid();
    crate::tags::add_all(&tx, id, &details.tags)?;
    tx.commit()?;
    Ok(Ok(Added {
        id,
        duplicates: dups,
        unfiled,
    }))
}

/// Fehler beim Speichern einer Datei.
#[derive(Debug)]
pub enum StoreError {
    /// Datenbank.
    Db(DbError),
    /// Ablage.
    Blob(BlobError),
    /// Kontingent des Kontos erreicht.
    Full(Full),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(e) => e.fmt(f),
            Self::Blob(e) => e.fmt(f),
            Self::Full(_) => f.write_str("Kontingent des Kontos erreicht"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<DbError> for StoreError {
    fn from(e: DbError) -> Self {
        Self::Db(e)
    }
}

impl From<BlobError> for StoreError {
    fn from(e: BlobError) -> Self {
        Self::Blob(e)
    }
}

/// Speichert eine hochgeladene Datei als Eintrag: Rechte vorab prüfen (damit
/// ohne Rechte gar nichts gelesen wird), verschlüsselt ablegen, unter der
/// Ablage-Sperre abschließen und eintragen (dabei Rechte erneut prüfen).
pub async fn store_file(
    db: &Db,
    user: i64,
    f: NewFile,
    input: impl AsyncRead + Unpin,
    max: u64,
) -> Result<Result<Added, Denied>, StoreError> {
    let space = f.space_id;
    let quota = db.quota();
    // Vorab, damit niemand mehr überträgt, als noch passt. Genau geprüft wird
    // beim Eintragen.
    let ready = db
        .call(move |c| {
            if let Err(d) = spaces::require(c, user, space, Role::Write)? {
                return Ok(Err(d.into()));
            }
            let add = Usage {
                bytes: 0,
                entries: 1,
            };
            if let Err(full) = quota::check(c, user, quota, add)? {
                return Ok(Err(Refused::Full(full)));
            }
            Ok(Ok(quota.bytes.saturating_sub(quota::usage(c, user)?.bytes)))
        })
        .await?;
    let left = match ready {
        Ok(left) => left,
        Err(Refused::Denied(d)) => return Ok(Err(d)),
        Err(Refused::Full(full)) => return Err(StoreError::Full(full)),
    };
    let pending = match db.blobs().write(input, max.min(left)).await {
        Err(BlobError::TooLarge) if left < max => return Err(StoreError::Full(Full::Bytes)),
        r => r?,
    };
    let blobs = db.blobs();
    let guard = blobs.lock().await;
    let (stored, created) = blobs.finish(&guard, pending).await?;
    // Nicht die Grenze von oben: Ein Upload dauert bis zu 30 Minuten, inzwischen
    // kann ein Admin sie geändert haben.
    let live = db.clone();
    let res = db
        .call(move |c| insert_file(c, user, &f, &stored, live.quota()))
        .await;
    if created && !matches!(res, Ok(Ok(_))) {
        // Rechte inzwischen entzogen oder DB-Fehler: die eben abgelegte Datei
        // wegräumen, sofern sie keine DB-Zeile hat. Fehler dabei nur protokollieren,
        // damit der eigentliche Grund beim Aufrufer ankommt.
        let name = stored.name;
        let known = db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM blobs WHERE name = ?1",
                    [name.as_slice()],
                    |r| r.get::<_, i64>(0),
                )? > 0)
            })
            .await;
        if matches!(known, Ok(false))
            && let Err(e) = blobs.remove(&guard, &name).await
        {
            tracing::error!(error = %e, "Dateiablage: Aufräumen nach Fehler fehlgeschlagen");
        }
    }
    match res? {
        Ok(added) => Ok(Ok(added)),
        Err(Refused::Denied(d)) => Ok(Err(d)),
        Err(Refused::Full(full)) => Err(StoreError::Full(full)),
    }
}

/// Ein Eintrag, wenn `user` im Bereich mindestens `need` darf.
pub fn get(
    c: &Connection,
    user: i64,
    id: i64,
    need: Role,
) -> Result<Result<Entry, Denied>, DbError> {
    let entry = c
        .query_row(
            &format!("SELECT {ENTRY_COLS} FROM {ENTRY_FROM} WHERE e.id = ?1"),
            [id],
            map_entry,
        )
        .optional()?
        .flatten();
    let Some(entry) = entry else {
        return Ok(Err(Denied::NotFound));
    };
    Ok(match spaces::require(c, user, entry.space_id, need)? {
        Ok(_) => Ok(entry),
        // Wer den Bereich nicht sieht, sieht auch den Eintrag nicht.
        Err(d) => Err(d),
    })
}

/// Eine Datei, die `user` ändern darf. Notizen und Karten haben eigene Wege:
/// Zu ihnen gehört mehr als der Eintrag (Versionen, Platz auf dem Board).
fn get_file(c: &Connection, user: i64, id: i64) -> Result<Result<Entry, Denied>, DbError> {
    Ok(match get(c, user, id, Role::Write)? {
        Ok(e) if e.kind == Kind::File => Ok(e),
        Ok(_) => Err(Denied::NotFound),
        Err(d) => Err(d),
    })
}

/// Ein Eintrag mit dem Namen seines Bereichs und dem Stand der Vorschau.
#[derive(Debug, Clone)]
pub struct Listed {
    /// Eintrag.
    pub entry: Entry,
    /// Name des Bereichs (privat: leer).
    pub space_name: String,
    /// Privater Bereich?
    pub private: bool,
    /// Vorschaubild: `None` noch nicht versucht, `Some(false)` nicht möglich.
    pub preview: Option<bool>,
}

/// Auswahl für Listen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// Nur Einträge, die noch nicht eingeordnet sind.
    Unfiled,
    /// Nur Bilder.
    Images,
}

/// Bildarten, die eine Vorschau bekommen.
pub const PREVIEW_TYPES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

/// Einträge aus allen Bereichen, die `user` lesen darf, neueste zuerst.
/// `before`: nur Einträge mit kleinerer ID (zum Weiterblättern).
pub fn query(
    c: &Connection,
    user: i64,
    filter: Filter,
    before: Option<i64>,
    limit: i64,
) -> Result<Vec<Listed>, DbError> {
    let cond = match filter {
        Filter::Unfiled => "e.filed_at IS NULL",
        Filter::Images => "e.media_type LIKE 'image/%'",
    };
    let mut stmt = c.prepare(&format!(
        "SELECT {ENTRY_COLS}, s.name, s.kind, \
         CASE WHEN p.blob_id IS NULL THEN NULL ELSE p.thumb IS NOT NULL END \
         FROM {ENTRY_FROM} JOIN spaces s ON s.id = e.space_id \
         LEFT JOIN previews p ON p.blob_id = e.blob_id \
         WHERE {cond} AND e.id < ?2 AND e.space_id IN ({}) ORDER BY e.id DESC LIMIT ?3",
        spaces::READABLE_IDS_SQL
    ))?;
    let rows = stmt.query_map(params![user, before.unwrap_or(i64::MAX), limit], |r| {
        let space_name: String = r.get(AFTER_ENTRY)?;
        let private = r.get::<_, String>(AFTER_ENTRY + 1)? == "private";
        let preview: Option<bool> = r.get(AFTER_ENTRY + 2)?;
        Ok(map_entry(r)?.map(|entry| Listed {
            entry,
            space_name,
            private,
            preview,
        }))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.extend(row?);
    }
    Ok(out)
}

/// Verschiebt eine Datei in einen anderen Bereich (braucht „Schreiben“ in
/// beiden). Die Regeln des Zielbereichs laufen dabei nicht.
pub fn move_to(
    c: &mut Connection,
    user: i64,
    id: i64,
    target: i64,
) -> Result<Result<(), Denied>, DbError> {
    let tx = c.transaction()?;
    let e = match get_file(&tx, user, id)? {
        Ok(e) => e,
        Err(d) => return Ok(Err(d)),
    };
    if let Err(d) = spaces::require(&tx, user, target, Role::Write)? {
        return Ok(Err(d));
    }
    // Eingeordnete Einträge landen im passenden festen Ordner des Ziels;
    // freie Unterordner gibt es dort nicht unbedingt.
    let folder = if e.filed {
        folders::fixed_leaf(
            &tx,
            target,
            e.doc_type_id,
            folders::filing_year(&tx, e.doc_date.as_deref(), e.folder_id, e.created_at)?,
            user,
        )?
    } else {
        None
    };
    tx.execute(
        "UPDATE entries SET space_id = ?2, folder_id = ?4, updated_at = ?3 WHERE id = ?1",
        params![id, target, token::now(), folder],
    )?;
    tx.commit()?;
    Ok(Ok(()))
}

/// Ändert den Titel einer Datei (braucht „Schreiben“). Notizen ändert nur
/// [`crate::notes::update`]: Dort entsteht eine Version, die Platz braucht.
pub fn rename(
    c: &mut Connection,
    user: i64,
    id: i64,
    title: &str,
) -> Result<Result<(), Denied>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = get_file(&tx, user, id)? {
        return Ok(Err(d));
    }
    tx.execute(
        "UPDATE entries SET title = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, title, token::now()],
    )?;
    tx.commit()?;
    Ok(Ok(()))
}

/// Ordnet einen Eintrag ein (braucht „Schreiben“): Dokumentart, Datum und
/// manuelle Angaben setzen; der Eintrag kommt in den passenden festen Ordner.
/// Liegt er schon in einem Ordner, der noch passt, bleibt er dort; ändern sich
/// weder Dokumentart noch Datum, bleibt er immer, wo er ist. Wird „top secret“
/// entfernt, bleibt die Automatik aus, bis jemand die Regeln erneut anwendet.
pub fn classify(
    c: &mut Connection,
    user: i64,
    id: i64,
    d: &Details,
) -> Result<folders::Outcome<()>, DbError> {
    let tx = c.transaction()?;
    let e = match get_file(&tx, user, id)? {
        Ok(e) => e,
        Err(d) => return Ok(Err(d)),
    };
    let unchanged =
        e.filed && d.folder.is_none() && d.doc_type == e.doc_type_id && d.doc_date == e.doc_date;
    // Ohne gewählten Ordner: den bisherigen behalten, wenn er noch passt.
    let mut want = d.clone();
    if want.folder.is_none() && e.filed {
        want.folder = e.folder_id;
        // Ohne Datum gilt das Jahr des Ordners weiter. Wird ein Datum gerade
        // entfernt, zählt dagegen wieder die Ablage.
        if e.doc_date.is_none() {
            want.folder_year = Some(folders::filing_year(&tx, None, e.folder_id, e.created_at)?);
        }
    }
    let folder = if unchanged {
        e.folder_id
    } else {
        match resolve_folder(&tx, user, e.space_id, &want, e.created_at)? {
            Ok(f) => f,
            Err(_) if d.folder.is_none() => {
                match resolve_folder(
                    &tx,
                    user,
                    e.space_id,
                    &Details {
                        folder: None,
                        ..want
                    },
                    e.created_at,
                )? {
                    Ok(f) => f,
                    Err(r) => return Ok(Ok(Err(r))),
                }
            }
            Err(r) => return Ok(Ok(Err(r))),
        }
    };
    tx.execute(
        "UPDATE entries SET doc_type_id = ?2, doc_date = ?3, folder_id = ?4, \
         updated_at = ?5, filed_at = ?5, secret = ?6, sender = ?7, note = ?8, \
         content_search = CASE WHEN ?6 THEN 0 ELSE content_search END, \
         auto_paused = CASE WHEN secret = 1 AND NOT ?6 THEN 1 ELSE auto_paused END \
         WHERE id = ?1",
        params![
            id,
            d.doc_type,
            d.doc_date,
            folder,
            token::now(),
            d.secret,
            d.sender,
            d.note
        ],
    )?;
    // Bei „top secret“ löscht ein Trigger den gelesenen Text, wenn ihn sonst
    // niemand braucht (Migration 0013).
    tx.commit()?;
    Ok(Ok(Ok(())))
}

/// Inhaltssuche an- oder ausschalten (braucht „Schreiben“; nie bei „top
/// secret“). Aus löscht den gespeicherten Text (Trigger aus Migration 0013),
/// an liest ihn im Hintergrund neu.
pub fn set_content_search(
    c: &mut Connection,
    user: i64,
    id: i64,
    on: bool,
) -> Result<Result<bool, Denied>, DbError> {
    let tx = c.transaction()?;
    let e = match get(&tx, user, id, Role::Write)? {
        Ok(e) => e,
        Err(d) => return Ok(Err(d)),
    };
    if e.kind != Kind::File || (on && e.secret) {
        return Ok(Ok(false));
    }
    tx.execute(
        "UPDATE entries SET content_search = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, on, token::now()],
    )?;
    tx.commit()?;
    Ok(Ok(true))
}

/// Legt einen Eintrag in einen Ordner (braucht „Schreiben“). Erlaubt ist, was
/// zu Dokumentart und Jahr passt ([`folders::accepts`]).
pub fn move_to_folder(
    c: &mut Connection,
    user: i64,
    id: i64,
    folder: Option<i64>,
) -> Result<folders::Outcome<()>, DbError> {
    let tx = c.transaction()?;
    let e = match get_file(&tx, user, id)? {
        Ok(e) => e,
        Err(d) => return Ok(Err(d)),
    };
    let year = folders::filing_year(&tx, e.doc_date.as_deref(), e.folder_id, e.created_at)?;
    let stays = e.filed && folder == e.folder_id;
    if !stays && !folders::accepts(&tx, e.space_id, folder, e.doc_type_id, year)? {
        return Ok(Ok(Err(Refusal::BadTarget)));
    }
    tx.execute(
        "UPDATE entries SET folder_id = ?2, updated_at = ?3, \
         filed_at = coalesce(filed_at, ?3) WHERE id = ?1",
        params![id, folder, token::now()],
    )?;
    tx.commit()?;
    Ok(Ok(Ok(())))
}

/// Legt einen Eintrag in den festen Ordner nach der jetzigen Grundstruktur
/// (braucht „Schreiben“); fehlende Ebenen entstehen dabei.
pub fn move_to_fixed(
    c: &mut Connection,
    user: i64,
    id: i64,
) -> Result<folders::Outcome<()>, DbError> {
    let tx = c.transaction()?;
    let e = match get_file(&tx, user, id)? {
        Ok(e) => e,
        Err(d) => return Ok(Err(d)),
    };
    let year = folders::filing_year(&tx, e.doc_date.as_deref(), e.folder_id, e.created_at)?;
    let leaf = folders::fixed_leaf(&tx, e.space_id, e.doc_type_id, year, user)?;
    tx.execute(
        "UPDATE entries SET folder_id = ?2, updated_at = ?3, \
         filed_at = coalesce(filed_at, ?3) WHERE id = ?1",
        params![id, leaf, token::now()],
    )?;
    tx.commit()?;
    Ok(Ok(Ok(())))
}

/// Einträge direkt in einem Ordner (`None`: direkt im Bereich), eingeordnete
/// bzw. mit `filed = false` die noch nicht eingeordneten. Karten stehen auf
/// ihrem Board, nicht hier. Neueste zuerst; die Rechte prüft der Aufrufer am Bereich.
pub fn in_folder(
    c: &Connection,
    space_id: i64,
    folder: Option<i64>,
    filed: bool,
    limit: i64,
) -> Result<Vec<Entry>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT {ENTRY_COLS} FROM {ENTRY_FROM} WHERE e.space_id = ?1 AND e.folder_id IS ?2 \
         AND e.kind <> 'card' \
         AND (e.filed_at IS NOT NULL) = ?3 ORDER BY e.created_at DESC, e.id DESC LIMIT ?4"
    ))?;
    let rows = stmt.query_map(params![space_id, folder, filed, limit], map_entry)?;
    Ok(rows
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect())
}

/// Löscht den Eintrag einer Datei (braucht „Schreiben“). Die Datei selbst räumt
/// [`collect_garbage`] weg, sobald kein Eintrag sie mehr nutzt.
pub fn delete(c: &mut Connection, user: i64, id: i64) -> Result<Result<(), Denied>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = get_file(&tx, user, id)? {
        return Ok(Err(d));
    }
    // Den Text einer Datei löscht ein Trigger, wenn ihn kein Eintrag mehr
    // braucht (Migration 0013).
    tx.execute("DELETE FROM entries WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(Ok(()))
}

fn names(rows: Vec<Vec<u8>>) -> impl Iterator<Item = [u8; 32]> {
    rows.into_iter().filter_map(|n| n.try_into().ok())
}

/// Entfernt Blobs ohne Eintrag aus der DB und liefert ihre Namen. Bis die Dateien
/// weg sind, stehen sie in `blob_removals`.
fn take_orphans(c: &mut Connection) -> Result<Vec<[u8; 32]>, DbError> {
    let tx = c.transaction()?;
    let gone = {
        let mut stmt = tx.prepare(
            "DELETE FROM blobs WHERE NOT EXISTS \
             (SELECT 1 FROM entries e WHERE e.blob_id = blobs.id) RETURNING name",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        names(rows.collect::<Result<_, _>>()?).collect::<Vec<_>>()
    };
    for n in &gone {
        tx.execute(
            "INSERT INTO blob_removals (name, remove_after) VALUES (?1, ?2) \
             ON CONFLICT (name) DO UPDATE SET remove_after = excluded.remove_after",
            params![n.as_slice(), token::now()],
        )?;
    }
    tx.commit()?;
    Ok(gone)
}

/// Löscht Dateien aus der Ablage und streicht sie aus `blob_removals`.
async fn remove_files(db: &Db, guard: &Guard<'_>, gone: Vec<[u8; 32]>) -> Result<(), StoreError> {
    if gone.is_empty() {
        return Ok(());
    }
    for n in &gone {
        db.blobs().remove(guard, n).await?;
    }
    db.call(move |c| {
        let tx = c.transaction()?;
        for n in &gone {
            tx.execute("DELETE FROM blob_removals WHERE name = ?1", [n.as_slice()])?;
        }
        Ok(tx.commit()?)
    })
    .await?;
    Ok(())
}

/// Räumt im Hintergrund auf; Fehler landen im Log.
pub fn collect_garbage_later(db: Db) {
    tokio::spawn(async move {
        if let Err(e) = collect_garbage(&db).await {
            tracing::error!(error = %e, "Dateiablage: Aufräumen fehlgeschlagen");
        }
    });
}

/// Räumt Dateien ohne Eintrag weg (nach Löschen von Einträgen, Bereichen, Konten).
///
/// Läuft ein Backup, passiert nichts; danach wird das Aufräumen nachgeholt.
pub async fn collect_garbage(db: &Db) -> Result<usize, StoreError> {
    let blobs = db.blobs();
    let guard = blobs.lock().await;
    if blobs.held(&guard) {
        return Ok(0);
    }
    let gone = db.call(take_orphans).await?;
    let n = gone.len();
    remove_files(db, &guard, gone).await?;
    Ok(n)
}

/// So lange bleiben Dateien liegen, die die Datenbank nicht kennt. Fehlen sie nur,
/// weil jemand eine ältere Datenbank zurückgelegt hat, ist bis dahin Zeit, die
/// neuere wiederzuholen.
const KEEP_UNKNOWN: i64 = 30 * 24 * 60 * 60;

/// Ergebnis von [`sweep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    /// Gelöschte Dateien.
    pub removed: usize,
    /// Unbekannte Dateien, deren Frist noch läuft.
    pub waiting: usize,
}

/// Merkt unbekannte Dateien vor und liefert die fälligen sowie die Zahl der
/// übrigen.
fn plan_removals(
    c: &mut Connection,
    on_disk: &[[u8; 32]],
    now: i64,
) -> Result<(Vec<[u8; 32]>, usize), DbError> {
    let tx = c.transaction()?;
    let read = |sql: &str| -> Result<HashSet<[u8; 32]>, DbError> {
        let mut stmt = tx.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(names(rows.collect::<Result<_, _>>()?).collect())
    };
    let known = read("SELECT name FROM blobs")?;
    let unknown: HashSet<_> = on_disk.iter().filter(|n| !known.contains(*n)).collect();
    // Wieder bekannt oder schon weg: nichts mehr zu tun.
    for n in read("SELECT name FROM blob_removals")? {
        if !unknown.contains(&n) {
            tx.execute("DELETE FROM blob_removals WHERE name = ?1", [n.as_slice()])?;
        }
    }
    for n in &unknown {
        tx.execute(
            "INSERT INTO blob_removals (name, remove_after) VALUES (?1, ?2) \
             ON CONFLICT (name) DO NOTHING",
            params![n.as_slice(), now + KEEP_UNKNOWN],
        )?;
    }
    let due = {
        let mut stmt = tx.prepare("SELECT name FROM blob_removals WHERE remove_after <= ?1")?;
        let rows = stmt.query_map([now], |r| r.get(0))?;
        names(rows.collect::<Result<_, _>>()?).collect::<Vec<_>>()
    };
    tx.commit()?;
    let waiting = unknown.len() - due.len();
    Ok((due, waiting))
}

/// Beim Start: verwaiste Blobs entfernen und angefangenes Löschen zu Ende bringen
/// (z. B. nach einem Absturz zwischen DB und Dateisystem). Dateien ohne DB-Zeile
/// verschwinden erst nach [`KEEP_UNKNOWN`].
pub async fn sweep(db: &Db) -> Result<Swept, StoreError> {
    let orphans = collect_garbage(db).await?;
    let blobs = db.blobs();
    let guard = blobs.lock().await;
    let on_disk = blobs.names_on_disk().await.map_err(BlobError::from)?;
    let (due, waiting) = db
        .call(move |c| plan_removals(c, &on_disk, token::now()))
        .await?;
    let removed = orphans + due.len();
    remove_files(db, &guard, due).await?;
    Ok(Swept { removed, waiting })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        keys::MasterKey,
        spaces::{Change, create_shared},
        users,
    };

    fn setup() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[8; 32])).unwrap();
        (dir, db)
    }

    fn file(space_id: i64, title: &str) -> NewFile {
        NewFile {
            space_id,
            title: title.into(),
            file_name: Some(format!("{title}.txt")),
            media_type: Some("text/plain".into()),
            place: None,
            parent: None,
        }
    }

    fn det(doc_type: Option<i64>, doc_date: Option<&str>) -> Details {
        Details {
            doc_type,
            doc_date: doc_date.map(str::to_owned),
            ..Details::default()
        }
    }

    struct World {
        anna: i64,
        bob: i64,
        eve: i64,
        anna_private: i64,
        shared: i64,
    }

    async fn world(db: &Db) -> World {
        db.call(|c| {
            let mk = |n: &str| users::create(c, n, n, "$argon2id$dummy-hash-xx", false);
            let (anna, bob, eve) = (mk("anna")?, mk("bob")?, mk("eve")?);
            let anna_private = c.query_row(
                "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                [anna],
                |r| r.get(0),
            )?;
            let shared = create_shared(c, anna, "Team")?.unwrap_or_default();
            spaces::change_member(c, shared, Change::Add(bob, Role::Read))?
                .map_err(|_| DbError::WrongKey)?;
            Ok(World {
                anna,
                bob,
                eve,
                anna_private,
                shared,
            })
        })
        .await
        .unwrap()
    }

    fn labels(c: &Connection, f: i64) -> Vec<String> {
        folders::path(c, f)
            .unwrap()
            .into_iter()
            .map(|f| f.label)
            .collect()
    }

    #[tokio::test]
    async fn upload_with_place() {
        use crate::folders::{self, Refusal};
        let (_d, db) = setup();
        let w = world(&db).await;
        let (invoice, letter, leaf, free) = db
            .call(move |c| {
                let ty = |c: &Connection, n: &str| {
                    c.query_row("SELECT id FROM doc_types WHERE name = ?1", [n], |r| {
                        r.get::<_, i64>(0)
                    })
                };
                let (invoice, letter) = (ty(c, "Rechnung")?, ty(c, "Brief")?);
                let leaf = folders::fixed_leaf(c, w.shared, Some(invoice), 2025, w.anna)?.unwrap();
                let free = folders::create_free(c, w.anna, w.shared, Some(leaf), "Haus")?
                    .unwrap()
                    .unwrap();
                Ok((invoice, letter, leaf, free))
            })
            .await
            .unwrap();

        // Ordnerwahl füllt die Dokumentart; Jahr muss zum Ordner passen.
        db.call(move |c| {
            let now = 1_000;
            let mut d = Details {
                folder: Some(free),
                doc_date: Some("2025-05-01".into()),
                ..Details::default()
            };
            fill_from_folder(c, w.shared, &mut d, now)?.unwrap();
            assert_eq!(d.doc_type, Some(invoice));
            let mut d = Details {
                folder: Some(free),
                doc_type: Some(letter),
                doc_date: Some("2025-05-01".into()),
                ..Details::default()
            };
            assert_eq!(
                fill_from_folder(c, w.shared, &mut d, now)?,
                Err(Refusal::BadTarget)
            );
            // Ohne Datum gilt das Jahr des Ordners.
            let mut d = Details {
                folder: Some(free),
                ..Details::default()
            };
            fill_from_folder(c, w.shared, &mut d, now)?.unwrap();
            assert_eq!((d.doc_type, d.folder_year), (Some(invoice), Some(2025)));
            assert_eq!(
                resolve_folder(c, w.anna, w.shared, &d, now)?,
                Ok(Some(free))
            );
            let mut d = Details {
                folder: Some(free),
                doc_date: Some("2024-05-01".into()),
                ..Details::default()
            };
            assert_eq!(
                fill_from_folder(c, w.shared, &mut d, now)?,
                Err(Refusal::DateNotInFolder)
            );
            // Feste Ebene und fremder Bereich sind kein Ziel.
            let mut d = Details {
                folder: Some(leaf),
                ..Details::default()
            };
            assert_eq!(
                fill_from_folder(c, w.shared, &mut d, now)?,
                Err(Refusal::BadTarget)
            );
            let mut d = Details {
                folder: Some(free),
                ..Details::default()
            };
            assert_eq!(
                fill_from_folder(c, w.anna_private, &mut d, now)?,
                Err(Refusal::BadTarget)
            );
            Ok(())
        })
        .await
        .unwrap();

        let mut f = file(w.shared, "Strom");
        f.place = Some(Details {
            doc_type: Some(invoice),
            doc_date: Some("2025-05-01".into()),
            folder: Some(free),
            secret: true,
            folder_year: None,
            sender: Some("Stadtwerke".into()),
            note: Some("Abschlag".into()),
            ..Default::default()
        });
        let a = store_file(&db, w.anna, f, &b"x"[..], 1000)
            .await
            .unwrap()
            .unwrap();
        assert!(!a.unfiled);
        let e = db
            .call(move |c| Ok(get(c, w.anna, a.id, Role::Read)?.unwrap()))
            .await
            .unwrap();
        assert!(e.filed && e.secret);
        assert_eq!(e.folder_id, Some(free));
        assert_eq!(e.doc_type_id, Some(invoice));
        assert_eq!(
            (e.sender.as_deref(), e.note.as_deref()),
            (Some("Stadtwerke"), Some("Abschlag"))
        );

        // Ordner inzwischen weg: abgelegt, aber nicht eingeordnet.
        let mut f = file(w.shared, "Gas");
        f.place = Some(Details {
            folder: Some(9999),
            doc_date: Some("2024-05-01".into()),
            secret: true,
            ..Details::default()
        });
        let a = store_file(&db, w.anna, f, &b"y"[..], 1000)
            .await
            .unwrap()
            .unwrap();
        assert!(a.unfiled);
        let e = db
            .call(move |c| Ok(get(c, w.anna, a.id, Role::Read)?.unwrap()))
            .await
            .unwrap();
        assert!(!e.filed && e.secret && e.folder_id.is_none());
        assert_eq!(e.doc_date.as_deref(), Some("2024-05-01"), "Angaben bleiben");

        // Ohne Ordner: fester Ordner nach Art und Jahr.
        let mut f = file(w.shared, "Brief");
        f.place = Some(Details {
            doc_type: Some(letter),
            doc_date: Some("2023-01-02".into()),
            ..Details::default()
        });
        let a = store_file(&db, w.anna, f, &b"z"[..], 1000)
            .await
            .unwrap()
            .unwrap();
        db.call(move |c| {
            let e = get(c, w.anna, a.id, Role::Read)?.unwrap();
            assert_eq!(labels(c, e.folder_id.unwrap()), ["Brief", "2023"]);
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Legt eine Datei ohne Datum in einen freien Ordner von 2020.
    async fn undated_in(db: &Db, w: &World, folder: i64) -> i64 {
        let (anna, shared) = (w.anna, w.shared);
        let place = db
            .call(move |c| {
                let mut d = Details {
                    folder: Some(folder),
                    ..Details::default()
                };
                fill_from_folder(c, shared, &mut d, token::now())?.unwrap();
                Ok(d)
            })
            .await
            .unwrap();
        let mut f = file(shared, "Strom");
        f.place = Some(place);
        let a = store_file(db, anna, f, &b"x"[..], 1000)
            .await
            .unwrap()
            .unwrap();
        assert!(!a.unfiled);
        a.id
    }

    fn type_id(c: &Connection, name: &str) -> i64 {
        c.query_row("SELECT id FROM doc_types WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .unwrap()
    }

    #[tokio::test]
    async fn undated_entry_keeps_the_year_of_its_folder() {
        let (_d, db) = setup();
        let w = world(&db).await;
        let (invoice, letter, leaf, free) = db
            .call(move |c| {
                let (invoice, letter) = (type_id(c, "Rechnung"), type_id(c, "Brief"));
                let leaf = folders::fixed_leaf(c, w.shared, Some(invoice), 2020, w.anna)?.unwrap();
                let free = folders::create_free(c, w.anna, w.shared, Some(leaf), "Strom")?
                    .unwrap()
                    .unwrap();
                Ok((invoice, letter, leaf, free))
            })
            .await
            .unwrap();
        let id = undated_in(&db, &w, free).await;
        db.call(move |c| {
            let at = |c: &Connection| get(c, w.anna, id, Role::Read).unwrap().unwrap().folder_id;
            let same = det(Some(invoice), None);
            // Speichern ohne Änderung, dann nur den Absender ändern.
            classify(c, w.anna, id, &same)?.unwrap().unwrap();
            assert_eq!(at(c), Some(free));
            let sender = Details {
                sender: Some("Stadtwerke".into()),
                ..same.clone()
            };
            classify(c, w.anna, id, &sender)?.unwrap().unwrap();
            assert_eq!(at(c), Some(free));
            // In den festen Ordner und zurück.
            for f in [leaf, free] {
                move_to_folder(c, w.anna, id, Some(f))?.unwrap().unwrap();
                assert_eq!(at(c), Some(f));
            }
            // Passendes Datum: bleibt. Datum wieder weg: Jahr der Ablage.
            classify(c, w.anna, id, &det(Some(invoice), Some("2020-02-01")))?
                .unwrap()
                .unwrap();
            assert_eq!(at(c), Some(free));
            classify(c, w.anna, id, &same)?.unwrap().unwrap();
            let now = folders::year_of(None, token::now()).to_string();
            assert_eq!(labels(c, at(c).unwrap()), ["Rechnung", now.as_str()]);
            // Neue Dokumentart und neuer Bereich behalten das Jahr.
            c.execute(
                "UPDATE entries SET folder_id = ?2 WHERE id = ?1",
                params![id, free],
            )?;
            classify(c, w.anna, id, &det(Some(letter), None))?
                .unwrap()
                .unwrap();
            assert_eq!(labels(c, at(c).unwrap()), ["Brief", "2020"]);
            move_to(c, w.anna, id, w.anna_private)?.unwrap();
            assert_eq!(labels(c, at(c).unwrap()), ["Brief", "2020"]);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn folders_of_an_old_structure_stay_usable() {
        let (_d, db) = setup();
        let w = world(&db).await;
        let (invoice, letter, leaf, free) = db
            .call(move |c| {
                let (invoice, letter) = (type_id(c, "Rechnung"), type_id(c, "Brief"));
                let leaf = folders::fixed_leaf(c, w.shared, Some(invoice), 2020, w.anna)?.unwrap();
                let free = folders::create_free(c, w.anna, w.shared, Some(leaf), "Strom")?
                    .unwrap()
                    .unwrap();
                assert!(folders::set_structure(c, "year,type")?);
                Ok((invoice, letter, leaf, free))
            })
            .await
            .unwrap();
        let id = undated_in(&db, &w, free).await;
        db.call(move |c| {
            let e = get(c, w.anna, id, Role::Read)?.unwrap();
            assert_eq!((e.folder_id, e.doc_type_id), (Some(free), Some(invoice)));
            let accepts = |f, t, y| folders::accepts(c, w.shared, Some(f), t, y).unwrap();
            assert!(accepts(free, Some(invoice), 2020));
            assert!(!accepts(free, Some(letter), 2020), "falsche Dokumentart");
            assert!(!accepts(free, Some(invoice), 2021), "falsches Jahr");
            assert!(!accepts(leaf, Some(invoice), 2020), "alter fester Ordner");
            assert!(!folders::accepts(
                c,
                w.anna_private,
                Some(free),
                Some(invoice),
                2020
            )?);
            // Auf Wunsch in die neue Grundstruktur, auch wenn der Ordner noch fehlt.
            assert_eq!(move_to_fixed(c, w.bob, id)?.unwrap_err(), Denied::Forbidden);
            move_to_fixed(c, w.anna, id)?.unwrap().unwrap();
            let e = get(c, w.anna, id, Role::Read)?.unwrap();
            assert_eq!(labels(c, e.folder_id.unwrap()), ["2020", "Rechnung"]);
            move_to_folder(c, w.anna, id, Some(free))?.unwrap().unwrap();
            // Neue Dokumentart: ab jetzt nach der neuen Grundstruktur.
            classify(c, w.anna, id, &det(Some(letter), None))?
                .unwrap()
                .unwrap();
            let e = get(c, w.anna, id, Role::Read)?.unwrap();
            assert_eq!(labels(c, e.folder_id.unwrap()), ["2020", "Brief"]);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn classify_and_folders() {
        use crate::folders::{self, Refusal};
        let (_d, db) = setup();
        let w = world(&db).await;
        let id = store_file(&db, w.anna, file(w.shared, "Strom"), &b"x"[..], 1000)
            .await
            .unwrap()
            .unwrap()
            .id;
        db.call(move |c| {
            let invoice: i64 = c.query_row(
                "SELECT id FROM doc_types WHERE name = 'Rechnung'",
                [],
                |r| r.get(0),
            )?;
            // Nur mit „Schreiben“.
            assert_eq!(
                classify(c, w.bob, id, &det(Some(invoice), None))?.unwrap_err(),
                Denied::Forbidden
            );
            assert_eq!(
                classify(c, w.anna, id, &det(Some(9999), None))?.unwrap(),
                Err(Refusal::UnknownType)
            );
            classify(c, w.anna, id, &det(Some(invoice), Some("2025-03-01")))?
                .unwrap()
                .unwrap();
            let e = get(c, w.anna, id, Role::Read)?.unwrap();
            assert!(e.filed);
            let leaf = e.folder_id.unwrap();

            assert_eq!(labels(c, leaf), ["Rechnung", "2025"]);
            let type_folder = folders::path(c, leaf)?[0].id;

            // Freie Ordner nur unter der letzten festen Ebene.
            assert_eq!(
                folders::create_free(c, w.anna, w.shared, None, "X")?.unwrap(),
                Err(Refusal::FixedLevel)
            );
            assert_eq!(
                folders::create_free(c, w.anna, w.shared, Some(type_folder), "X")?.unwrap(),
                Err(Refusal::FixedLevel)
            );
            assert_eq!(
                folders::create_free(c, w.bob, w.shared, Some(leaf), "X")?.unwrap_err(),
                Denied::Forbidden
            );
            assert_eq!(
                folders::create_free(c, w.eve, w.shared, Some(leaf), "X")?.unwrap_err(),
                Denied::NotFound
            );
            // Elternordner aus einem anderen Bereich gilt als nicht vorhanden.
            assert_eq!(
                folders::create_free(c, w.anna, w.anna_private, Some(leaf), "X")?.unwrap_err(),
                Denied::NotFound
            );
            let free = folders::create_free(c, w.anna, w.shared, Some(leaf), "Haus")?
                .unwrap()
                .unwrap();
            assert_eq!(
                folders::create_free(c, w.anna, w.shared, Some(leaf), "haus")?.unwrap(),
                Err(Refusal::Taken)
            );
            assert_eq!(
                folders::create_free(c, w.anna, w.shared, Some(free), "a\u{202E}b")?.unwrap(),
                Err(Refusal::BadName)
            );

            // In den freien Ordner legen; feste Ebene darüber und fremde Ordner nicht.
            move_to_folder(c, w.anna, id, Some(free))?.unwrap().unwrap();
            assert_eq!(
                move_to_folder(c, w.anna, id, Some(type_folder))?.unwrap(),
                Err(Refusal::BadTarget)
            );
            let other = folders::fixed_leaf(c, w.anna_private, None, 2025, w.anna)?;
            assert_eq!(
                move_to_folder(c, w.anna, id, other)?.unwrap(),
                Err(Refusal::BadTarget)
            );
            assert_eq!(
                move_to_folder(c, w.anna, id, None)?.unwrap(),
                Err(Refusal::BadTarget)
            );
            // Gleiche Einordnung behält den freien Ordner, anderes Jahr nicht.
            classify(c, w.anna, id, &det(Some(invoice), Some("2025-12-31")))?
                .unwrap()
                .unwrap();
            assert_eq!(
                get(c, w.anna, id, Role::Read)?.unwrap().folder_id,
                Some(free)
            );
            classify(c, w.anna, id, &det(Some(invoice), Some("2024-01-01")))?
                .unwrap()
                .unwrap();
            let moved = get(c, w.anna, id, Role::Read)?.unwrap().folder_id.unwrap();
            assert_eq!(labels(c, moved), ["Rechnung", "2024"]);

            // Nicht leere Ordner bleiben; leere lassen sich löschen.
            assert_eq!(
                folders::delete(c, w.anna, moved)?.unwrap(),
                Err(Refusal::InUse)
            );
            assert_eq!(folders::delete(c, w.anna, free)?.unwrap(), Ok(Some(leaf)));
            assert_eq!(
                folders::get(c, w.eve, leaf, Role::Read)?.unwrap_err(),
                Denied::NotFound
            );

            // Dokumentart: Löschen nur ungenutzt, Umbenennen ändert den Ordnernamen.
            assert_eq!(folders::delete_doc_type(c, invoice)?, Err(Refusal::InUse));
            assert_eq!(
                folders::rename_doc_type(c, invoice, "Rechnungen")?,
                Ok(true)
            );
            assert_eq!(labels(c, moved), ["Rechnungen", "2024"]);
            assert_eq!(
                folders::rename_doc_type(c, invoice, "vertrag")?,
                Err(Refusal::Taken)
            );

            // In einen anderen Bereich: Einordnung bleibt, fester Ordner dort.
            move_to(c, w.anna, id, w.anna_private)?.unwrap();
            let e = get(c, w.anna, id, Role::Read)?.unwrap();
            let f = folders::get(c, w.anna, e.folder_id.unwrap(), Role::Read)?
                .unwrap()
                .0;
            assert_eq!(f.space_id, w.anna_private);
            assert_eq!(labels(c, f.id), ["Rechnungen", "2024"]);

            // Ohne Grundstruktur: freie Ordner direkt im Bereich.
            assert!(folders::set_structure(c, "")?);
            assert!(!folders::set_structure(c, "kaputt")?);
            let top = folders::create_free(c, w.anna, w.shared, None, "Oben")?
                .unwrap()
                .unwrap();
            let id2 = c.query_row(
                "INSERT INTO entries (space_id, kind, title, blob_id, created_at, updated_at) \
                 SELECT ?1, 'file', 'Zwei', blob_id, 0, 0 FROM entries WHERE id = ?2 RETURNING id",
                params![w.shared, id],
                |r| r.get::<_, i64>(0),
            )?;
            classify(c, w.anna, id2, &Details::default())?
                .unwrap()
                .unwrap();
            let e2 = get(c, w.anna, id2, Role::Read)?.unwrap();
            assert!(e2.filed);
            assert_eq!(e2.folder_id, None);
            move_to_folder(c, w.anna, id2, Some(top))?.unwrap().unwrap();
            // Ordner aus einem anderen Bereich oder unbekannt: abgelehnt, kein 500.
            let foreign = folders::create_free(c, w.anna, w.anna_private, None, "Fremd")?
                .unwrap()
                .unwrap();
            assert_eq!(
                move_to_folder(c, w.anna, id2, Some(foreign))?.unwrap(),
                Err(Refusal::BadTarget)
            );
            assert_eq!(
                move_to_folder(c, w.anna, id2, Some(424_242))?.unwrap(),
                Err(Refusal::BadTarget)
            );
            let root = crate::ordner::root_listing(c, w.anna, w.shared)?.unwrap();
            assert!(root.unsorted.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn store_read_and_rights() {
        let (_d, db) = setup();
        let w = world(&db).await;
        let added = store_file(&db, w.anna, file(w.shared, "Plan"), &b"Inhalt"[..], 1000)
            .await
            .unwrap()
            .unwrap();
        assert!(added.duplicates.is_empty());
        let id = added.id;
        // Lesen: Anna und Bob ja, Eve nicht (wie nicht vorhanden).
        let e = db
            .call(move |c| get(c, w.bob, id, Role::Read))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(e.title, "Plan");
        assert_eq!(
            db.blobs().read_all(&e.blob.unwrap()).await.unwrap(),
            b"Inhalt"
        );
        let eve = db
            .call(move |c| get(c, w.eve, id, Role::Read))
            .await
            .unwrap();
        assert_eq!(eve.unwrap_err(), Denied::NotFound);
        // Bob (Lesen) darf nicht schreiben: weder anlegen noch umbenennen noch löschen.
        let r = store_file(&db, w.bob, file(w.shared, "x"), &b"y"[..], 1000)
            .await
            .unwrap();
        assert_eq!(r.unwrap_err(), Denied::Forbidden);
        let r = db.call(move |c| rename(c, w.bob, id, "neu")).await.unwrap();
        assert_eq!(r.unwrap_err(), Denied::Forbidden);
        let r = db.call(move |c| delete(c, w.bob, id)).await.unwrap();
        assert_eq!(r.unwrap_err(), Denied::Forbidden);
        // In Annas privaten Bereich kann niemand sonst etwas legen.
        let r = store_file(&db, w.bob, file(w.anna_private, "x"), &b"y"[..], 1000)
            .await
            .unwrap();
        assert_eq!(r.unwrap_err(), Denied::NotFound);
        // Liste nur mit Leserecht.
        let l = db
            .call(move |c| crate::ordner::root_listing(c, w.bob, w.shared))
            .await
            .unwrap();
        assert_eq!(l.unwrap().unsorted.len(), 1);
        let l = db
            .call(move |c| crate::ordner::root_listing(c, w.eve, w.shared))
            .await
            .unwrap();
        assert_eq!(l.unwrap_err(), Denied::NotFound);
        // Unbekannter Eintrag.
        let r = db
            .call(move |c| get(c, w.anna, 9999, Role::Read))
            .await
            .unwrap();
        assert_eq!(r.unwrap_err(), Denied::NotFound);
    }

    #[tokio::test]
    async fn unfiled_lists_only_readable() {
        let (_d, db) = setup();
        let w = world(&db).await;
        let mut ids = Vec::new();
        for (space, title) in [(w.shared, "Geteilt"), (w.anna_private, "Privat")] {
            let a = store_file(&db, w.anna, file(space, title), title.as_bytes(), 1000)
                .await
                .unwrap()
                .unwrap();
            ids.push(a.id);
        }
        let unfiled = |user| {
            let db = db.clone();
            async move {
                db.call(move |c| query(c, user, Filter::Unfiled, None, 10))
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|l| (l.entry.title, l.private))
                    .collect::<Vec<_>>()
            }
        };
        let anna = unfiled(w.anna).await;
        assert_eq!(anna, [("Privat".into(), true), ("Geteilt".into(), false)]);
        assert_eq!(unfiled(w.bob).await.len(), 1);
        assert!(unfiled(w.eve).await.is_empty());
        let (shared_id, private_id) = (ids[0], ids[1]);
        // Weiterblättern.
        let older = db
            .call(move |c| query(c, w.anna, Filter::Unfiled, Some(private_id), 10))
            .await
            .unwrap();
        assert_eq!(older.len(), 1);
        // Bob (Lesen) darf nicht verschieben.
        let r = db
            .call(move |c| move_to(c, w.bob, shared_id, w.anna_private))
            .await
            .unwrap();
        assert_eq!(r.unwrap_err(), Denied::Forbidden);
        // Anna darf nicht in einen Bereich verschieben, den sie nicht sieht.
        let bob_private: i64 = db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [w.bob],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        let r = db
            .call(move |c| move_to(c, w.anna, private_id, bob_private))
            .await
            .unwrap();
        assert_eq!(r.unwrap_err(), Denied::NotFound);
        // Verschieben ordnet nicht ein; Einordnen nimmt aus der Liste.
        db.call(move |c| move_to(c, w.anna, private_id, w.shared))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unfiled(w.anna).await.len(), 2);
        db.call(move |c| classify(c, w.anna, shared_id, &Details::default()))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(unfiled(w.anna).await.len(), 1);
        let e = db
            .call(move |c| get(c, w.bob, private_id, Role::Read))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(e.space_id, w.shared);
        assert!(!e.filed);
    }

    #[test]
    fn sniff_by_content_only() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(sniff(b"%PDF-1.7"), Some("application/pdf"));
        assert_eq!(sniff(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\0"), Some(CFB));
        assert_eq!(sniff(b"<svg xmlns="), None);
        assert_eq!(sniff(b""), None);
    }

    #[tokio::test]
    async fn duplicates_only_where_readable() {
        let (_d, db) = setup();
        let w = world(&db).await;
        // Anna legt eine Datei privat ab.
        let first = store_file(
            &db,
            w.anna,
            file(w.anna_private, "Rechnung"),
            &b"PDF"[..],
            100,
        )
        .await
        .unwrap()
        .unwrap();
        // Eve lädt dieselbe Datei hoch: sie erfährt nichts von Annas Datei.
        let eve_private = db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [w.eve],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap();
        let eve = store_file(&db, w.eve, file(eve_private, "Rechnung"), &b"PDF"[..], 100)
            .await
            .unwrap()
            .unwrap();
        assert!(eve.duplicates.is_empty());
        // Anna lädt sie erneut hoch (geteilt): sie sieht ihre eigene.
        let again = store_file(&db, w.anna, file(w.shared, "Kopie"), &b"PDF"[..], 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.duplicates.len(), 1);
        assert_eq!(again.duplicates[0].entry_id, first.id);
        // Gespeichert ist die Datei nur einmal.
        let blobs: i64 = db
            .call(|c| Ok(c.query_row("SELECT count(*) FROM blobs", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(blobs, 1);
        assert_eq!(db.blobs().names_on_disk().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn garbage_collection() {
        let (_d, db) = setup();
        let w = world(&db).await;
        let a = store_file(&db, w.anna, file(w.shared, "a"), &b"eins"[..], 100)
            .await
            .unwrap()
            .unwrap();
        let b = store_file(&db, w.anna, file(w.anna_private, "b"), &b"eins"[..], 100)
            .await
            .unwrap()
            .unwrap();
        // Ein Eintrag weg: Datei bleibt, der andere nutzt sie noch.
        db.call(move |c| delete(c, w.anna, a.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(collect_garbage(&db).await.unwrap(), 0);
        assert_eq!(db.blobs().names_on_disk().await.unwrap().len(), 1);
        // Bereich-Löschung über das Konto (privater Bereich): Datei verschwindet.
        let _ = b;
        db.call(move |c| users::delete(c, w.anna)).await.unwrap();
        assert_eq!(collect_garbage(&db).await.unwrap(), 1);
        assert!(db.blobs().names_on_disk().await.unwrap().is_empty());
        // Nichts mehr zu löschen vorgemerkt.
        assert_eq!(removals(&db).await, 0);
    }

    /// Eine Datei ohne DB-Zeile, wie nach einem Absturz oder wenn die Datenbank
    /// älter ist als die Datei.
    async fn stray(db: &Db, data: &'static [u8]) -> Stored {
        let p = db.blobs().write(data, 100).await.unwrap();
        let g = db.blobs().lock().await;
        db.blobs().finish(&g, p).await.unwrap().0
    }

    async fn removals(db: &Db) -> i64 {
        db.call(|c| Ok(c.query_row("SELECT count(*) FROM blob_removals", [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn unknown_files_stay_for_a_while() {
        let (_d, db) = setup();
        let s = stray(&db, b"lose").await;
        let waiting = Swept {
            removed: 0,
            waiting: 1,
        };
        assert_eq!(sweep(&db).await.unwrap(), waiting);
        // Die Frist läuft ab dem ersten Fund, nicht ab jedem Start neu.
        db.call(|c| {
            Ok(c.execute(
                "UPDATE blob_removals SET remove_after = remove_after - 60",
                [],
            )?)
        })
        .await
        .unwrap();
        assert_eq!(sweep(&db).await.unwrap(), waiting);
        let left = db
            .call(|c| {
                let after: i64 =
                    c.query_row("SELECT remove_after FROM blob_removals", [], |r| r.get(0))?;
                Ok(after - token::now())
            })
            .await
            .unwrap();
        assert!(left <= KEEP_UNKNOWN - 60, "{left}");
        db.call(|c| Ok(c.execute("UPDATE blob_removals SET remove_after = 0", [])?))
            .await
            .unwrap();
        let done = Swept {
            removed: 1,
            waiting: 0,
        };
        assert_eq!(sweep(&db).await.unwrap(), done);
        assert!(!db.blobs().names_on_disk().await.unwrap().contains(&s.name));
        assert_eq!(removals(&db).await, 0);
    }

    #[tokio::test]
    async fn interrupted_deletion_is_finished_at_the_next_start() {
        let (_d, db) = setup();
        let w = world(&db).await;
        let a = store_file(&db, w.anna, file(w.shared, "a"), &b"eins"[..], 100)
            .await
            .unwrap()
            .unwrap();
        db.call(move |c| delete(c, w.anna, a.id))
            .await
            .unwrap()
            .unwrap();
        // Absturz, nachdem die DB-Zeile weg ist, aber bevor die Datei es ist.
        assert_eq!(db.call(take_orphans).await.unwrap().len(), 1);
        assert_eq!(db.blobs().names_on_disk().await.unwrap().len(), 1);
        assert_eq!(sweep(&db).await.unwrap().removed, 1);
        assert!(db.blobs().names_on_disk().await.unwrap().is_empty());
        assert_eq!(removals(&db).await, 0);
    }

    /// Ältere Datenbank zurückgelegt, gestartet, neuere wieder zurück: Keine Datei
    /// darf dabei verloren gehen.
    #[tokio::test]
    async fn an_older_database_does_not_cost_newer_files() {
        let (dir, db) = setup();
        let w = world(&db).await;
        let put = async |db: &Db, title: &str, data: &'static [u8]| {
            store_file(db, w.anna, file(w.shared, title), data, 100)
                .await
                .unwrap()
                .unwrap()
                .id
        };
        let path = crate::db::db_path(dir.path());
        let reopen = || Db::open(dir.path(), &MasterKey::from_derived(&[8; 32])).unwrap();
        let flush = |c: &mut Connection| {
            crate::db::flush_deleted(c);
            Ok(())
        };
        put(&db, "alt", b"alt").await;
        db.call(flush).await.unwrap();
        let old = std::fs::read(&path).unwrap();
        let id = put(&db, "neu", b"neu").await;
        db.call(flush).await.unwrap();
        let new = std::fs::read(&path).unwrap();
        drop(db);

        std::fs::write(&path, old).unwrap();
        let db = reopen();
        let swept = sweep(&db).await.unwrap();
        assert_eq!((swept.removed, swept.waiting), (0, 1));
        db.call(flush).await.unwrap();
        drop(db);

        std::fs::write(&path, new).unwrap();
        let db = reopen();
        let swept = sweep(&db).await.unwrap();
        assert_eq!((swept.removed, swept.waiting), (0, 0));
        let e = db
            .call(move |c| get(c, w.anna, id, Role::Read))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db.blobs().read_all(&e.blob.unwrap()).await.unwrap(), b"neu");
    }

    /// Alte Formulare kennen nur die Nummer. Sie darf nie etwas Neues treffen.
    #[tokio::test]
    async fn numbers_are_never_reused() {
        use crate::{boards, cards, comments, folders, notes, rules, views};
        let (_d, db) = setup();
        let w = world(&db).await;
        let first = store_file(&db, w.anna, file(w.shared, "a"), &b"eins"[..], 100)
            .await
            .unwrap()
            .unwrap()
            .id;
        db.call(move |c| {
            delete(c, w.anna, first)?.unwrap();
            let note = notes::create(c, w.anna, w.shared, "Steuer", "wichtig")?.unwrap();
            assert!(note > first);
            assert_eq!(delete(c, w.anna, first)?, Err(Denied::NotFound));
            Ok(())
        })
        .await
        .unwrap();
        // Jede Tabelle mit solchen Nummern: anlegen, löschen, wieder anlegen.
        db.call(move |c| {
            let (anna, space) = (w.anna, w.shared);
            let board = boards::create(c, anna, space, "Board", &["Liste"])?.unwrap();
            let list = boards::lists(c, board)?[0].id;
            let card = cards::create(c, anna, list, "Karte")?.unwrap().1;
            let leaf = folders::fixed_leaf(c, space, None, 2025, anna)?;
            let rule = rules::Draft {
                name: "Regel".into(),
                enabled: true,
                match_kind: rules::MatchKind::None,
                pattern: String::new(),
                file_type: None,
                name_has: Some("strom".into()),
                sender_has: None,
                add_tags: vec!["t".into()],
                doc_type: None,
            };
            let stored = Stored {
                name: [1; 32],
                sha256: [1; 32],
                size: 1,
            };
            let quota = Quota::default();
            type Make<'a> = &'a dyn Fn(&mut Connection);
            let tables: [(&str, Make<'_>); 12] = [
                ("users", &|c| {
                    users::create(c, "zoe", "Zoe", "$argon2id$dummy-hash-xx", false).unwrap();
                }),
                ("spaces", &|c| {
                    create_shared(c, anna, "Neu").unwrap().unwrap();
                }),
                ("entries", &|c| {
                    insert_file(c, anna, &file(space, "x"), &stored, quota)
                        .unwrap()
                        .unwrap();
                }),
                ("blobs", &|c| {
                    c.execute("DELETE FROM entries WHERE kind = 'file'", [])
                        .unwrap();
                    c.execute("DELETE FROM blobs", []).unwrap();
                    insert_file(c, anna, &file(space, "x"), &stored, quota)
                        .unwrap()
                        .unwrap();
                }),
                ("doc_types", &|c| {
                    folders::add_doc_type(c, "Quittung").unwrap().unwrap();
                }),
                ("folders", &|c| {
                    folders::create_free(c, anna, space, leaf, "Haus")
                        .unwrap()
                        .unwrap()
                        .unwrap();
                }),
                ("rules", &|c| {
                    assert!(matches!(
                        rules::create(c, anna, space, &rule).unwrap(),
                        Ok(Ok(_))
                    ));
                }),
                ("search_views", &|c| {
                    assert!(views::save(c, anna, "Ansicht", "q=x").unwrap());
                }),
                ("boards", &|c| {
                    boards::create(c, anna, space, "Zwei", &["x"])
                        .unwrap()
                        .unwrap();
                }),
                ("board_lists", &|c| {
                    boards::add_list(c, anna, board, "Neu").unwrap().unwrap();
                }),
                ("card_checks", &|c| {
                    cards::add_check(c, anna, card, "Punkt").unwrap().unwrap();
                }),
                ("card_comments", &|c| {
                    comments::add(c, anna, card, "Hallo").unwrap().unwrap();
                }),
            ];
            let covered: i64 = c.query_row("SELECT count(*) FROM last_ids", [], |r| r.get(0))?;
            assert_eq!(usize::try_from(covered).unwrap(), tables.len());
            for (table, make) in tables {
                let top = |c: &Connection| -> i64 {
                    c.query_row(&format!("SELECT max(id) FROM {table}"), [], |r| r.get(0))
                        .unwrap()
                };
                make(c);
                let before = top(c);
                if table != "blobs" {
                    c.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [before])?;
                }
                make(c);
                assert!(top(c) > before, "{table}");
            }
            // Vergisst jemand die Nummer, lehnt die Datenbank eine benutzte ab.
            c.execute("DELETE FROM search_views", [])?;
            let forgotten = c.execute(
                "INSERT INTO search_views (user_id, name, query, created_at) \
                 VALUES (?1, 'a', 'q=x', 0)",
                [anna],
            );
            assert!(forgotten.is_err());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn denied_after_upload_leaves_no_file() {
        let (_d, db) = setup();
        let w = world(&db).await;
        // Rechte fehlen erst beim Eintragen (wie nach Entzug während des Uploads).
        let p = db.blobs().write(&b"neu"[..], 100).await.unwrap();
        let g = db.blobs().lock().await;
        let (stored, created) = db.blobs().finish(&g, p).await.unwrap();
        assert!(created);
        drop(g);
        let f = file(w.shared, "x");
        let r = db
            .call(move |c| insert_file(c, w.bob, &f, &stored, Quota::default()))
            .await
            .unwrap();
        assert_eq!(r.unwrap_err(), Refused::Denied(Denied::Forbidden));
        // Über store_file: Bob wird vorab abgewiesen, es entsteht nichts.
        let r = store_file(&db, w.bob, file(w.shared, "y"), &b"anders"[..], 100)
            .await
            .unwrap();
        assert_eq!(r.unwrap_err(), Denied::Forbidden);
        // Übrig ist nur die oben direkt abgelegte Datei.
        assert_eq!(db.blobs().names_on_disk().await.unwrap(), [stored.name]);
    }

    #[tokio::test]
    async fn quota_stops_files() {
        let (_d, db) = setup();
        let w = world(&db).await;
        let db = db.with_quota(Quota {
            bytes: 10,
            entries: 2,
        });
        let put = |user, space, data: &'static [u8]| {
            let db = db.clone();
            async move { store_file(&db, user, file(space, "x"), data, 100).await }
        };
        put(w.anna, w.shared, b"123456").await.unwrap().unwrap();
        // Zu groß für den Rest: nichts bleibt liegen.
        let r = put(w.anna, w.shared, b"abcdef").await;
        assert!(matches!(r, Err(StoreError::Full(Full::Bytes))));
        assert_eq!(db.blobs().names_on_disk().await.unwrap().len(), 1);
        put(w.anna, w.anna_private, b"1234").await.unwrap().unwrap();
        // Höchstzahl erreicht, auch für leere Dateien.
        let r = put(w.anna, w.shared, b"").await;
        assert!(matches!(r, Err(StoreError::Full(Full::Entries))));
        // Andere Konten merken davon nichts; gleiche Dateien zählen voll.
        let own = db
            .call(move |c| Ok(create_shared(c, w.eve, "Eves")?.unwrap()))
            .await
            .unwrap();
        put(w.eve, own, b"123456").await.unwrap().unwrap();
        let r = put(w.eve, own, b"123456").await;
        assert!(matches!(r, Err(StoreError::Full(Full::Bytes))));
        // Löschen macht wieder Platz.
        let id = db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT id FROM entries WHERE created_by = ?1 AND space_id = ?2",
                    [w.anna, w.shared],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap();
        db.call(move |c| delete(c, w.anna, id))
            .await
            .unwrap()
            .unwrap();
        put(w.anna, w.shared, b"654321").await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn lowered_quota_stops_a_running_upload() {
        use tokio::io::AsyncWriteExt;

        let (_d, db) = setup();
        let w = world(&db).await;
        // Puffer von einem Byte: Sind zwei geschrieben, liest der Upload schon.
        let (mut tx, rx) = tokio::io::duplex(1);
        let upload = {
            let db = db.clone();
            tokio::spawn(
                async move { store_file(&db, w.anna, file(w.shared, "neu"), rx, 100).await },
            )
        };
        tx.write_all(b"ab").await.unwrap();
        db.call(move |c| Ok(crate::notes::create(c, w.anna, w.shared, "Plan", "x")?.unwrap()))
            .await
            .unwrap();
        db.set_custom_quota(quota::Custom {
            gb: None,
            entries: Some(1),
        })
        .await
        .unwrap();
        drop(tx);
        let r = upload.await.unwrap();
        assert!(matches!(r, Err(StoreError::Full(Full::Entries))));
        assert!(db.blobs().names_on_disk().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn readable_ids_match_require() {
        let (_d, db) = setup();
        let w = world(&db).await;
        db.call(move |c| {
            let all: Vec<i64> = c
                .prepare("SELECT id FROM spaces")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for u in [w.anna, w.bob, w.eve] {
                let readable: Vec<i64> = c
                    .prepare(spaces::READABLE_IDS_SQL)?
                    .query_map([u], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                for s in &all {
                    let ok = spaces::require(c, u, *s, Role::Read)?.is_ok();
                    assert_eq!(ok, readable.contains(s), "user {u} space {s}");
                }
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn names_and_types() {
        assert_eq!(
            normalize_file_name("C:\\Users\\x\\Bericht.pdf"),
            Some("Bericht.pdf".into())
        );
        assert_eq!(
            normalize_file_name("../../etc/passwd"),
            Some("passwd".into())
        );
        assert_eq!(
            normalize_file_name("a\u{0}b\nc.txt"),
            Some("abc.txt".into())
        );
        assert_eq!(
            normalize_file_name("rechnung\u{202E}fdp.exe"),
            Some("rechnungfdp.exe".into())
        );
        assert!(normalize_file_name("..").is_none());
        assert!(normalize_file_name("dir/").is_none());
        assert_eq!(normalize_file_name(&"x".repeat(300)).unwrap().len(), 255);
        assert!(valid_media_type("application/vnd.ms-outlook"));
        assert!(valid_media_type("image/svg+xml"));
        assert!(!valid_media_type("text/html; charset=utf-8"));
        assert!(!valid_media_type("Text/Plain"));
        assert!(!valid_media_type("text"));
        assert!(normalize_title("  ").is_none());
        assert!(normalize_title(&"ä".repeat(200)).is_some());
        assert!(normalize_title(&"ä".repeat(201)).is_none());
    }
}
