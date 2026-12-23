//! Seite einer Karte: Beschreibung, Checkliste, Termin, Zuständige, Tags,
//! verschieben und löschen.

use std::sync::Arc;

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    boards::{self, List, Refused},
    boardseite::{CONFIRM, Cost, change, db_error, done, from_script, parse_before, refused},
    cards::{self, Card, Check, CheckChange, Person, Place},
    eintrag::space_label,
    entries, markdown,
    notes::Saved,
    notiz::{self, DeleteForm, Notice},
    pages::{self, Layout},
    session::Current,
    spaces::Role,
    suche::german_date,
    tags, token,
};

#[derive(Template)]
#[template(path = "karte.html")]
struct CardPage {
    layout: Layout,
    csrf: String,
    id: i64,
    card: Card,
    space_name: String,
    created: String,
    updated: Option<String>,
    due: Option<String>,
    /// Beschreibung als HTML.
    html: String,
    lists: Vec<List>,
    checks: Vec<Check>,
    members: Vec<Person>,
    /// Wer noch zuständig werden kann.
    others: Vec<Person>,
    can_write: bool,
    tags: Vec<(String, String)>,
    tags_action: String,
    suggestions: Vec<String>,
    draft: Draft,
    max: usize,
    notice: Option<&'static str>,
}

/// Inhalt des Formulars „Bearbeiten“.
#[derive(Debug)]
struct Draft {
    title: String,
    body: String,
    /// Stand, auf dem der Text beruht.
    stand: i64,
    /// Aufgeklappt mit dieser Meldung: Speichern ging nicht.
    error: Option<&'static str>,
}

impl CardPage {
    fn list_title(&self) -> &str {
        self.lists
            .iter()
            .find(|l| l.id == self.card.list_id)
            .map_or("", |l| l.title.as_str())
    }

    fn checked(&self) -> usize {
        self.checks.iter().filter(|c| c.done).count()
    }
}

async fn show(
    state: &AppState,
    current: &Current,
    id: i64,
    notice: Option<&'static str>,
    mut draft: Option<Draft>,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let loaded = db
        .call(move |c| {
            let card = match cards::get(c, uid, id, Role::Read)? {
                Ok(k) => k,
                Err(d) => return Ok(Err(d)),
            };
            let can_write = card.board.space.role >= Role::Write;
            let members = cards::members(c, id)?;
            let (mut others, mut suggestions) = (Vec::new(), Vec::new());
            if can_write {
                others = cards::assignable(c, card.board.space.id)?;
                others.retain(|p| !members.contains(p));
                suggestions = tags::suggestions(c, uid)?;
            }
            let lists = boards::lists(c, card.board.id)?;
            let rest = (cards::checks(c, id)?, tags::of_entry(c, id)?);
            Ok(Ok((card, lists, members, others, suggestions, rest)))
        })
        .await;
    let (card, lists, members, others, suggestions, (checks, tag_list)) = match loaded {
        Ok(Ok(v)) => v,
        Ok(Err(d)) => return refused(state, current, d.into(), false),
        Err(e) => return db_error(&e),
    };
    // Der neue Stand ist jetzt zu sehen, erst ab hier darf er ersetzt werden.
    if let Some(d) = draft.as_mut().filter(|_| status == StatusCode::CONFLICT) {
        d.stand = card.version;
    }
    let e = &card.entry;
    pages::render_status(
        &CardPage {
            layout: notiz::layout(state, current),
            csrf: current.csrf.clone(),
            id,
            space_name: space_label(card.board.space.is_private(), &card.board.space.name),
            created: token::format_utc(e.created_at),
            updated: (e.updated_at != e.created_at).then(|| token::format_utc(e.updated_at)),
            due: card.due.as_deref().map(german_date),
            html: markdown::render(&card.body),
            can_write: card.board.space.role >= Role::Write,
            draft: draft.unwrap_or_else(|| Draft {
                title: e.title.clone(),
                body: card.body.clone(),
                stand: card.version,
                error: None,
            }),
            card,
            lists,
            checks,
            members,
            others,
            tags: tags::with_urls(tag_list),
            tags_action: format!("/eintrag/{id}/tags"),
            suggestions,
            max: cards::MAX_BODY,
            notice,
        },
        status,
    )
}

/// Karte ansehen.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<Notice>,
) -> Response {
    let notice = match q.ok.as_deref() {
        Some("gespeichert") => Some("Gespeichert."),
        Some("verschoben") => Some("Verschoben."),
        Some("tags") => Some("Tags gespeichert."),
        _ => None,
    };
    show(&state, &current, id, notice, None, StatusCode::OK).await
}

/// Zurück zur Karte nach einer Änderung.
fn back(id: i64, res: Result<(), Response>, ok: &str) -> Response {
    match res {
        Ok(()) => done(false, &format!("/karte/{id}{ok}")),
        Err(r) => r,
    }
}

/// Formular: Titel und Beschreibung.
#[derive(Debug, Deserialize)]
pub struct EditForm {
    csrf: String,
    title: String,
    body: String,
    /// Stand, den das Formular gezeigt hat.
    stand: i64,
}

const CONFLICT: &str = "Noch nicht gespeichert: Jemand hat diese Karte geändert, während du sie bearbeitet hast. Oben steht der neue Stand, im Formular dein Text. Übernimm, was bleiben soll, und speichere dann.";

