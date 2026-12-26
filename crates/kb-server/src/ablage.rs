//! Ablage: Seite mit Ablagefeld und Upload beliebiger Dateien als Einträge.
//!
//! Ablauf je Datei: Formular-Teil als Datenstrom lesen, die ersten Bytes zur
//! Typ-Erkennung ansehen, dann über `entries::store_file` verschlüsselt ablegen.
//! Die Datei liegt nie unverschlüsselt auf der Platte und nie ganz im Speicher.
//!
//! Reihenfolge im Formular: zuerst `csrf`, dann die Angaben zum Einordnen
//! (`target` als Pflicht, dazu `doc_type`, `doc_date`, `secret`, `sender`,
//! `note`, jede höchstens einmal), dann eine oder mehrere `file`. Vor der ersten
//! Datei werden Token, Ziel (Schreibrecht) und Angaben geprüft; sonst wird
//! nichts gelesen oder gespeichert („Speichern unter“ ist Pflicht).
//!
//! Zwei Antwortarten: Das Ablagefeld (JavaScript) schickt jede Datei einzeln mit
//! der Kopfzeile `X-KB-Upload: 1` und bekommt eine kurze Textmeldung. Ohne
//! JavaScript schickt das normale Formular alle Dateien auf einmal und bekommt
//! die Seite mit einer Meldung je Datei.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use askama::Template;
use axum::{
    Extension,
    body::Bytes,
    extract::{Multipart, Query, State, multipart::Field},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::mpsc,
};

use crate::{
    app::AppState,
    blobs::{BlobError, NO_SPACE},
    conflicts::{self, Questions},
    db::Db,
    eintrag::{human_size, space_label},
    entries::{self, Added, Details, Filter, Listed, NewFile, PREVIEW_TYPES, StoreError},
    folders::{self, Refusal},
    pages::{self, Layout, Section},
    previews, regel_konflikte,
    session::Current,
    spaces::{self, Denied, Role},
    texts, token,
};

/// Höchstgröße einer Datei.
pub const MAX_FILE: u64 = 100 * 1024 * 1024;
/// Höchstzahl Dateien je Anfrage (Formular ohne JavaScript).
const MAX_FILES: usize = 20;
/// Höchstgröße einer Upload-Anfrage samt Formular-Rahmen.
pub const BODY_LIMIT: usize = 512 * 1024 * 1024;
/// So viele Einträge zeigt eine Seite von „noch nicht eingeordnet“ oder Galerie.
const PAGE: i64 = 48;
/// Bytes für die Typ-Erkennung.
const SNIFF_LEN: usize = 16;

/// Kachel in einer Liste oder der Galerie.
#[derive(Debug)]
pub struct Tile {
    id: i64,
    title: String,
    space: String,
    size: String,
    when: String,
    /// Vorschaubild vorhanden.
    thumb: bool,
    /// Vorschau wird noch erstellt.
    pending: bool,
    /// Kurzer Typ für Kacheln ohne Bild, z. B. „PDF“.
    label: String,
}

/// Kurzer Typ für eine Kachel: aus dem erkannten Typ, sonst aus der Endung.
fn type_label(media_type: Option<&str>, file_name: Option<&str>) -> String {
    let known = match media_type {
        Some("image/png") => Some("PNG"),
        Some("image/jpeg") => Some("JPG"),
        Some("image/gif") => Some("GIF"),
        Some("image/webp") => Some("WEBP"),
        Some("application/pdf") => Some("PDF"),
        Some("application/zip") => Some("ZIP"),
        Some(entries::OUTLOOK_MSG) => Some("MSG"),
        _ => None,
    };
    if let Some(k) = known {
        return k.into();
    }
    file_name
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, ext)| ext)
        .filter(|e| (1..=5).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map_or_else(|| "DATEI".into(), str::to_ascii_uppercase)
}

/// Ergebnis für eine Datei.
#[derive(Debug)]
pub struct Outcome {
    name: String,
    ok: bool,
    message: String,
    /// Neuer Eintrag (zum Verlinken).
    entry: Option<i64>,
}

