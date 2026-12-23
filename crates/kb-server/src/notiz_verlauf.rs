//! Seiten für Versionen von Notizen: Verlauf, Unterschied, Zurücksetzen,
//! einzelne Versionen löschen. Ansehen darf, wer die Notiz lesen darf;
//! zurücksetzen und löschen, wer schreiben darf.

use std::{sync::Arc, time::Duration};

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    diff::{self, Diff},
    markdown,
    notes::{self, Content, Saved, VersionInfo},
    notiz::{DeleteForm, Notice, db_error, denied, layout, load, store},
    pages::{self, Layout},
    session::Current,
    slots::Slots,
    spaces::{Denied, Role},
    token,
};

/// Gleichzeitige Vergleiche insgesamt und je Konto.
static SLOTS: Slots = Slots::new(4, 2);
/// So lange wartet ein Vergleich auf einen freien Platz.
const WAIT: Duration = Duration::from_secs(10);

/// Unterschied zweier Versionen (Vorlage `diff.html`).
#[derive(Debug)]
pub struct Compared {
    /// Text.
    pub diff: Diff,
    /// Alter und neuer Titel, wenn verschieden.
    pub title: Option<(String, String)>,
}

/// Vergleicht zwei Fassungen; `Err` ist die fertige Antwort.
pub async fn compare(
    state: &AppState,
    current: &Current,
    old: Content,
    new: Content,
) -> Result<Compared, Response> {
    let Some(slot) = SLOTS.take(current.user.id, WAIT).await else {
        return Err(pages::error_page(
            state,
            current,
            StatusCode::TOO_MANY_REQUESTS,
            "Bitte kurz warten",
            "Gerade laufen zu viele Vergleiche. Versuche es gleich noch einmal.",
        ));
    };
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        Compared {
            diff: diff::lines(&old.body, &new.body),
            title: (old.title != new.title).then_some((old.title, new.title)),
        }
    })
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "Vergleich abgebrochen");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
}

/// Version für die Vorlagen.
#[derive(Debug)]
struct VersionRow {
    number: i64,
    title: String,
    author: String,
    when: String,
    restored_from: Option<i64>,
}

/// Anzeigename oder Ersatz für gelöschte und unbekannte Konten.
pub fn author_label(name: Option<String>) -> String {
    name.unwrap_or_else(|| "unbekannt".to_owned())
}

impl From<VersionInfo> for VersionRow {
    fn from(v: VersionInfo) -> Self {
        Self {
            number: v.number,
            title: v.title,
            author: author_label(v.author),
            when: token::format_utc(v.saved_at),
            restored_from: v.restored_from,
        }
    }
}

#[derive(Template)]
#[template(path = "notiz_verlauf.html")]
struct HistoryPage {
    layout: Layout,
    id: i64,
    title: String,
    current: i64,
    versions: Vec<VersionRow>,
    max: i64,
    notice: Option<&'static str>,
}

#[derive(Template)]
#[template(path = "notiz_version.html")]
struct VersionPage {
    layout: Layout,
    csrf: String,
    id: i64,
    v: VersionRow,
    /// Nummer der aktuellen Version.
    current: i64,
    with_current: bool,
    /// Nächstältere gespeicherte Version; dazwischen können gelöschte liegen.
    before: Option<i64>,
    /// `None`: Es gibt keine Version davor (mehr).
    compared: Option<Compared>,
    html: String,
    can_write: bool,
    error: Option<&'static str>,
}

/// Verlauf einer Notiz.
pub async fn history(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<Notice>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let res = db
        .call(move |c| {
            Ok(match notes::get(c, uid, id, Role::Read)? {
                Ok(n) => Ok((n, notes::history(c, id)?)),
                Err(d) => Err(d),
            })
        })
        .await;
    let (note, versions) = match res {
        Ok(Ok(v)) => v,
        Ok(Err(d)) => return denied(&state, &current, d),
        Err(e) => return db_error(&e),
    };
    pages::render_status(
        &HistoryPage {
            layout: layout(&state, &current),
            id,
            title: note.entry.title,
            current: note.version,
            versions: versions.into_iter().map(Into::into).collect(),
            max: notes::MAX_VERSIONS,
            notice: (q.ok.as_deref() == Some("geloescht")).then_some("Version endgültig gelöscht."),
        },
        StatusCode::OK,
    )
}

/// `?mit=aktuell`: mit der aktuellen statt der vorigen Version vergleichen.
#[derive(Debug, Deserialize)]
pub struct Against {
    mit: Option<String>,
}

fn no_version(state: &AppState, current: &Current) -> Response {
    pages::error_page(
        state,
        current,
        StatusCode::NOT_FOUND,
        "Nicht gefunden",
        "Diese Version gibt es nicht oder nicht mehr.",
    )
}

