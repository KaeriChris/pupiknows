//! Seiten für Bereiche: eigene Bereiche, anlegen, Mitglieder und Rollen.
//!
//! Jede Aktion prüft die Rolle mit `spaces::require` **im selben DB-Aufruf** wie
//! die Änderung selbst, damit zwischen Prüfung und Änderung niemand die Rechte
//! entziehen kann.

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
    boards,
    db::DbError,
    entries,
    ordner::{self, Listing},
    pages::{self, Layout, Section},
    session::Current,
    spaces::{self, Change, Denied, Member, Refusal, Role, Space, Summary},
    users,
};

/// Kennung der Aktion „Bereich gelöscht“ (Protokoll, Aufräumen).
const DELETED: &str = "gelöscht";

/// Meldungen nach Weiterleitung.
#[derive(Debug, Deserialize)]
pub struct Notice {
    #[serde(default)]
    ok: String,
}

fn notice_text(key: &str) -> Option<&'static str> {
    Some(match key {
        "angelegt" => "Bereich angelegt.",
        "name" => "Name gespeichert.",
        "mitglied" => "Mitglied hinzugefügt.",
        "rolle" => "Rolle geändert.",
        "entfernt" => "Mitglied entfernt.",
        "verlassen" => "Du hast den Bereich verlassen.",
        "geloescht" => "Bereich gelöscht.",
        "ordner-weg" => "Ordner gelöscht.",
        _ => return None,
    })
}

#[derive(Template)]
#[template(path = "spaces.html")]
struct ListPage {
    layout: Layout,
    csrf: String,
    rows: Vec<Summary>,
    notice: Option<&'static str>,
    error: Option<String>,
    new_name: String,
}

#[derive(Template)]
#[template(path = "space.html")]
struct DetailPage {
    layout: Layout,
    csrf: String,
    me: i64,
    space: Space,
    members: Vec<Member>,
    list: Listing,
    boards: Vec<boards::Listed>,
    roles: [Role; 3],
    notice: Option<&'static str>,
    error: Option<String>,
}

impl DetailPage {
    fn can_manage(&self) -> bool {
        self.space.role == Role::Manage && !self.space.is_private()
    }

    fn can_write(&self) -> bool {
        self.space.role >= Role::Write
    }
}

fn internal(e: &DbError) -> Response {
    tracing::error!(error = %e, "Bereiche: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn denied(state: &AppState, current: &Current, d: Denied) -> Response {
    match d {
        Denied::NotFound => pages::error_page(
            state,
            current,
            StatusCode::NOT_FOUND,
            "Nicht gefunden",
            "Diesen Bereich gibt es nicht, oder du bist kein Mitglied.",
        ),
        Denied::Forbidden => pages::error_page(
            state,
            current,
            StatusCode::FORBIDDEN,
            "Kein Zugriff",
            "Dafür brauchst du in diesem Bereich die Rolle „Verwalten“.",
        ),
    }
}

async fn show_list(
    state: &AppState,
    current: &Current,
    notice: Option<&'static str>,
    error: Option<String>,
    new_name: String,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    match db.call(move |c| spaces::list_for(c, me)).await {
        Ok(rows) => pages::render_status(
            &ListPage {
                layout: Layout::new(state, Some(Section::Bereiche), current),
                csrf: current.csrf.clone(),
                rows,
                notice,
                error,
                new_name,
            },
            status,
        ),
        Err(e) => internal(&e),
    }
}

/// Liste der eigenen Bereiche.
pub async fn list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    show_list(
        &state,
        &current,
        notice_text(&q.ok),
        None,
        String::new(),
        StatusCode::OK,
    )
    .await
}

/// Formular „Neuer Bereich“ und „Umbenennen“.
#[derive(Debug, Deserialize)]
pub struct NameForm {
    csrf: String,
    name: String,
}