/// Ziele „Speichern unter“ in einem Bereich, in dem man schreiben darf.
#[derive(Debug)]
pub struct SaveGroup {
    /// Anzeigename des Bereichs.
    name: String,
    /// Wert für „automatisch einsortieren“ in diesem Bereich.
    value: String,
    /// Freie Ordner: Wert und Pfad.
    folders: Vec<(String, String)>,
}

/// So viele freie Ordner bietet die Auswahl je Bereich an.
const MAX_TARGET_FOLDERS: usize = 300;

/// Welche Liste die Seite zeigt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Hochladen und noch nicht Eingeordnetes.
    Upload,
    /// Alle Bilder.
    Gallery,
}

#[derive(Template)]
#[template(path = "ablage.html")]
struct AblagePage {
    layout: Layout,
    csrf: String,
    view: View,
    targets: Vec<SaveGroup>,
    /// Vorbelegung des Formulars (nach einem abgewiesenen Upload ohne JavaScript).
    prefill: Prefill,
    /// Dokumentarten zur Auswahl.
    types: Vec<folders::DocType>,
    /// Vorhandene Tags als Vorschläge.
    suggestions: Vec<String>,
    tiles: Vec<Tile>,
    /// Offene Fragen zu Regeln (nur beim Hochladen).
    questions: Questions,
    /// Wohin die Antwort zurückführt.
    back: &'static str,
    /// Link „Ältere anzeigen“.
    more: Option<String>,
    outcomes: Vec<Outcome>,
    notice: Option<&'static str>,
    error: Option<String>,
    max_mb: u64,
}

/// Abfrage-Parameter der Listen.
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// Nur Einträge mit kleinerer ID (Weiterblättern).
    vor: Option<i64>,
    /// Meldung nach einer Aktion.
    ok: Option<String>,
}

/// Hochladen und noch nicht Eingeordnetes.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<ListQuery>,
) -> Response {
    let notice = match q.ok.as_deref() {
        Some("geloescht") => Some("Eintrag gelöscht."),
        Some(k) => regel_konflikte::notice_text(k),
        None => None,
    };
    let list = Listing {
        view: View::Upload,
        before: q.vor,
        notice,
    };
    show(
        &state,
        &current,
        list,
        Prefill::default(),
        Vec::new(),
        None,
        StatusCode::OK,
    )
    .await
}

/// Galerie: alle Bilder aus lesbaren Bereichen.
pub async fn gallery(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<ListQuery>,
) -> Response {
    let list = Listing {
        view: View::Gallery,
        before: q.vor,
        notice: None,
    };
    show(
        &state,
        &current,
        list,
        Prefill::default(),
        Vec::new(),
        None,
        StatusCode::OK,
    )
    .await
}

/// Was die Seite auflistet.
#[derive(Debug, Clone, Copy)]
struct Listing {
    view: View,
    before: Option<i64>,
    notice: Option<&'static str>,
}

