//! Seiten für Boards: neu, ansehen, Listen verwalten, Karten anlegen. Alles
//! geht mit Formularen; Ziehen mit der Maus ist ein Zusatz (assets/board.js) und
//! nutzt dieselben Adressen.

use std::sync::Arc;

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::Connection;
use serde::Deserialize;

use crate::{
    app::AppState,
    boards::{self, DEFAULT_LISTS, Outcome, Refused},
    cards::{self, Row},
    db::DbError,
    eintrag::space_label,
    live::LiveView,
    notiz::{self, DeleteForm, NewQuery, Notice, Target},
    pages::{self, Layout},
    session::Current,
    spaces::{Denied, Role},
    suche::german_date,
};

/// Diese Kopfzeile schickt board.js mit; die Antwort ist dann nur ein Status
/// und im Fehlerfall ein kurzer Text.
const SCRIPT_HEADER: &str = "x-kb-board";

/// Anfrage aus board.js?
pub fn from_script(h: &HeaderMap) -> bool {
    h.contains_key(SCRIPT_HEADER)
}

/// Karte auf dem Board.
#[derive(Debug)]
struct CardView {
    row: Row,
    due: Option<String>,
    /// Tag mit Nummer seiner Farbe.
    tags: Vec<(String, u32)>,
}

/// Liste mit Karten und den Zielen für „nach links“ und „nach rechts“.
#[derive(Debug)]
struct ListView {
    id: i64,
    title: String,
    cards: Vec<CardView>,
    /// Vor dieser Liste landet sie bei „nach links“.
    left: Option<i64>,
    /// Bei „nach rechts“; `Some(None)`: ganz ans Ende.
    right: Option<Option<i64>>,
}

#[derive(Template)]
#[template(path = "board.html")]
struct BoardPage {
    layout: Layout,
    csrf: String,
    id: i64,
    title: String,
    space_id: i64,
    space_name: String,
    lists: Vec<ListView>,
    can_write: bool,
    live: LiveView,
    notice: Option<&'static str>,
}

#[derive(Template)]
#[template(path = "board_neu.html")]
struct NewPage {
    layout: Layout,
    csrf: String,
    targets: Vec<Target>,
    space: i64,
}

/// Farben für Tags (Klassen `tag-c0` bis `tag-c5` in app.css).
const TAG_COLORS: u32 = 6;

/// Farbe eines Tags: überall dieselbe, aus dem Vergleichsschlüssel berechnet.
fn tag_color(tag: &str) -> u32 {
    let sum = |h: u32, b: u8| h.wrapping_mul(31).wrapping_add(u32::from(b));
    crate::tags::key(tag).bytes().fold(7, sum) % TAG_COLORS
}

/// Antwort, wenn eine Änderung nicht ging.
pub fn refused(state: &AppState, current: &Current, r: Refused, script: bool) -> Response {
    let (status, heading, message) = match r {
        Refused::Denied(Denied::NotFound) => (
            StatusCode::NOT_FOUND,
            "Nicht gefunden",
            "Dieses Board oder diese Karte gibt es nicht, oder du hast keinen Zugriff.",
        ),
        Refused::Denied(Denied::Forbidden) => (
            StatusCode::FORBIDDEN,
            "Kein Zugriff",
            "Dafür brauchst du in diesem Bereich die Rolle „Schreiben“.",
        ),
        Refused::No(m) => (StatusCode::UNPROCESSABLE_ENTITY, "Nicht gespeichert", m),
    };
    if script {
        (status, message).into_response()
    } else {
        pages::error_page(state, current, status, heading, message)
    }
}

