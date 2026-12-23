//! Ordner ansehen und pflegen: `/ordner/{id}` sowie freie Ordner anlegen,
//! umbenennen und löschen. Rechte nur über `folders`/`spaces`.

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
    db::DbError,
    eintrag::space_label,
    entries,
    folders::{self, Folder, Refusal},
    pages::{self, Layout, Section},
    session::Current,
    spaces::{self, Denied, Role, Space},
    token,
};

/// So viele Einträge zeigt ein Ordner.
pub const ENTRY_LIMIT: i64 = 200;

/// Eintrag in einer Ordnerliste.
#[derive(Debug)]
pub struct EntryRow {
    /// ID.
    pub id: i64,
    /// Titel.
    pub title: String,
    /// Abgelegt.
    pub when: String,
}

/// Unterordner in einer Liste.
#[derive(Debug)]
pub struct FolderRow {
    /// ID.
    pub id: i64,
    /// Anzeigename.
    pub label: String,
    /// Frei angelegt (sonst feste Ebene).
    pub free: bool,
}

/// Inhalt einer Stelle im Baum (Bereich oder Ordner).
#[derive(Debug, Default)]
pub struct Listing {
    /// Unterordner.
    pub folders: Vec<FolderRow>,
    /// Eingeordnete Einträge direkt hier.
    pub entries: Vec<EntryRow>,
    /// Noch nicht eingeordnete Einträge (nur auf der obersten Ebene).
    pub unsorted: Vec<EntryRow>,
    /// Ob hier freie Ordner angelegt werden dürfen.
    pub holds_free: bool,
}

fn rows(list: Vec<entries::Entry>) -> Vec<EntryRow> {
    list.into_iter()
        .map(|e| EntryRow {
            id: e.id,
            title: e.title,
            when: token::format_utc(e.created_at),
        })
        .collect()
}

/// Lädt Unterordner und Einträge einer Stelle (Rechte prüft der Aufrufer).
pub fn listing(c: &Connection, space: i64, at: Option<&Folder>) -> Result<Listing, DbError> {
    let id = at.map(|f| f.id);
    Ok(Listing {
        folders: folders::children(c, space, id)?
            .into_iter()
            .map(|f| FolderRow {
                free: f.is_free(),
                id: f.id,
                label: f.label,
            })
            .collect(),
        entries: rows(entries::in_folder(c, space, id, true, ENTRY_LIMIT)?),
        unsorted: if at.is_none() {
            rows(entries::in_folder(c, space, None, false, ENTRY_LIMIT)?)
        } else {
            Vec::new()
        },
        holds_free: folders::holds_free(folders::structure(c)?, at),
    })
}

#[derive(Template)]
#[template(path = "ordner.html")]
struct FolderPage {
    layout: Layout,
    csrf: String,
    space: Space,
    space_name: String,
    folder: Folder,
    crumbs: Vec<Folder>,
    list: Listing,
    can_write: bool,
    notice: Option<&'static str>,
    error: Option<&'static str>,
}

/// Meldung nach Weiterleitung.
#[derive(Debug, Deserialize)]
pub struct Notice {
    #[serde(default)]
    ok: String,
}

fn notice_text(key: &str) -> Option<&'static str> {
    Some(match key {
        "angelegt" => "Ordner angelegt.",
        "name" => "Ordner umbenannt.",
        "geloescht" => "Ordner gelöscht.",
        _ => return None,
    })
}