async fn show(
    state: &AppState,
    current: &Current,
    list: Listing,
    prefill: Prefill,
    outcomes: Vec<Outcome>,
    error: Option<String>,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let filter = match list.view {
        View::Upload => Filter::Unfiled,
        View::Gallery => Filter::Images,
    };
    let before = list.before;
    let with_questions = list.view == View::Upload;
    let data = db
        .call(move |c| {
            Ok((
                save_groups(c, uid)?,
                entries::query(c, uid, filter, before, PAGE + 1)?,
                folders::doc_types(c)?,
                crate::tags::suggestions(c, uid)?,
                if with_questions {
                    conflicts::mine(c, uid)?
                } else {
                    Questions::default()
                },
            ))
        })
        .await;
    let (targets, mut rows, types, suggestions, questions) = match data {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(error = %e, "Ablage: DB-Fehler");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    // Eine Zeile mehr geladen: gibt es sie, gibt es ältere Einträge.
    let more = (rows.len() > usize::try_from(PAGE).unwrap_or(usize::MAX))
        .then(|| {
            rows.truncate(usize::try_from(PAGE).unwrap_or(usize::MAX));
            rows.last().map(|l| {
                let base = match list.view {
                    View::Upload => "/ablage",
                    View::Gallery => "/ablage/galerie",
                };
                format!("{base}?vor={}", l.entry.id)
            })
        })
        .flatten();
    // Vorauswahl: das zuletzt gewählte Ziel, sonst der private Bereich (steht vorn).
    let mut prefill = prefill;
    if prefill.target.is_empty() {
        prefill.target = targets.first().map(|g| g.value.clone()).unwrap_or_default();
    }
    let mut missing = false;
    let tiles = rows
        .into_iter()
        .map(|l: Listed| {
            let e = l.entry;
            let previewable = e
                .media_type
                .as_deref()
                .is_some_and(|t| PREVIEW_TYPES.contains(&t));
            let pending = previewable && l.preview.is_none();
            missing |= pending;
            Tile {
                id: e.id,
                label: type_label(e.media_type.as_deref(), e.file_name.as_deref()),
                title: e.title,
                space: space_label(l.private, &l.space_name),
                size: e.blob.map(|b| human_size(b.size)).unwrap_or_default(),
                when: token::format_utc(e.created_at),
                thumb: l.preview == Some(true),
                pending,
            }
        })
        .collect();
    // Fehlende Vorschauen (z. B. nach einem Neustart) im Hintergrund nachholen.
    if missing {
        previews::fill_later(db.clone(), state.extractor.clone());
    }
    // Fehlende Texte ebenso; ob welche fehlen, prüft der Durchgang selbst.
    texts::fill_later(db, state.extractor.clone());
    pages::render_status(
        &AblagePage {
            layout: Layout::new(state, Some(Section::Ablage), current),
            csrf: current.csrf.clone(),
            view: list.view,
            targets,
            prefill,
            types,
            suggestions,
            tiles,
            questions,
            back: "ablage",
            more,
            outcomes,
            notice: list.notice,
            error,
            max_mb: MAX_FILE / (1024 * 1024),
        },
        status,
    )
}

/// Ziele „Speichern unter“ aller Bereiche mit Schreibrecht (privater zuerst).
fn save_groups(c: &rusqlite::Connection, user: i64) -> Result<Vec<SaveGroup>, crate::db::DbError> {
    let mut out = Vec::new();
    for s in spaces::list_for(c, user)? {
        if s.space.role < Role::Write {
            continue;
        }
        out.push(SaveGroup {
            name: space_label(s.space.is_private(), &s.space.name),
            value: format!("s:{}", s.space.id),
            folders: folders::free_targets(c, s.space.id, MAX_TARGET_FOLDERS)?
                .into_iter()
                .map(|(id, label)| (format!("f:{id}"), label))
                .collect(),
        });
    }
    Ok(out)
}

/// Fehler, die den ganzen Upload abbrechen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Abort {
    /// Formular kaputt, falsche Reihenfolge oder zu viele Dateien.
    BadForm,
    /// CSRF-Token falsch.
    Csrf,
    /// Kein Schreibrecht im Zielbereich (oder Bereich unbekannt).
    Denied,
    /// Keine Datei gewählt.
    Empty,
    /// Anfrage insgesamt zu groß.
    TooLarge,
    /// Dienst nicht bereit.
    Unavailable,
    /// Einordnung passt nicht (Dokumentart, Datum, Ordner, Angaben).
    Place(Refusal),
    /// Tags ungültig oder zu viele.
    BadTags,
}

impl Abort {
    fn message(self) -> &'static str {
        match self {
            Self::BadForm => "Das Formular war unvollständig. Bitte erneut versuchen.",
            Self::Csrf => "Formular abgelaufen. Bitte die Seite neu laden.",
            Self::Denied => "In diesem Bereich darfst du nichts ablegen.",
            Self::Empty => "Bitte mindestens eine Datei auswählen.",
            Self::TooLarge => "Zu viel auf einmal. Bitte weniger Dateien gleichzeitig hochladen.",
            Self::Unavailable => "Der Dienst ist gerade nicht bereit.",
            Self::Place(r) => r.message(),
            Self::BadTags => {
                "Tags: höchstens 30, je bis 50 Zeichen, durch Kommas getrennt, ohne Steuerzeichen."
            }
        }
    }

    fn status(self) -> StatusCode {
        match self {
            Self::Csrf | Self::Denied => StatusCode::FORBIDDEN,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::BadForm | Self::Empty | Self::Place(_) | Self::BadTags => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
        }
    }
}

