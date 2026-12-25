//! Seiten für Notizen: Arbeitsbereich mit Boards und Notizen, neu, ansehen, bearbeiten,
//! löschen. Die Vorschau rendert der Server ([`crate::markdown`]), ohne
//! JavaScript: der Knopf „Vorschau“ schickt das Formular ab, ohne zu speichern.

use std::sync::Arc;

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::Connection;
use serde::Deserialize;

use crate::{
    app::AppState,
    blobs::{BlobError, NO_SPACE},
    boards,
    db::{Db, DbError},
    eintrag::space_label,
    entries,
    links::{self, CardRef},
    live::LiveView,
    markdown,
    notes::{self, Content, Note, Saved},
    notiz_verlauf::{Compared, author_label, compare},
    pages::{self, Layout, Section},
    quota::{self, Usage},
    session::Current,
    spaces::{self, Denied, Role},
    token,
};

/// Notiz in der Liste.
#[derive(Debug)]
pub struct Row {
    id: i64,
    title: String,
    space: String,
    when: String,
}

/// Board in der Liste.
#[derive(Debug)]
struct BoardRow {
    id: i64,
    title: String,
    space: String,
    open: i64,
    when: String,
}

#[derive(Template)]
#[template(path = "arbeitsbereich.html")]
struct ListPage {
    layout: Layout,
    boards: Vec<BoardRow>,
    /// Es gibt vielleicht mehr Boards, als hier stehen.
    boards_cut: bool,
    notes: Vec<Row>,
    can_create: bool,
    notice: Option<&'static str>,
}

#[derive(Template)]
#[template(path = "notiz.html")]
struct NotePage {
    layout: Layout,
    csrf: String,
    id: i64,
    title: String,
    space_id: i64,
    space_name: String,
    created: String,
    updated: Option<String>,
    /// Nummer der aktuellen Version.
    version: i64,
    html: String,
    can_write: bool,
    live: LiveView,
    /// Tags mit kodierter Adresse.
    tags: Vec<(String, String)>,
    tags_action: String,
    /// Karten, die diese Notiz verwenden.
    used_by: Vec<CardRef>,
    suggestions: Vec<String>,
    notice: Option<&'static str>,
    error: Option<&'static str>,
}

/// Bereich zur Auswahl beim Anlegen.
#[derive(Debug)]
pub struct Target {
    pub id: i64,
    pub name: String,
}

#[derive(Template)]
#[template(path = "notiz_form.html")]
struct FormPage {
    layout: Layout,
    csrf: String,
    /// `None`: neue Notiz.
    id: Option<i64>,
    title: String,
    body: String,
    targets: Vec<Target>,
    space: i64,
    preview: Option<String>,
    error: Option<&'static str>,
    max: usize,
    /// Version, auf der die Änderung beruht (nur beim Bearbeiten).
    stand: i64,
    conflict: Option<Conflict>,
}

impl FormPage {
    /// Beim Bearbeiten: Hinweis, wer die Notiz noch offen hat.
    fn live(&self) -> Option<LiveView> {
        self.id
            .map(|id| LiveView::editing(format!("/notiz/{id}/live"), self.stand))
    }
}

/// Jemand hat gespeichert, während das Formular offen war.
#[derive(Debug)]
struct Conflict {
    author: String,
    when: String,
    /// Vom neuen Stand zur eigenen Fassung; `None`, wenn der Vergleich gerade
    /// nicht ging. Der eigene Text steht trotzdem im Formular.
    cmp: Option<Compared>,
}