/// Titel und Beschreibung speichern. Geht das nicht, bleibt der eigene Text im
/// Formular stehen.
pub async fn save(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<EditForm>,
) -> Response {
    if !current.csrf_ok(&f.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let (title, body, new_body) = (f.title.clone(), f.body.clone(), f.body.clone());
    let res = notiz::store_sized(
        &db,
        uid,
        move |c| cards::growth(c, uid, id, &new_body),
        move |c| cards::update(c, uid, id, f.stand, &title, &body),
    );
    let (error, status) = match res.await {
        Ok(Ok(Ok(Saved::Done | Saved::Unchanged))) => {
            return done(false, &format!("/karte/{id}?ok=gespeichert"));
        }
        Ok(Ok(Ok(Saved::Conflict))) => (CONFLICT, StatusCode::CONFLICT),
        // Kontingent voll oder Eingabe ungültig.
        Ok(Err(m) | Ok(Err(Refused::No(m)))) => (m, StatusCode::UNPROCESSABLE_ENTITY),
        // Wer nicht schreiben darf, bekommt keine Seite mit Formular.
        Ok(Ok(Err(denied))) => return refused(&state, &current, denied, false),
        Err(e) => return db_error(&e),
    };
    let draft = Draft {
        title: f.title.chars().take(entries::MAX_TITLE).collect(),
        body: f.body.chars().take(cards::MAX_BODY).collect(),
        stand: f.stand,
        error: Some(error),
    };
    show(&state, &current, id, None, Some(draft), status).await
}

/// Formular: Termin.
#[derive(Debug, Deserialize)]
pub struct DueForm {
    csrf: String,
    /// `JJJJ-MM-TT`; leer: kein Termin.
    #[serde(default)]
    date: String,
}

/// Termin setzen oder entfernen.
pub async fn due(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<DueForm>,
) -> Response {
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| cards::set_due(c, uid, id, &f.date),
    );
    back(id, res.await, "?ok=gespeichert")
}

/// Formular: erledigt oder offen (Karte, Punkt der Checkliste). Der gewünschte
/// Stand steht dabei, damit doppeltes Absenden nichts umdreht.
#[derive(Debug, Deserialize)]
pub struct DoneForm {
    csrf: String,
    /// `ja` oder `nein`.
    done: String,
}

/// Karte erledigt oder wieder offen.
pub async fn set_done(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<DoneForm>,
) -> Response {
    let on = f.done == "ja";
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| cards::set_done(c, uid, id, on),
    );
    back(id, res.await, "")
}

/// Formular: Karte verschieben.
#[derive(Debug, Deserialize)]
pub struct MoveForm {
    csrf: String,
    list: i64,
    /// `oben`; sonst gilt `before`.
    #[serde(default)]
    place: String,
    /// Vor diese Karte; leer: ganz unten.
    #[serde(default)]
    before: String,
}

/// Karte verschieben.
pub async fn move_to(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<MoveForm>,
) -> Response {
    let script = from_script(&headers);
    let res = change(
        &state,
        &current,
        &f.csrf,
        script,
        Cost::default(),
        move |c, uid| {
            let place = match parse_before(&f.before) {
                _ if f.place == "oben" => Place::Top,
                Ok(Some(b)) => Place::Before(b),
                Ok(None) => Place::Bottom,
                Err(r) => return Ok(Err(r)),
            };
            cards::move_to(c, uid, id, f.list, place)
        },
    );
    match res.await {
        Ok(()) => done(script, &format!("/karte/{id}?ok=verschoben")),
        Err(r) => r,
    }
}

/// Formular: zuständig oder nicht mehr.
#[derive(Debug, Deserialize)]
pub struct AssignForm {
    csrf: String,
    user: i64,
    /// `ja` oder `nein`.
    on: String,
}

/// Zuständige ändern.
pub async fn assign(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<AssignForm>,
) -> Response {
    let on = f.on == "ja";
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| cards::assign(c, uid, id, f.user, on),
    );
    back(id, res.await, "")
}

/// Formular: neuer Punkt.
#[derive(Debug, Deserialize)]
pub struct CheckForm {
    csrf: String,
    text: String,
}

/// Punkt an die Checkliste hängen.
pub async fn add_check(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<CheckForm>,
) -> Response {
    let cost = Cost {
        bytes: f.text.len(),
        entries: 0,
    };
    let res = change(&state, &current, &f.csrf, false, cost, move |c, uid| {
        cards::add_check(c, uid, id, &f.text)
    });
    back(id, res.await, "#checkliste")
}

/// Punkt abhaken oder wieder öffnen.
pub async fn set_check(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path((id, check)): Path<(i64, i64)>,
    Form(f): Form<DoneForm>,
) -> Response {
    let what = CheckChange::Done(f.done == "ja");
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| cards::change_check(c, uid, id, check, what),
    );
    back(id, res.await, "#checkliste")
}

/// Formular nur mit Token.
#[derive(Debug, Deserialize)]
pub struct PlainForm {
    csrf: String,
}

/// Punkt löschen.
pub async fn delete_check(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path((id, check)): Path<(i64, i64)>,
    Form(f): Form<PlainForm>,
) -> Response {
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| cards::change_check(c, uid, id, check, CheckChange::Delete),
    );
    back(id, res.await, "#checkliste")
}

/// Karte löschen.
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
            cards::delete(c, uid, id)
        },
    );
    match res.await {
        Ok(board) => {
            tracing::info!(card = id, board, by = %current.user.username, "Karte gelöscht");
            done(false, &format!("/board/{board}?ok=karte-weg"))
        }
        Err(r) => r,
    }
}