/// Liest ein Textfeld (höchstens `max` Byte, UTF-8). Längere Felder werden
/// nicht weiter gelesen, damit ein Textfeld nie viel Speicher belegt.
async fn text_field(field: &mut Field<'_>, max: usize) -> Option<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = field.chunk().await.ok()? {
        if buf.len() + chunk.len() > max {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).ok()
}

/// Kurzes Textfeld (IDs, Datum, Token).
async fn short_text(field: &mut Field<'_>) -> Option<String> {
    text_field(field, 128).await
}

/// Ziel „Speichern unter“: `s:<Bereich>` (fester Ordner nach Dokumentart und
/// Jahr) oder `f:<Ordner>` (freier Ordner).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaveAs {
    Space(i64),
    Folder(i64),
}

pub(crate) fn parse_target(v: &str) -> Option<SaveAs> {
    let (kind, id) = v.trim().split_once(':')?;
    let id = parse_id(id)?;
    match kind {
        "s" => Some(SaveAs::Space(id)),
        "f" => Some(SaveAs::Folder(id)),
        _ => None,
    }
}

/// Formularwerte zum erneuten Anzeigen; nur zur Vorbelegung, nie geprüft.
#[derive(Debug, Default)]
struct Prefill {
    target: String,
    doc_type: Option<i64>,
    doc_date: String,
    secret: bool,
    content_search: bool,
    tags: String,
    sender: String,
    note: String,
}

impl Prefill {
    fn from_raw(r: &RawMeta) -> Self {
        Self {
            target: match r.target {
                Some(SaveAs::Space(id)) => format!("s:{id}"),
                Some(SaveAs::Folder(id)) => format!("f:{id}"),
                None => String::new(),
            },
            doc_type: r.doc_type.as_deref().and_then(|v| parse_id(v.trim())),
            doc_date: r.doc_date.clone().unwrap_or_default(),
            secret: r.secret.is_some(),
            content_search: r.content_search.is_some(),
            tags: r.tags.clone().unwrap_or_default(),
            sender: r.sender.clone().unwrap_or_default(),
            note: r.note.clone().unwrap_or_default(),
        }
    }

    fn is_type(&self, id: &i64) -> bool {
        self.doc_type == Some(*id)
    }
}

/// Angaben vor den Dateien, noch ungeprüft.
#[derive(Debug, Default)]
struct RawMeta {
    target: Option<SaveAs>,
    doc_type: Option<String>,
    doc_date: Option<String>,
    secret: Option<String>,
    content_search: Option<String>,
    tags: Option<String>,
    sender: Option<String>,
    note: Option<String>,
}

impl RawMeta {
    /// Setzt ein Feld; `false` bei unbekanntem oder doppeltem Feld.
    fn set(&mut self, name: &str, value: String) -> bool {
        let slot = match name {
            "target" => {
                if self.target.is_some() {
                    return false;
                }
                self.target = parse_target(&value);
                return self.target.is_some();
            }
            "doc_type" => &mut self.doc_type,
            "doc_date" => &mut self.doc_date,
            "secret" => &mut self.secret,
            "content_search" => &mut self.content_search,
            "tags" => &mut self.tags,
            "sender" => &mut self.sender,
            "note" => &mut self.note,
            _ => return false,
        };
        if slot.is_some() {
            return false;
        }
        *slot = Some(value);
        true
    }
}