pub fn db_error(e: &DbError) -> Response {
    tracing::error!(error = %e, "Board: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// Was eine Änderung vom Kontingent braucht: Byte und neue Einträge.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cost {
    pub bytes: usize,
    pub entries: u64,
}

/// Prüft das Formular-Token und führt die Änderung `f` aus. `Err` ist die
/// fertige Antwort für alles, was nicht ging.
pub async fn change<T: Send + 'static>(
    state: &AppState,
    current: &Current,
    csrf: &str,
    script: bool,
    cost: Cost,
    f: impl FnOnce(&mut Connection, i64) -> Outcome<T> + Send + 'static,
) -> Result<T, Response> {
    if !current.csrf_ok(csrf) {
        return Err(pages::csrf_failed(state));
    }
    let Some(db) = state.store.db() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let uid = current.user.id;
    let res = if cost.bytes == 0 && cost.entries == 0 {
        db.call(move |c| f(c, uid)).await
    } else {
        notiz::store(&db, uid, cost.bytes, cost.entries, move |c| f(c, uid))
            .await
            .map(|r| r.unwrap_or_else(|full| Err(Refused::No(full))))
    };
    match res {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(r)) => Err(refused(state, current, r, script)),
        Err(e) => Err(db_error(&e)),
    }
}

/// Antwort nach einer Änderung: für das Skript nur „ok“, sonst zur Seite `to`.
pub fn done(script: bool, to: &str) -> Response {
    if script {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Redirect::to(to).into_response()
    }
}

/// Formular: neues Board.
pub async fn new_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<NewQuery>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let targets = match db.call(move |c| notiz::writable(c, uid)).await {
        Ok(t) => t,
        Err(e) => return db_error(&e),
    };
    pages::render_status(
        &NewPage {
            layout: notiz::layout(&state, &current),
            csrf: current.csrf.clone(),
            space: q.space(&targets),
            targets,
        },
        StatusCode::OK,
    )
}

/// Formular: neues Board.
#[derive(Debug, Deserialize)]
pub struct NewForm {
    csrf: String,
    title: String,
    space: i64,
    /// Haken „mit Listen beginnen“.
    lists: Option<String>,
}

/// Board anlegen.
pub async fn create(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(f): Form<NewForm>,
) -> Response {
    let made = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| {
            let lists: &[&str] = if f.lists.is_some() {
                &DEFAULT_LISTS
            } else {
                &[]
            };
            boards::create(c, uid, f.space, &f.title, lists)
        },
    );
    match made.await {
        Ok(id) => done(false, &format!("/board/{id}")),
        Err(r) => r,
    }
}

/// Verteilt die Karten auf ihre Listen.
fn list_views(lists: Vec<boards::List>, cards: Vec<Row>) -> Vec<ListView> {
    let ids: Vec<i64> = lists.iter().map(|l| l.id).collect();
    let mut out: Vec<ListView> = lists
        .into_iter()
        .enumerate()
        .map(|(i, l)| ListView {
            id: l.id,
            title: l.title,
            cards: Vec::new(),
            left: i.checked_sub(1).and_then(|p| ids.get(p).copied()),
            right: (i + 1 < ids.len()).then(|| ids.get(i + 2).copied()),
        })
        .collect();
    for row in cards {
        if let Some(l) = out.iter_mut().find(|l| l.id == row.list_id) {
            l.cards.push(CardView {
                due: row.due.as_deref().map(german_date),
                tags: row.tags.iter().map(|t| (t.clone(), tag_color(t))).collect(),
                row,
            });
        }
    }
    out
}

/// Board ansehen.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<Notice>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let loaded = db
        .call(move |c| {
            Ok(match boards::get(c, uid, id, Role::Read)? {
                Ok(b) => Ok((b, boards::lists(c, id)?, cards::on_board(c, uid, id)?)),
                Err(d) => Err(d),
            })
        })
        .await;
    let (board, lists, cards) = match loaded {
        Ok(Ok(v)) => v,
        Ok(Err(d)) => return refused(&state, &current, d.into(), false),
        Err(e) => return db_error(&e),
    };
    pages::render_status(
        &BoardPage {
            layout: notiz::layout(&state, &current),
            csrf: current.csrf.clone(),
            id,
            title: board.title,
            space_id: board.space.id,
            space_name: space_label(board.space.is_private(), &board.space.name),
            lists: list_views(lists, cards),
            can_write: board.space.role >= Role::Write,
            live: LiveView::new(format!("/board/{id}/live"), board.revision),
            notice: (q.ok.as_deref() == Some("karte-weg")).then_some("Karte gelöscht."),
        },
        StatusCode::OK,
    )
}

/// Formular mit einem Namen (Board, Liste).
#[derive(Debug, Deserialize)]
pub struct TitleForm {
    csrf: String,
    title: String,
}