pub fn db_error(e: &DbError) -> Response {
    tracing::error!(error = %e, "Notiz: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

pub fn denied(state: &AppState, current: &Current, d: Denied) -> Response {
    match d {
        Denied::NotFound => pages::error_page(
            state,
            current,
            StatusCode::NOT_FOUND,
            "Nicht gefunden",
            "Diese Notiz gibt es nicht, oder du hast keinen Zugriff.",
        ),
        Denied::Forbidden => pages::error_page(
            state,
            current,
            StatusCode::FORBIDDEN,
            "Kein Zugriff",
            "Dafür brauchst du in diesem Bereich die Rolle „Schreiben“.",
        ),
    }
}

pub fn layout(state: &AppState, current: &Current) -> Layout {
    Layout::new(state, Some(Section::Arbeitsbereich), current)
}

/// Bereiche, in denen `user` schreiben darf.
pub fn writable(c: &Connection, user: i64) -> Result<Vec<Target>, DbError> {
    Ok(spaces::list_for(c, user)?
        .into_iter()
        .filter(|s| s.space.role >= Role::Write)
        .map(|s| Target {
            name: space_label(s.space.is_private(), &s.space.name),
            id: s.space.id,
        })
        .collect())
}

/// Meldung nach einer Aktion (`?ok=`).
#[derive(Debug, Deserialize)]
pub struct Notice {
    pub ok: Option<String>,
}

/// So viele Boards und Notizen zeigt der Arbeitsbereich höchstens.
const MAX_ROWS: usize = 200;

/// Arbeitsbereich: zuletzt geänderte Boards und Notizen.
pub async fn list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let res = db
        .call(move |c| {
            Ok((
                boards::recent(c, uid, None, MAX_ROWS as i64)?,
                notes::recent(c, uid, MAX_ROWS as i64)?,
                !writable(c, uid)?.is_empty(),
            ))
        })
        .await;
    let (boards, rows, can_create) = match res {
        Ok(r) => r,
        Err(e) => return db_error(&e),
    };
    let boards_cut = boards.len() >= MAX_ROWS;
    let notes = rows
        .into_iter()
        .map(|n| Row {
            id: n.id,
            title: n.title,
            space: space_label(n.private, &n.space_name),
            when: token::format_utc(n.updated_at),
        })
        .collect();
    let boards = boards
        .into_iter()
        .map(|b| BoardRow {
            id: b.id,
            title: b.title,
            space: space_label(b.private, &b.space_name),
            open: b.open,
            when: token::format_utc(b.updated_at),
        })
        .collect();
    let notice = match q.ok.as_deref() {
        Some("geloescht") => Some("Notiz gelöscht."),
        Some("board-weg") => Some("Board gelöscht."),
        _ => None,
    };
    pages::render_status(
        &ListPage {
            layout: layout(&state, &current),
            boards,
            boards_cut,
            notes,
            can_create,
            notice,
        },
        StatusCode::OK,
    )
}

/// Vorbelegung für „neue Notiz“ und „neues Board“ (`?bereich=`).
#[derive(Debug, Deserialize)]
pub struct NewQuery {
    bereich: Option<i64>,
}

impl NewQuery {
    /// Der gewünschte Bereich, wenn er zur Auswahl steht, sonst der erste.
    pub fn space(&self, targets: &[Target]) -> i64 {
        self.bereich
            .filter(|b| targets.iter().any(|t| t.id == *b))
            .or_else(|| targets.first().map(|t| t.id))
            .unwrap_or_default()
    }
}

/// Formular: neue Notiz.
pub async fn new_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<NewQuery>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let targets = match db.call(move |c| writable(c, uid)).await {
        Ok(t) => t,
        Err(e) => return db_error(&e),
    };
    if targets.is_empty() {
        return denied(&state, &current, Denied::Forbidden);
    }
    let space = q.space(&targets);
    pages::render_status(
        &FormPage {
            layout: layout(&state, &current),
            csrf: current.csrf.clone(),
            id: None,
            title: String::new(),
            body: String::new(),
            targets,
            space,
            preview: None,
            error: None,
            max: notes::MAX_NOTE,
            stand: 0,
            conflict: None,
        },
        StatusCode::OK,
    )
}