/// Prüft die Angaben (Format, dann Rechte und Ordner in der DB) und liefert
/// Zielbereich und Einordnung.
async fn check_meta(db: &Db, user: i64, raw: RawMeta) -> Result<(i64, Details), Abort> {
    let target = raw.target.ok_or(Abort::BadForm)?;
    let doc_type = match raw.doc_type.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(v) => Some(parse_id(v).ok_or(Abort::Place(Refusal::UnknownType))?),
    };
    let doc_date =
        folders::parse_date(raw.doc_date.as_deref().unwrap_or_default()).map_err(Abort::Place)?;
    let secret = match raw.secret.as_deref() {
        None => false,
        Some("ja") => true,
        Some(_) => return Err(Abort::BadForm),
    };
    let content_search = match raw.content_search.as_deref() {
        None => false,
        Some("ja") => true,
        Some(_) => return Err(Abort::BadForm),
    };
    let tags =
        crate::tags::parse_list(raw.tags.as_deref().unwrap_or_default()).ok_or(Abort::BadTags)?;
    let sender = entries::normalize_sender(raw.sender.as_deref().unwrap_or_default())
        .map_err(Abort::Place)?;
    let note =
        entries::normalize_note(raw.note.as_deref().unwrap_or_default()).map_err(Abort::Place)?;
    let mut d = Details {
        doc_type,
        doc_date,
        folder: None,
        folder_year: None,
        secret,
        sender,
        note,
        // „Ohne Auslesen“ geht vor: dann wird nichts gelesen.
        content_search: content_search && !secret,
        tags,
    };
    let checked = db
        .call(move |c| {
            let space = match target {
                SaveAs::Space(s) => s,
                SaveAs::Folder(f) => match folders::get(c, user, f, Role::Write)? {
                    Ok((folder, _)) => {
                        d.folder = Some(folder.id);
                        folder.space_id
                    }
                    Err(_) => return Ok(Err(Abort::Denied)),
                },
            };
            if spaces::require(c, user, space, Role::Write)?.is_err() {
                return Ok(Err(Abort::Denied));
            }
            if let Err(r) = folders::check_doc_type(c, d.doc_type)? {
                return Ok(Err(Abort::Place(r)));
            }
            if let Err(r) = entries::fill_from_folder(c, space, &mut d, token::now())? {
                return Ok(Err(Abort::Place(r)));
            }
            Ok(Ok((space, d)))
        })
        .await;
    match checked {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "Ablage: DB-Fehler");
            Err(Abort::Unavailable)
        }
    }
}

/// Liest eine Bereichs-ID: nur Dezimalziffern.
fn parse_id(v: &str) -> Option<i64> {
    let v = v.trim();
    (!v.is_empty() && v.len() <= 18 && v.bytes().all(|b| b.is_ascii_digit()))
        .then(|| v.parse().ok())
        .flatten()
}

