//! Seiten zu Widersprüchen zwischen Regeln: die Antwort auf „Welche Regel soll
//! gelten?“ und der Bericht für Admins (siehe [`crate::conflicts`]).
//!
//! Der Bericht liegt unter `/admin`; dort kommen nur Admins hin.

use std::sync::Arc;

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
    conflicts::{self, Choice, Question, Report},
    db::DbError,
    pages::{self, Layout},
    session::Current,
    spaces::Denied,
};

impl Choice {
    /// Beteiligte Regeln für die Anzeige, z. B. „Regel „Strom““.
    pub fn rule_names(&self) -> String {
        let names: Vec<String> = self.rules.iter().map(|r| format!("„{r}“")).collect();
        match names.len() {
            0 => String::new(),
            1 => format!("Regel {}", names.concat()),
            _ => format!("Regeln {}", names.join(", ")),
        }
    }
}

impl Question {
    /// Ziel des Antwort-Formulars.
    pub fn action(&self) -> String {
        action(self.entry)
    }
}

/// Ziel des Antwort-Formulars zu einem Eintrag.
pub fn action(entry: i64) -> String {
    format!("/eintrag/{entry}/regelwahl")
}

fn db_error(e: &DbError) -> Response {
    tracing::error!(error = %e, "Regelkonflikte: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// Antwort: ID der Dokumentart oder `keine`.
fn parse_choice(raw: &str) -> Option<Option<i64>> {
    match raw {
        "keine" => Some(None),
        t => t.parse().ok().map(Some),
    }
}

/// Antwort zu einem Eintrag.
#[derive(Debug, Deserialize)]
pub struct AnswerForm {
    csrf: String,
    #[serde(default)]
    choice: String,
    /// Von welcher Seite die Antwort kommt: `ablage`, `regeln` oder leer
    /// (Eintragsseite).
    #[serde(default)]
    back: String,
}

/// Entscheidet, welche Regel für einen Eintrag gilt (braucht „Schreiben“).
pub async fn answer(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<AnswerForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(choice) = parse_choice(&form.choice) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let res = db
        .call(move |c| {
            let space = c.query_row("SELECT space_id FROM entries WHERE id = ?1", [id], |r| {
                r.get::<_, i64>(0)
            });
            Ok(conflicts::resolve(c, uid, id, choice)?.map(|done| (done, space.unwrap_or(0))))
        })
        .await;
    match res {
        Ok(Ok((done, space))) => {
            if done {
                tracing::info!(by = %current.user.username, entry = id, "Regelkonflikt entschieden");
            }
            let ok = if done { "regel" } else { "regel-veraltet" };
            let to = match form.back.as_str() {
                "ablage" => format!("/ablage?ok={ok}"),
                "regeln" => format!("/bereiche/{space}/regeln?ok={ok}"),
                _ => format!("/eintrag/{id}?ok={ok}"),
            };
            Redirect::to(&to).into_response()
        }
        Ok(Err(Denied::NotFound)) => pages::error_page(
            &state,
            &current,
            StatusCode::NOT_FOUND,
            "Nicht gefunden",
            "Diesen Eintrag gibt es nicht, oder du hast keinen Zugriff.",
        ),
        Ok(Err(Denied::Forbidden)) => pages::error_page(
            &state,
            &current,
            StatusCode::FORBIDDEN,
            "Kein Zugriff",
            "Dafür brauchst du in diesem Bereich die Rolle „Schreiben“.",
        ),
        Err(e) => db_error(&e),
    }
}

/// Meldung nach einer Antwort (`?ok=`), für alle Seiten gleich.
pub fn notice_text(key: &str) -> Option<&'static str> {
    match key {
        "regel" => Some("Entscheidung gespeichert."),
        "regel-veraltet" => Some("Diese Frage war schon erledigt oder hat sich geändert."),
        _ => None,
    }
}

/// Daten der Seite (Name `v` wie bei den anderen Verwaltungsseiten).
#[derive(Debug)]
pub struct ReportView {
    report: Report,
    notice: Option<String>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "admin_regeln.html")]
struct ReportPage {
    layout: Layout,
    csrf: String,
    tab: &'static str,
    v: ReportView,
}

/// Meldung nach Weiterleitung.
#[derive(Debug, Deserialize)]
pub struct Notice {
    /// So viele Dateien sind erledigt.
    n: Option<usize>,
}

/// Bericht „Regelkonflikte“ der Verwaltung.
pub async fn report(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let report = match db.call(move |c| conflicts::report(c, uid)).await {
        Ok(r) => r,
        Err(e) => return db_error(&e),
    };
    let notice = q.n.map(|n| match n {
        0 => "Diese Fragen waren schon erledigt oder haben sich geändert.".to_owned(),
        1 => "1 Datei erledigt.".to_owned(),
        n => format!("{n} Dateien erledigt."),
    });
    pages::render_status(
        &ReportPage {
            layout: Layout::new(&state, None, &current),
            csrf: current.csrf.clone(),
            tab: "regeln",
            v: ReportView {
                report,
                notice,
                error: None,
            },
        },
        StatusCode::OK,
    )
}

/// Antwort für eine Gruppe.
#[derive(Debug, Deserialize)]
pub struct GroupForm {
    csrf: String,
    space: i64,
    key: String,
    #[serde(default)]
    choice: String,
}

/// Entscheidet eine Gruppe aus dem Bericht.
pub async fn answer_group(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<GroupForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(choice) = parse_choice(&form.choice) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (space, key) = (form.space, form.key);
    let res = db
        .call(move |c| conflicts::resolve_group(c, space, &key, choice))
        .await;
    match res {
        Ok(n) => {
            tracing::info!(by = %current.user.username, space, dateien = n, dokumentart = ?choice, "Regelkonflikte entschieden");
            Redirect::to(&format!("/admin/regeln?n={n}")).into_response()
        }
        Err(e) => db_error(&e),
    }
}