/// Formular einer Notiz (neu oder bearbeiten).
#[derive(Debug, Deserialize)]
pub struct NoteForm {
    csrf: String,
    title: String,
    body: String,
    /// Nur beim Anlegen.
    space: Option<i64>,
    /// Nur beim Bearbeiten: Version, die das Formular gezeigt hat.
    stand: Option<i64>,
    /// `vorschau` oder `speichern`.
    action: Option<String>,
}

/// Prüft das Formular; `Err` mit Meldung bei ungültigen Werten.
fn check(form: &NoteForm) -> Result<(String, String), &'static str> {
    let title = entries::normalize_title(&form.title)
        .ok_or("Der Titel braucht 1 bis 200 Zeichen ohne Steuerzeichen.")?;
    let body = notes::normalize_body(&form.body)
        .ok_or("Die Notiz ist zu lang (höchstens 200 000 Zeichen).")?;
    Ok((title, body))
}

/// Zeigt das Formular erneut, mit Vorschau oder Fehler.
async fn again(
    state: &AppState,
    current: &Current,
    id: Option<i64>,
    form: NoteForm,
    error: Option<&'static str>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let targets = match id {
        Some(_) => Vec::new(),
        None => match db.call(move |c| writable(c, uid)).await {
            Ok(t) => t,
            Err(e) => return db_error(&e),
        },
    };
    // Vorschau nur für gültigen Text; zu lange Texte werden nicht gerendert.
    let preview = notes::normalize_body(&form.body).map(|b| markdown::render(&b));
    // Eingaben wieder anzeigen, aber höchstens so viel, wie erlaubt ist.
    let body: String = form.body.chars().take(notes::MAX_NOTE).collect();
    let title: String = form.title.chars().take(entries::MAX_TITLE).collect();
    pages::render_status(
        &FormPage {
            layout: layout(state, current),
            csrf: current.csrf.clone(),
            id,
            title,
            body,
            targets,
            space: form.space.unwrap_or_default(),
            preview: if error.is_none() { preview } else { None },
            error,
            max: notes::MAX_NOTE,
            stand: form.stand.unwrap_or_default(),
            conflict: None,
        },
        if error.is_some() {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::OK
        },
    )
}

fn wants_preview(form: &NoteForm) -> bool {
    form.action.as_deref() == Some("vorschau")
}

/// Speichert Text mit `f`, wenn dafür noch Platz ist: `bytes` mehr und
/// `entries` neue Notizen. Sonst kommt die Meldung für die Seite zurück.
pub async fn store<T: Send + 'static>(
    db: &Db,
    user: i64,
    bytes: usize,
    entries: u64,
    f: impl FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
) -> Result<Result<T, &'static str>, DbError> {
    let add = Usage {
        bytes: bytes as u64,
        entries,
    };
    store_sized(db, user, move |_| Ok(add), f).await
}

/// Wie [`store`], wenn erst die Datenbank weiß, wie viel dazukommt. Kommt nichts
/// dazu, geht es auch über der Grenze: Kürzen muss immer möglich sein.
pub async fn store_sized<T: Send + 'static>(
    db: &Db,
    user: i64,
    size: impl FnOnce(&Connection) -> Result<Usage, DbError> + Send + 'static,
    f: impl FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
) -> Result<Result<T, &'static str>, DbError> {
    match db.blobs().require_room() {
        Ok(()) => {}
        Err(BlobError::NoSpace) => {
            tracing::error!("Notiz: zu wenig freier Speicherplatz auf dem Datenträger");
            return Ok(Err(NO_SPACE));
        }
        Err(e) => return Err(DbError::Io(std::io::Error::other(e))),
    }
    let quota = db.quota();
    db.call(move |c| {
        let add = size(c)?;
        if add != Usage::default()
            && let Err(full) = quota::check(c, user, quota, add)?
        {
            return Ok(Err(full.message()));
        }
        f(c).map(Ok)
    })
    .await
}