/// Nimmt Dateien entgegen und legt sie als Einträge ab.
pub async fn upload(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    headers: HeaderMap,
    mp: Multipart,
) -> Response {
    let single = headers
        .get("x-kb-upload")
        .is_some_and(|v| v.as_bytes() == b"1");
    let mut prefill = Prefill::default();
    let (outcomes, abort) = receive(&state, &current, mp, &mut prefill).await;
    // Neue Bilder bekommen im Hintergrund ihre Vorschau.
    if outcomes.iter().any(|o| o.ok)
        && let Some(db) = state.store.db()
    {
        previews::fill_later(db.clone(), state.extractor.clone());
        texts::fill_later(db, state.extractor.clone());
    }
    if single {
        return reply_text(&outcomes, abort);
    }
    match abort {
        Some(Abort::Csrf) => pages::csrf_failed(&state),
        Some(a) => {
            show(
                &state,
                &current,
                INBOX,
                prefill,
                outcomes,
                Some(a.message().into()),
                a.status(),
            )
            .await
        }
        None => {
            let status = if outcomes.iter().any(|o| o.ok) {
                StatusCode::OK
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            show(&state, &current, INBOX, prefill, outcomes, None, status).await
        }
    }
}

/// Hochladen-Seite ohne Weiterblättern, nach einem Upload ohne JavaScript.
const INBOX: Listing = Listing {
    view: View::Upload,
    before: None,
    notice: None,
};

/// Antwort für das Ablagefeld: eine Zeile Text, dazu die ID des neuen Eintrags
/// in `X-KB-Entry` (zum Verlinken).
fn reply_text(outcomes: &[Outcome], abort: Option<Abort>) -> Response {
    let (status, msg) = match (abort, outcomes.first()) {
        (Some(a), _) => (a.status(), a.message().to_owned()),
        (None, Some(o)) if o.ok => (StatusCode::OK, o.message.clone()),
        (None, Some(o)) => (StatusCode::UNPROCESSABLE_ENTITY, o.message.clone()),
        (None, None) => (Abort::Empty.status(), Abort::Empty.message().to_owned()),
    };
    let mut res = (status, msg).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Some(id) = outcomes.first().and_then(|o| o.entry) {
        res.headers_mut().insert("x-kb-entry", id.into());
    }
    res
}

/// Liest das Formular und speichert jede Datei. Liefert die Ergebnisse je
/// Datei und, falls abgebrochen wurde, den Grund.
async fn receive(
    state: &AppState,
    current: &Current,
    mut mp: Multipart,
    prefill: &mut Prefill,
) -> (Vec<Outcome>, Option<Abort>) {
    let mut outcomes = Vec::new();
    let mut csrf_ok = false;
    let mut raw = Some(RawMeta::default());
    let mut place: Option<(i64, Details)> = None;
    loop {
        let mut field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                let a = if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    Abort::TooLarge
                } else {
                    Abort::BadForm
                };
                return (outcomes, Some(a));
            }
        };
        let name = field.name().unwrap_or_default().to_owned();
        match (csrf_ok, place.is_some(), name.as_str()) {
            (false, _, "csrf") => {
                let Some(v) = short_text(&mut field).await else {
                    return (outcomes, Some(Abort::BadForm));
                };
                if !current.csrf_ok(&v) {
                    return (outcomes, Some(Abort::Csrf));
                }
                csrf_ok = true;
            }
            (true, false, "file") => {
                // Erste Datei: vorher alle Angaben prüfen.
                let Some(db) = state.store.db() else {
                    return (outcomes, Some(Abort::Unavailable));
                };
                let meta = raw.take().unwrap_or_default();
                *prefill = Prefill::from_raw(&meta);
                match check_meta(&db, current.user.id, meta).await {
                    Ok(p) => place = Some(p),
                    Err(a) => return (outcomes, Some(a)),
                }
                if let Err(a) =
                    take_file(state, current, &mut field, place.as_ref(), &mut outcomes).await
                {
                    return (outcomes, Some(a));
                }
            }
            (true, true, "file") => {
                if let Err(a) =
                    take_file(state, current, &mut field, place.as_ref(), &mut outcomes).await
                {
                    return (outcomes, Some(a));
                }
            }
            (true, false, other) => {
                let max = if other == "note" {
                    4 * entries::MAX_NOTE
                } else {
                    4 * entries::MAX_SENDER
                };
                let Some(v) = text_field(&mut field, max).await else {
                    return (outcomes, Some(Abort::BadForm));
                };
                if !raw.as_mut().is_some_and(|r| r.set(other, v)) {
                    return (outcomes, Some(Abort::BadForm));
                }
            }
            _ => return (outcomes, Some(Abort::BadForm)),
        }
    }
    if place.is_none() {
        // Formular ohne Datei (oder ohne gültige Angaben).
        if let Some(r) = &raw {
            *prefill = Prefill::from_raw(r);
        }
        return (
            outcomes,
            Some(if csrf_ok {
                Abort::Empty
            } else {
                Abort::BadForm
            }),
        );
    }
    if outcomes.is_empty() {
        return (outcomes, Some(Abort::Empty));
    }
    (outcomes, None)
}