async fn show(
    state: &AppState,
    current: &Current,
    id: i64,
    number: i64,
    with_current: bool,
    error: Option<(StatusCode, &'static str)>,
) -> Response {
    let (note, space) = match load(state, current, id, Role::Read).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let res = db
        .call(move |c| {
            // Neueste zuerst: Nach der gesuchten kommt die nächstältere.
            let mut versions = notes::history(c, id)?
                .into_iter()
                .skip_while(|v| v.number != number);
            let info = versions.next();
            let previous = versions.next().map(|v| v.number);
            let content = notes::version(c, id, number)?;
            let before = match previous {
                Some(n) if !with_current => notes::version(c, id, n)?,
                _ => None,
            };
            Ok((info.zip(content), previous, before))
        })
        .await;
    let (found, previous, before) = match res {
        Ok(v) => v,
        Err(e) => return db_error(&e),
    };
    let Some((info, content)) = found else {
        return no_version(state, current);
    };
    let html = markdown::render(&content.body);
    let pair = if with_current {
        let now = Content {
            title: note.entry.title,
            body: note.body,
        };
        Some((content, now))
    } else {
        before.map(|b| (b, content))
    };
    let compared = match pair {
        Some((old, new)) => match compare(state, current, old, new).await {
            Ok(c) => Some(c),
            Err(r) => return r,
        },
        None => None,
    };
    pages::render_status(
        &VersionPage {
            layout: layout(state, current),
            csrf: current.csrf.clone(),
            id,
            v: info.into(),
            current: note.version,
            with_current,
            before: previous,
            compared,
            html,
            can_write: space.role >= Role::Write,
            error: error.map(|(_, m)| m),
        },
        error.map_or(StatusCode::OK, |(s, _)| s),
    )
}

/// Eine Version ansehen.
pub async fn version(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path((id, number)): Path<(i64, i64)>,
    Query(q): Query<Against>,
) -> Response {
    let with_current = q.mit.as_deref() == Some("aktuell");
    show(&state, &current, id, number, with_current, None).await
}

/// Formular: Zurücksetzen.
#[derive(Debug, Deserialize)]
pub struct RestoreForm {
    csrf: String,
    /// Aktuelle Version, als die Seite geladen wurde.
    stand: i64,
}

/// Notiz auf eine Version zurücksetzen.
pub async fn restore(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path((id, number)): Path<(i64, i64)>,
    Form(form): Form<RestoreForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    // Erst das Recht, damit eine fehlende Version nicht wie fehlender Zugriff aussieht.
    if let Err(r) = load(&state, &current, id, Role::Write).await {
        return r;
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (uid, base) = (current.user.id, form.stand);
    // Eine Version ändert sich nie mehr, ihre Größe darf vorab gelesen werden.
    let size = match db.call(move |c| notes::version(c, id, number)).await {
        Ok(Some(old)) => old.body.len(),
        Ok(None) => return no_version(&state, &current),
        Err(e) => return db_error(&e),
    };
    let stored = store(&db, uid, size, 0, move |c| {
        notes::restore(c, uid, id, base, number)
    });
    match stored.await {
        Ok(Ok(Ok(Saved::Done))) => {
            Redirect::to(&format!("/notiz/{id}?ok=zurueckgesetzt")).into_response()
        }
        Ok(Ok(Ok(Saved::Unchanged))) => {
            Redirect::to(&format!("/notiz/{id}?ok=unveraendert")).into_response()
        }
        Ok(Ok(Ok(Saved::Conflict))) => {
            show(
                &state,
                &current,
                id,
                number,
                true,
                Some((
                    StatusCode::CONFLICT,
                    "Die Notiz wurde inzwischen geändert. Hier steht der Unterschied zum neuen \
                     Stand; setze erneut zurück, wenn du das weiterhin willst.",
                )),
            )
            .await
        }
        Ok(Ok(Err(Denied::NotFound))) => no_version(&state, &current),
        Ok(Ok(Err(d))) => denied(&state, &current, d),
        Ok(Err(full)) => {
            let error = (StatusCode::UNPROCESSABLE_ENTITY, full);
            show(&state, &current, id, number, true, Some(error)).await
        }
        Err(e) => db_error(&e),
    }
}

/// Eine alte Version endgültig löschen, mit Bestätigung.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path((id, number)): Path<(i64, i64)>,
    Form(form): Form<DeleteForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    if let Err(r) = load(&state, &current, id, Role::Write).await {
        return r;
    }
    if form.confirm.as_deref() != Some("ja") {
        let error = (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Bitte das Löschen mit dem Häkchen bestätigen.",
        );
        return show(&state, &current, id, number, false, Some(error)).await;
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db
        .call(move |c| notes::delete_version(c, uid, id, number))
        .await
    {
        Ok(Ok(true)) => {
            tracing::info!(note = id, version = number, by = %current.user.username, "Notiz-Version gelöscht");
            Redirect::to(&format!("/notiz/{id}/verlauf?ok=geloescht")).into_response()
        }
        Ok(Ok(false)) => {
            let error = (
                StatusCode::CONFLICT,
                "Die aktuelle Version lässt sich nicht löschen. Speichere zuerst eine neue \
                 Fassung oder lösche die ganze Notiz.",
            );
            show(&state, &current, id, number, false, Some(error)).await
        }
        Ok(Err(Denied::NotFound)) => no_version(&state, &current),
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}