fn internal(e: &DbError) -> Response {
    tracing::error!(error = %e, "Ordner: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn denied(state: &AppState, current: &Current, d: Denied) -> Response {
    match d {
        Denied::NotFound => pages::error_page(
            state,
            current,
            StatusCode::NOT_FOUND,
            "Nicht gefunden",
            "Diesen Ordner gibt es nicht, oder du hast keinen Zugriff.",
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

type Loaded = (Folder, Space, Vec<Folder>, Listing);

async fn show(
    state: &AppState,
    current: &Current,
    id: i64,
    notice: Option<&'static str>,
    error: Option<&'static str>,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    let loaded = db
        .call(move |c| -> Result<Result<Loaded, Denied>, DbError> {
            let (folder, space) = match folders::get(c, me, id, Role::Read)? {
                Ok(v) => v,
                Err(d) => return Ok(Err(d)),
            };
            let mut crumbs = folders::path(c, id)?;
            crumbs.pop();
            let list = listing(c, space.id, Some(&folder))?;
            Ok(Ok((folder, space, crumbs, list)))
        })
        .await;
    let (folder, space, crumbs, list) = match loaded {
        Ok(Ok(v)) => v,
        Ok(Err(d)) => return denied(state, current, d),
        Err(e) => return internal(&e),
    };
    pages::render_status(
        &FolderPage {
            layout: Layout::new(state, Some(Section::Bereiche), current),
            csrf: current.csrf.clone(),
            space_name: space_label(space.is_private(), &space.name),
            can_write: space.role >= Role::Write,
            space,
            folder,
            crumbs,
            list,
            notice,
            error,
        },
        status,
    )
}

/// Seite eines Ordners.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<Notice>,
) -> Response {
    show(
        &state,
        &current,
        id,
        notice_text(&q.ok),
        None,
        StatusCode::OK,
    )
    .await
}

/// Formular mit Namen.
#[derive(Debug, Deserialize)]
pub struct NameForm {
    csrf: String,
    #[serde(default)]
    name: String,
}

/// Formular ohne Felder.
#[derive(Debug, Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

/// Wohin nach einer Ablehnung: Ordnerseite oder Bereichsseite.
enum Back {
    Folder(i64),
    Space(i64),
}

async fn refused(state: &AppState, current: &Current, back: Back, r: Refusal) -> Response {
    match back {
        Back::Folder(id) => {
            show(
                state,
                current,
                id,
                None,
                Some(r.message()),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
        Back::Space(id) => crate::bereiche::refused(state, current, id, r.message()).await,
    }
}

async fn create(
    state: &AppState,
    current: &Current,
    space: Option<i64>,
    parent: Option<i64>,
    form: NameForm,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    let result = db
        .call(move |c| {
            // Der Bereich kommt aus der Adresse oder aus dem Elternordner.
            let space = match (space, parent) {
                (Some(s), _) => s,
                (None, Some(p)) => match folders::get(c, me, p, Role::Read)? {
                    Ok((f, _)) => f.space_id,
                    Err(d) => return Ok((0, Err(d))),
                },
                (None, None) => return Ok((0, Err(Denied::NotFound))),
            };
            Ok((
                space,
                folders::create_free(c, me, space, parent, &form.name)?,
            ))
        })
        .await;
    let back = match parent {
        Some(p) => Back::Folder(p),
        None => Back::Space(space.unwrap_or(0)),
    };
    match result {
        Ok((sid, Ok(Ok(id)))) => {
            tracing::info!(by = %current.user.username, space = sid, folder = id, "Ordner angelegt");
            Redirect::to(&format!("/ordner/{id}?ok=angelegt")).into_response()
        }
        Ok((_, Ok(Err(r)))) => refused(state, current, back, r).await,
        Ok((_, Err(d))) => denied(state, current, d),
        Err(e) => internal(&e),
    }
}

/// Freier Ordner direkt im Bereich (nur bei leerer Grundstruktur erlaubt).
pub async fn create_in_space(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(space): Path<i64>,
    Form(form): Form<NameForm>,
) -> Response {
    create(&state, &current, Some(space), None, form).await
}

/// Freier Ordner unter einem Ordner.
pub async fn create_below(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(parent): Path<i64>,
    Form(form): Form<NameForm>,
) -> Response {
    create(&state, &current, None, Some(parent), form).await
}

/// Benennt einen freien Ordner um.
pub async fn rename(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<NameForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    match db
        .call(move |c| folders::rename_free(c, me, id, &form.name))
        .await
    {
        Ok(Ok(Ok(()))) => {
            tracing::info!(by = %current.user.username, folder = id, "Ordner umbenannt");
            Redirect::to(&format!("/ordner/{id}?ok=name")).into_response()
        }
        Ok(Ok(Err(r))) => refused(&state, &current, Back::Folder(id), r).await,
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => internal(&e),
    }
}

/// Löscht einen leeren Ordner.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<CsrfForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    let result = db
        .call(move |c| {
            let space = match folders::get(c, me, id, Role::Read)? {
                Ok((f, _)) => f.space_id,
                Err(d) => return Ok((0, Err(d))),
            };
            Ok((space, folders::delete(c, me, id)?))
        })
        .await;
    match result {
        Ok((space, Ok(Ok(parent)))) => {
            tracing::info!(by = %current.user.username, folder = id, "Ordner gelöscht");
            let to = match parent {
                Some(p) => format!("/ordner/{p}?ok=geloescht"),
                None => format!("/bereiche/{space}?ok=ordner-weg"),
            };
            Redirect::to(&to).into_response()
        }
        Ok((_, Ok(Err(r)))) => refused(&state, &current, Back::Folder(id), r).await,
        Ok((_, Err(d))) => denied(&state, &current, d),
        Err(e) => internal(&e),
    }
}

/// Für die Bereichsseite: Inhalt der obersten Ebene, nur mit Leserecht.
pub fn root_listing(
    c: &Connection,
    me: i64,
    space: i64,
) -> Result<Result<Listing, Denied>, DbError> {
    match spaces::require(c, me, space, Role::Read)? {
        Ok(_) => Ok(Ok(listing(c, space, None)?)),
        Err(d) => Ok(Err(d)),
    }
}