/// Nimmt ein Dateifeld entgegen (höchstens [`MAX_FILES`] je Anfrage).
async fn take_file(
    state: &AppState,
    current: &Current,
    field: &mut Field<'_>,
    place: Option<&(i64, Details)>,
    outcomes: &mut Vec<Outcome>,
) -> Result<(), Abort> {
    if outcomes.len() >= MAX_FILES {
        return Err(Abort::TooLarge);
    }
    let Some(db) = state.store.db() else {
        return Err(Abort::Unavailable);
    };
    let Some((space, details)) = place else {
        return Err(Abort::BadForm);
    };
    if let Some(o) = store_one(&db, current.user.id, *space, details.clone(), field).await? {
        outcomes.push(o);
    }
    Ok(())
}

/// Speichert ein Dateifeld. `Ok(None)`: leeres Feld ohne Datei.
async fn store_one(
    db: &Db,
    user: i64,
    space: i64,
    details: Details,
    field: &mut Field<'_>,
) -> Result<Option<Outcome>, Abort> {
    let raw_name = field.file_name().unwrap_or_default().to_owned();
    let file_name = entries::normalize_file_name(&raw_name);
    let shown = file_name.clone().unwrap_or_else(|| "Datei".into());

    // Erste Bytes für die Typ-Erkennung sammeln.
    let mut head = Vec::new();
    while head.len() < SNIFF_LEN {
        match field.chunk().await {
            Ok(Some(c)) => head.extend_from_slice(&c),
            Ok(None) => break,
            Err(e) => return Err(stream_abort(&e)),
        }
    }
    if head.is_empty() {
        if raw_name.is_empty() {
            return Ok(None);
        }
        return Ok(Some(Outcome {
            name: shown,
            ok: false,
            entry: None,
            message: "Die Datei ist leer.".into(),
        }));
    }

    // Titel aus dem Dateinamen; Namen dürfen länger sein als Titel.
    let title = file_name
        .as_deref()
        .map(|n| n.chars().take(entries::MAX_TITLE).collect::<String>())
        .as_deref()
        .and_then(entries::normalize_title)
        .unwrap_or_else(|| "Datei".into());
    let new = NewFile {
        space_id: space,
        title,
        file_name,
        media_type: entries::sniff(&head).map(str::to_owned),
        place: Some(details),
        parent: None,
    };

    let (tx, rx) = mpsc::channel(4);
    let reader = ChannelReader {
        rx,
        buf: Bytes::from(head),
    };
    // Der Sender gehört der Pumpe: endet sie, sieht die Ablage das Dateiende.
    let pump = async move {
        loop {
            let item = match field.chunk().await {
                Ok(Some(c)) => Ok(c),
                Ok(None) => return Ok(()),
                Err(e) => Err(e),
            };
            match item {
                Ok(c) => {
                    if tx.send(Ok(c)).await.is_err() {
                        // Ablage hat aufgehört zu lesen (zu groß, keine Rechte, Fehler).
                        return Ok(());
                    }
                }
                Err(e) => {
                    let abort = stream_abort(&e);
                    let _ = tx
                        .send(Err(std::io::Error::other("Upload abgebrochen")))
                        .await;
                    return Err(abort);
                }
            }
        }
    };
    let store = entries::store_file(db, user, new, reader, MAX_FILE);
    let (pumped, stored) = tokio::join!(pump, store);
    pumped?;
    Ok(Some(match stored {
        Ok(Ok(Added {
            id,
            duplicates,
            unfiled,
        })) => Outcome {
            name: shown,
            ok: true,
            entry: Some(id),
            message: if unfiled {
                "Abgelegt, aber nicht eingeordnet: der Ordner passt nicht mehr. Bitte auf der Eintragsseite einordnen.".into()
            } else if duplicates.is_empty() {
                "Abgelegt.".into()
            } else {
                let titles: Vec<String> = duplicates
                    .iter()
                    .take(3)
                    .map(|d| format!("„{}“", d.title))
                    .collect();
                format!(
                    "Abgelegt. Dieselbe Datei gibt es schon: {}.",
                    titles.join(", ")
                )
            },
        },
        Ok(Err(Denied::NotFound | Denied::Forbidden)) => return Err(Abort::Denied),
        Err(StoreError::Blob(BlobError::TooLarge)) => Outcome {
            name: shown,
            ok: false,
            entry: None,
            message: format!(
                "Die Datei ist zu groß (höchstens {} MB).",
                MAX_FILE / (1024 * 1024)
            ),
        },
        Err(StoreError::Full(full)) => Outcome {
            name: shown,
            ok: false,
            entry: None,
            message: full.message().into(),
        },
        Err(e) => {
            tracing::error!(error = %e, "Ablage: Speichern fehlgeschlagen");
            Outcome {
                name: shown,
                ok: false,
                entry: None,
                message: match e {
                    StoreError::Blob(BlobError::NoSpace) => NO_SPACE.into(),
                    _ => "Die Datei konnte nicht gespeichert werden.".into(),
                },
            }
        }
    }))
}