/// Board umbenennen.
pub async fn rename(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<TitleForm>,
) -> Response {
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| boards::rename(c, uid, id, &f.title),
    );
    match res.await {
        Ok(()) => done(false, &format!("/board/{id}")),
        Err(r) => r,
    }
}

/// Board löschen.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<DeleteForm>,
) -> Response {
    let confirmed = f.confirmed();
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| {
            if !confirmed {
                return Ok(Err(Refused::No(CONFIRM)));
            }
            boards::delete(c, uid, id)
        },
    );
    match res.await {
        Ok(()) => {
            tracing::info!(board = id, by = %current.user.username, "Board gelöscht");
            done(false, "/arbeitsbereich?ok=board-weg")
        }
        Err(r) => r,
    }
}

/// Meldung, wenn das Häkchen fehlt.
pub const CONFIRM: &str = "Bitte das Löschen mit dem Häkchen bestätigen.";

/// Liste anhängen.
pub async fn add_list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<TitleForm>,
) -> Response {
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| boards::add_list(c, uid, id, &f.title),
    );
    match res.await {
        Ok(list) => done(false, &format!("/board/{id}#liste-{list}")),
        Err(r) => r,
    }
}

/// Liste umbenennen.
pub async fn rename_list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(list): Path<i64>,
    Form(f): Form<TitleForm>,
) -> Response {
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| boards::rename_list(c, uid, list, &f.title),
    );
    match res.await {
        Ok(board) => done(false, &format!("/board/{board}#liste-{list}")),
        Err(r) => r,
    }
}

/// Formular: Liste verschieben.
#[derive(Debug, Deserialize)]
pub struct MoveListForm {
    csrf: String,
    /// Vor diese Liste; leer: ganz nach rechts.
    #[serde(default)]
    before: String,
}

/// Liest „vor …“: leer heißt ans Ende.
pub fn parse_before(raw: &str) -> Result<Option<i64>, Refused> {
    match raw {
        "" => Ok(None),
        s => s
            .parse()
            .map(Some)
            .map_err(|_| Refused::No(boards::PLACE_GONE)),
    }
}

/// Liste verschieben.
pub async fn move_list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(list): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<MoveListForm>,
) -> Response {
    let script = from_script(&headers);
    let res = change(
        &state,
        &current,
        &f.csrf,
        script,
        Cost::default(),
        move |c, uid| match parse_before(&f.before) {
            Ok(before) => boards::move_list(c, uid, list, before),
            Err(r) => Ok(Err(r)),
        },
    );
    match res.await {
        Ok(board) => done(script, &format!("/board/{board}#liste-{list}")),
        Err(r) => r,
    }
}

/// Formular: Liste löschen.
#[derive(Debug, Deserialize)]
pub struct DeleteListForm {
    csrf: String,
    confirm: Option<String>,
    /// Karten, die die Seite gezeigt hat, mit Komma getrennt.
    cards: String,
}

/// Liste mit ihren Karten löschen.
pub async fn delete_list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(list): Path<i64>,
    Form(f): Form<DeleteListForm>,
) -> Response {
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| {
            if f.confirm.as_deref() != Some("ja") {
                return Ok(Err(Refused::No(CONFIRM)));
            }
            // Was keine Nummer ist, passt zu keiner Karte.
            let seen = f
                .cards
                .split_terminator(',')
                .map(|s| s.parse().unwrap_or(0));
            boards::delete_list(c, uid, list, &seen.collect::<Vec<i64>>())
        },
    );
    match res.await {
        Ok(board) => {
            tracing::info!(list, board, by = %current.user.username, "Liste gelöscht");
            done(false, &format!("/board/{board}"))
        }
        Err(r) => r,
    }
}

/// Karte unten an eine Liste hängen.
pub async fn add_card(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(list): Path<i64>,
    Form(f): Form<TitleForm>,
) -> Response {
    let cost = Cost {
        bytes: 0,
        entries: 1,
    };
    let res = change(&state, &current, &f.csrf, false, cost, move |c, uid| {
        cards::create(c, uid, list, &f.title)
    });
    match res.await {
        Ok((board, _)) => done(false, &format!("/board/{board}#liste-{list}")),
        Err(r) => r,
    }
}