/// Neue Notiz anlegen (oder Vorschau).
pub async fn create(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<NoteForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let (title, body) = match check(&form) {
        Ok(v) => v,
        Err(m) => return again(&state, &current, None, form, Some(m)).await,
    };
    if wants_preview(&form) {
        return again(&state, &current, None, form, None).await;
    }
    let Some(space) = form.space else {
        return again(
            &state,
            &current,
            None,
            form,
            Some("Bitte einen Bereich wählen."),
        )
        .await;
    };
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let stored = store(&db, uid, body.len(), 1, move |c| {
        notes::create(c, uid, space, &title, &body)
    });
    match stored.await {
        Ok(Ok(Ok(id))) => Redirect::to(&format!("/notiz/{id}?ok=gespeichert")).into_response(),
        Ok(Ok(Err(d))) => denied(&state, &current, d),
        Ok(Err(full)) => again(&state, &current, None, form, Some(full)).await,
        Err(e) => db_error(&e),
    }
}

pub async fn load(
    state: &AppState,
    current: &Current,
    id: i64,
    need: Role,
) -> Result<(Note, spaces::Space), Response> {
    let Some(db) = state.store.db() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let uid = current.user.id;
    let res = db
        .call(move |c| {
            let note = match notes::get(c, uid, id, need)? {
                Ok(n) => n,
                Err(d) => return Ok(Err(d)),
            };
            Ok(spaces::require(c, uid, note.entry.space_id, Role::Read)?.map(|s| (note, s)))
        })
        .await;
    match res {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(d)) => Err(denied(state, current, d)),
        Err(e) => Err(db_error(&e)),
    }
}

async fn show(
    state: &AppState,
    current: &Current,
    id: i64,
    notice: Option<&'static str>,
    error: Option<&'static str>,
    status: StatusCode,
) -> Response {
    let (note, space) = match load(state, current, id, Role::Read).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let e = note.entry;
    let can_write = space.role >= Role::Write;
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let extra = db
        .call(move |c| {
            let tags = crate::tags::of_entry(c, id)?;
            let suggestions = if can_write {
                crate::tags::suggestions(c, uid)?
            } else {
                Vec::new()
            };
            Ok((tags, suggestions, links::cards_of(c, uid, id)?))
        })
        .await;
    let (tags, suggestions, used_by) = match extra {
        Ok(v) => v,
        Err(e) => return db_error(&e),
    };
    pages::render_status(
        &NotePage {
            layout: layout(state, current),
            csrf: current.csrf.clone(),
            id: e.id,
            title: e.title,
            space_id: space.id,
            space_name: space_label(space.is_private(), &space.name),
            created: token::format_utc(e.created_at),
            version: note.version,
            updated: (e.updated_at != e.created_at).then(|| token::format_utc(e.updated_at)),
            html: markdown::render(&note.body),
            can_write,
            live: LiveView::new(format!("/notiz/{id}/live"), note.version),
            tags: crate::tags::with_urls(tags),
            tags_action: format!("/eintrag/{id}/tags"),
            used_by,
            suggestions,
            notice,
            error,
        },
        status,
    )
}

/// Notiz ansehen.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<Notice>,
) -> Response {
    let notice = match q.ok.as_deref() {
        Some("gespeichert") => Some("Gespeichert."),
        Some("unveraendert") => Some("Nichts geändert, deshalb keine neue Version."),
        Some("zurueckgesetzt") => Some("Zurückgesetzt. Die Fassung davor steht im Verlauf."),
        Some("tags") => Some("Tags gespeichert."),
        _ => None,
    };
    show(&state, &current, id, notice, None, StatusCode::OK).await
}

/// Formular: Notiz bearbeiten.
pub async fn edit_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
) -> Response {
    let (note, space) = match load(&state, &current, id, Role::Write).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    pages::render_status(
        &FormPage {
            layout: layout(&state, &current),
            csrf: current.csrf.clone(),
            id: Some(id),
            title: note.entry.title,
            body: note.body,
            targets: Vec::new(),
            space: space.id,
            preview: None,
            error: None,
            max: notes::MAX_NOTE,
            stand: note.version,
            conflict: None,
        },
        StatusCode::OK,
    )
}