fn stream_abort(e: &axum::extract::multipart::MultipartError) -> Abort {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        Abort::TooLarge
    } else {
        Abort::BadForm
    }
}

/// Liest Datenblöcke aus einem Kanal als `AsyncRead`. Ein Fehler im Kanal wird
/// zum Lesefehler, damit eine abgebrochene Übertragung nie als vollständige
/// (abgeschnittene) Datei gespeichert wird.
struct ChannelReader {
    rx: mpsc::Receiver<std::io::Result<Bytes>>,
    buf: Bytes,
}

impl AsyncRead for ChannelReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        while self.buf.is_empty() {
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(Ok(b))) => self.buf = b,
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = self.buf.len().min(out.remaining());
        out.put_slice(&self.buf.split_to(n));
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;

    use super::*;

    #[test]
    fn type_labels() {
        assert_eq!(type_label(Some("application/pdf"), Some("x.txt")), "PDF");
        assert_eq!(type_label(None, Some("bericht.docx")), "DOCX");
        assert_eq!(type_label(None, Some("a.<b>")), "DATEI");
        assert_eq!(type_label(None, Some("ohne")), "DATEI");
        assert_eq!(type_label(None, Some("x.toolong")), "DATEI");
    }

    #[test]
    fn save_targets_and_fields() {
        assert_eq!(parse_target("s:4"), Some(SaveAs::Space(4)));
        assert_eq!(parse_target("f:12"), Some(SaveAs::Folder(12)));
        for bad in ["", "s:", "x:1", "f:-1", "f:1:2", "s:+1", "4"] {
            assert_eq!(parse_target(bad), None, "{bad}");
        }
        let mut m = RawMeta::default();
        assert!(m.set("target", "s:1".into()));
        assert!(!m.set("target", "f:2".into()), "Ziel doppelt");
        assert!(m.set("sender", "A".into()));
        assert!(!m.set("sender", "B".into()), "Feld doppelt");
        assert!(!m.set("space", "1".into()), "unbekanntes Feld");
        assert!(!RawMeta::default().set("target", "f:x".into()));
    }

    #[test]
    fn ids_are_strict() {
        assert_eq!(parse_id("12"), Some(12));
        for bad in ["", "-1", "+1", "1e3", "0x1", "9999999999999999999"] {
            assert_eq!(parse_id(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn channel_reader_passes_data_and_errors() {
        let (tx, rx) = mpsc::channel(4);
        let mut r = ChannelReader {
            rx,
            buf: Bytes::from_static(b"ab"),
        };
        tx.send(Ok(Bytes::from_static(b"cd"))).await.unwrap();
        drop(tx);
        let mut s = Vec::new();
        r.read_to_end(&mut s).await.unwrap();
        assert_eq!(s, b"abcd");

        let (tx, rx) = mpsc::channel(4);
        let mut r = ChannelReader {
            rx,
            buf: Bytes::new(),
        };
        tx.send(Ok(Bytes::from_static(b"x"))).await.unwrap();
        tx.send(Err(std::io::Error::other("weg"))).await.unwrap();
        let mut s = Vec::new();
        assert!(r.read_to_end(&mut s).await.is_err());
    }
}