/// Legt einen geteilten Bereich an.
pub async fn create(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<NameForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(name) = spaces::normalize_name(&form.name) else {
        let keep: String = form.name.chars().take(64).collect();
        return show_list(
            &state,
            &current,
            None,
            Some("Der Name muss 1 bis 64 Zeichen lang sein.".into()),
            keep,
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    };
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    match db.call(move |c| spaces::create_shared(c, me, &name)).await {
        Ok(Some(id)) => {
            tracing::info!(by = %current.user.username, space = id, "Bereich angelegt");
            Redirect::to(&format!("/bereiche/{id}?ok=angelegt")).into_response()
        }
        Ok(None) => {
            show_list(
                &state,
                &current,
                None,
                Some(format!(
                    "Du verwaltest schon {} Bereiche, mehr geht nicht.",
                    spaces::MAX_MANAGED
                )),
                String::new(),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
        Err(e) => internal(&e),
    }
}

type Loaded = (Space, Vec<Member>, Listing, Vec<boards::Listed>);

/// Daten für die Detailseite, mit Rechteprüfung (mindestens Lesen).
fn load(c: &Connection, me: i64, id: i64) -> Result<Result<Loaded, Denied>, DbError> {
    let space = match spaces::require(c, me, id, Role::Read)? {
        Ok(space) => space,
        Err(d) => return Ok(Err(d)),
    };
    let members = if space.is_private() {
        Vec::new()
    } else {
        spaces::members(c, id)?
    };
    let list = match ordner::root_listing(c, me, id)? {
        Ok(l) => l,
        Err(d) => return Ok(Err(d)),
    };
    let boards = boards::recent(c, me, Some(id), boards::MAX_BOARDS)?;
    Ok(Ok((space, members, list, boards)))
}

async fn show_detail(
    state: &AppState,
    current: &Current,
    id: i64,
    notice: Option<&'static str>,
    error: Option<String>,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    match db.call(move |c| load(c, me, id)).await {
        Ok(Ok((space, members, list, boards))) => pages::render_status(
            &DetailPage {
                layout: Layout::new(state, Some(Section::Bereiche), current),
                csrf: current.csrf.clone(),
                me,
                space,
                members,
                list,
                boards,
                roles: Role::ALL,
                notice,
                error,
            },
            status,
        ),
        Ok(Err(d)) => denied(state, current, d),
        Err(e) => internal(&e),
    }
}

/// Bereichsseite mit Fehlermeldung (z. B. Ordner ließ sich nicht anlegen).
pub async fn refused(state: &AppState, current: &Current, id: i64, msg: &'static str) -> Response {
    show_detail(
        state,
        current,
        id,
        None,
        Some(msg.into()),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await
}

/// Detailseite eines Bereichs.
pub async fn detail(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<Notice>,
) -> Response {
    show_detail(
        &state,
        &current,
        id,
        notice_text(&q.ok),
        None,
        StatusCode::OK,
    )
    .await
}

/// Ergebnis einer Aktion an einem Bereich.
enum Outcome {
    /// Erfolgreich; Ziel der Weiterleitung.
    Done(String),
    /// Abgelehnt mit Meldung (Seite neu zeigen).
    Refused(&'static str),
    /// Keine Rechte.
    Denied(Denied),
}

impl From<Refusal> for Outcome {
    fn from(r: Refusal) -> Self {
        Self::Refused(r.message())
    }
}

/// Führt eine Aktion aus: Rechteprüfung und Änderung im selben DB-Aufruf.
async fn act<F>(state: &AppState, current: &Current, id: i64, what: &'static str, f: F) -> Response
where
    F: FnOnce(&mut Connection, i64) -> Result<Outcome, DbError> + Send + 'static,
{
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let me = current.user.id;
    match db.call(move |c| f(c, me)).await {
        Ok(Outcome::Done(to)) => {
            tracing::info!(by = %current.user.username, space = id, what, "Bereich geändert");
            if what == DELETED {
                // Einträge sind per Kaskade weg; Dateien ohne Eintrag wegräumen.
                entries::collect_garbage_later(db);
            }
            Redirect::to(&to).into_response()
        }
        Ok(Outcome::Refused(msg)) => {
            show_detail(
                state,
                current,
                id,
                None,
                Some(msg.into()),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
        Ok(Outcome::Denied(d)) => denied(state, current, d),
        Err(e) => internal(&e),
    }
}

/// Prüft „Verwalten“ in einem geteilten Bereich.
fn manage(c: &Connection, me: i64, id: i64) -> Result<Result<Space, Outcome>, DbError> {
    Ok(match spaces::require(c, me, id, Role::Manage)? {
        Ok(s) if s.is_private() => Err(Refusal::NotShared.into()),
        Ok(s) => Ok(s),
        Err(d) => Err(Outcome::Denied(d)),
    })
}

/// Benennt einen geteilten Bereich um.
pub async fn rename(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<NameForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let name = spaces::normalize_name(&form.name);
    act(&state, &current, id, "umbenannt", move |c, me| {
        if let Err(o) = manage(c, me, id)? {
            return Ok(o);
        }
        let Some(name) = name else {
            return Ok(Outcome::Refused(
                "Der Name muss 1 bis 64 Zeichen lang sein.",
            ));
        };
        spaces::rename(c, id, &name)?;
        Ok(Outcome::Done(format!("/bereiche/{id}?ok=name")))
    })
    .await
}

/// Formular „Mitglied hinzufügen“.
#[derive(Debug, Deserialize)]
pub struct AddForm {
    csrf: String,
    username: String,
    role: String,
}

/// Fügt ein Konto als Mitglied hinzu.
pub async fn add_member(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<AddForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(role) = Role::parse(&form.role) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let username = users::normalize_username(&form.username);
    act(
        &state,
        &current,
        id,
        "Mitglied hinzugefügt",
        move |c, me| {
            if let Err(o) = manage(c, me, id)? {
                return Ok(o);
            }
            // Erst nach der Rechteprüfung nachsehen, ob es das Konto gibt.
            let user = match username {
                Some(u) => users::active_id(c, &u)?,
                None => None,
            };
            let Some(uid) = user else {
                return Ok(Outcome::Refused(
                    "Ein aktives Konto mit diesem Namen gibt es nicht.",
                ));
            };
            Ok(
                match spaces::change_member(c, id, Change::Add(uid, role))? {
                    Ok(()) => Outcome::Done(format!("/bereiche/{id}?ok=mitglied")),
                    Err(r) => r.into(),
                },
            )
        },
    )
    .await
}

/// Formular für ein Mitglied: Rolle ändern oder entfernen.
#[derive(Debug, Deserialize)]
pub struct MemberForm {
    csrf: String,
    action: String,
    #[serde(default)]
    role: String,
}

/// Ändert die Rolle eines Mitglieds oder entfernt es.
pub async fn member_action(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path((id, uid)): Path<(i64, i64)>,
    Form(form): Form<MemberForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let (change, ok) = match form.action.as_str() {
        "rolle" => match Role::parse(&form.role) {
            Some(r) => (Change::SetRole(uid, r), "rolle"),
            None => return StatusCode::BAD_REQUEST.into_response(),
        },
        "entfernen" => (Change::Remove(uid), "entfernt"),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    act(&state, &current, id, ok, move |c, me| {
        if let Err(o) = manage(c, me, id)? {
            return Ok(o);
        }
        Ok(match spaces::change_member(c, id, change)? {
            // Wer sich selbst die Verwaltung nimmt, sieht danach die normale Ansicht.
            Ok(()) => Outcome::Done(format!("/bereiche/{id}?ok={ok}")),
            Err(r) => r.into(),
        })
    })
    .await
}

/// Verlässt einen geteilten Bereich.
pub async fn leave(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<crate::auth::CsrfForm>,
) -> Response {
    if !form.matches(&current) {
        return pages::csrf_failed(&state);
    }
    act(&state, &current, id, "verlassen", move |c, me| {
        match spaces::require(c, me, id, Role::Read)? {
            Ok(s) if s.is_private() => return Ok(Refusal::NotShared.into()),
            Ok(_) => {}
            Err(d) => return Ok(Outcome::Denied(d)),
        }
        Ok(match spaces::change_member(c, id, Change::Remove(me))? {
            Ok(()) => Outcome::Done("/bereiche?ok=verlassen".into()),
            Err(r) => r.into(),
        })
    })
    .await
}

/// Formular „Bereich löschen“.
#[derive(Debug, Deserialize)]
pub struct DeleteForm {
    csrf: String,
    #[serde(default)]
    confirm: String,
}

/// Löscht einen geteilten Bereich.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<DeleteForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let confirmed = form.confirm == "yes";
    act(&state, &current, id, DELETED, move |c, me| {
        if let Err(o) = manage(c, me, id)? {
            return Ok(o);
        }
        if !confirmed {
            return Ok(Outcome::Refused(
                "Zum Löschen bitte das Häkchen „Wirklich löschen“ setzen.",
            ));
        }
        spaces::delete_shared(c, id)?;
        Ok(Outcome::Done("/bereiche?ok=geloescht".into()))
    })
    .await
}