/// Zeigt das Formular mit der eigenen Fassung und dem Unterschied zum neuen
/// Stand. Erneutes Speichern beruht dann auf diesem Stand.
async fn conflict(state: &AppState, current: &Current, id: i64, own: Content) -> Response {
    let (note, space) = match load(state, current, id, Role::Write).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let newest = note.version;
    let info = match db.call(move |c| notes::history(c, id)).await {
        Ok(h) => h.into_iter().find(|v| v.number == newest),
        Err(e) => return db_error(&e),
    };
    let when = info.as_ref().map_or(note.entry.updated_at, |v| v.saved_at);
    let theirs = Content {
        title: note.entry.title,
        body: note.body,
    };
    // Ein fehlender Vergleich darf den eigenen Text nicht kosten.
    let cmp = compare(state, current, theirs, own.clone()).await.ok();
    pages::render_status(
        &FormPage {
            layout: layout(state, current),
            csrf: current.csrf.clone(),
            id: Some(id),
            title: own.title,
            body: own.body,
            targets: Vec::new(),
            space: space.id,
            preview: None,
            error: None,
            max: notes::MAX_NOTE,
            stand: newest,
            conflict: Some(Conflict {
                author: author_label(info.and_then(|v| v.author)),
                when: token::format_utc(when),
                cmp,
            }),
        },
        StatusCode::CONFLICT,
    )
}

/// Notiz speichern (oder Vorschau).
pub async fn save(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<NoteForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    // Erst das Recht prüfen, damit niemand ohne Schreibrecht Vorschauen erzeugt.
    if let Err(r) = load(&state, &current, id, Role::Write).await {
        return r;
    }
    let (title, body) = match check(&form) {
        Ok(v) => v,
        Err(m) => return again(&state, &current, Some(id), form, Some(m)).await,
    };
    if wants_preview(&form) {
        return again(&state, &current, Some(id), form, None).await;
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    // Ohne Angabe gilt das Formular als veraltet, damit nichts still verloren geht.
    let base = form.stand.unwrap_or_default();
    let own = Content { title, body };
    let sent = own.clone();
    let stored = store(&db, uid, own.body.len(), 0, move |c| {
        notes::update(c, uid, id, base, &sent.title, &sent.body)
    });
    match stored.await {
        Ok(Ok(Ok(Saved::Done))) => {
            Redirect::to(&format!("/notiz/{id}?ok=gespeichert")).into_response()
        }
        Ok(Ok(Ok(Saved::Unchanged))) => {
            Redirect::to(&format!("/notiz/{id}?ok=unveraendert")).into_response()
        }
        Ok(Ok(Ok(Saved::Conflict))) => conflict(&state, &current, id, own).await,
        Ok(Ok(Err(d))) => denied(&state, &current, d),
        Ok(Err(full)) => again(&state, &current, Some(id), form, Some(full)).await,
        Err(e) => db_error(&e),
    }
}

/// Formular: Löschen mit Bestätigung.
#[derive(Debug, Deserialize)]
pub struct DeleteForm {
    pub csrf: String,
    pub confirm: Option<String>,
}

impl DeleteForm {
    /// Häkchen gesetzt?
    pub fn confirmed(&self) -> bool {
        self.confirm.as_deref() == Some("ja")
    }
}

/// Notiz löschen.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<DeleteForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    if !form.confirmed() {
        return show(
            &state,
            &current,
            id,
            None,
            Some("Bitte das Löschen mit dem Häkchen bestätigen."),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db.call(move |c| notes::delete(c, uid, id)).await {
        Ok(Ok(())) => {
            tracing::info!(note = id, by = %current.user.username, "Notiz gelöscht");
            Redirect::to("/arbeitsbereich?ok=geloescht").into_response()
        }
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}
