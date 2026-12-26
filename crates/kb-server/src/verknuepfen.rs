//! Karten mit Notizen und Dateien verknüpfen: Suche nach dem Ziel, setzen und
//! lösen. Die Rechte prüft [`crate::links`].

use std::sync::Arc;

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    boardseite::{Cost, change, db_error, done, refused},
    cards,
    eintrag::space_label,
    entries::Kind,
    links::{self, Target},
    notiz,
    pages::{self, Layout},
    search::{self, Filter},
    session::Current,
    spaces::Role,
    suche, token,
};

/// Verknüpfte Notiz oder Datei für die Vorlage.
#[derive(Debug)]
pub struct TargetView {
    pub id: i64,
    pub href: String,
    pub kind: &'static str,
    pub title: String,
    pub space: String,
}

impl From<Target> for TargetView {
    fn from(t: Target) -> Self {
        let (path, kind) = if t.note {
            ("notiz", "Notiz")
        } else {
            ("eintrag", "Datei")
        };
        Self {
            id: t.id,
            href: format!("/{path}/{}", t.id),
            kind,
            title: t.title,
            space: space_label(t.private, &t.space_name),
        }
    }
}

/// Gefundene Notiz oder Datei.
#[derive(Debug)]
struct Offer {
    target: TargetView,
    when: String,
}

#[derive(Template)]
#[template(path = "verknuepfen.html")]
struct LinkPage {
    layout: Layout,
    csrf: String,
    id: i64,
    title: String,
    q: String,
    offers: Vec<Offer>,
    /// Es gibt mehr, als hier stehen.
    more: bool,
    error: Option<&'static str>,
}

/// Formular der Suche.
#[derive(Deserialize)]
pub struct LinkSearch {
    csrf: String,
    #[serde(default)]
    q: String,
}

/// Nimmt eine Suche an. Das Suchwort bleibt aus der Adresse heraus
/// (siehe [`crate::recent`]).
pub async fn search(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<LinkSearch>,
) -> Response {
    if !current.csrf_ok(&f.csrf) {
        return pages::csrf_failed(&state);
    }
    let q = f.q.trim();
    if q.is_empty() {
        return Redirect::to(&format!("/karte/{id}/verknuepfen")).into_response();
    }
    // Ein Zeichen mehr, damit die Prüfung „zu lang“ noch erkennt.
    let q = q.chars().take(search::MAX_QUERY + 1).collect();
    state.recent.set_link(current.token_hash, id, q);
    Redirect::to(&format!("/karte/{id}/verknuepfen/suche")).into_response()
}

/// Zeigt die Treffer der letzten Suche zu dieser Karte.
pub async fn hits(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
) -> Response {
    match state.recent.link(current.token_hash, id) {
        Some(q) => show(&state, &current, id, &q).await,
        None => Redirect::to(&format!("/karte/{id}/verknuepfen")).into_response(),
    }
}

/// Bietet die zuletzt geänderten Notizen und Dateien an.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
) -> Response {
    show(&state, &current, id, "").await
}

/// Sucht, womit sich die Karte verknüpfen lässt.
async fn show(state: &AppState, current: &Current, id: i64, raw: &str) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let (words, error) = match search::parse(raw) {
        Ok(w) => (Some(w), None),
        Err(e) => (None, Some(e.message())),
    };
    let Some(slot) = suche::slot(uid).await else {
        return suche::busy(state, current);
    };
    let loaded = db
        .call(move |c| {
            // Wandert mit, damit der Platz bis zum Ende der Arbeit belegt bleibt.
            let _slot = slot;
            let card = match cards::get(c, uid, id, Role::Write)? {
                Ok(k) => k,
                Err(d) => return Ok(Err(d)),
            };
            let filter = Filter {
                linkable_to: Some(id),
                ..Filter::default()
            };
            let found = match words {
                Some(w) => search::run(c, uid, &w, &filter, 0)?,
                None => search::Found::default(),
            };
            Ok(Ok((card.entry.title, found)))
        })
        .await;
    let (title, found) = match loaded {
        Ok(Ok(v)) => v,
        Ok(Err(d)) => return refused(state, current, d.into(), false),
        Err(e) => return db_error(&e),
    };
    let offers = found
        .hits
        .into_iter()
        .map(|h| Offer {
            when: token::format_utc(h.updated_at),
            target: TargetView::from(Target {
                id: h.id,
                note: h.kind == Kind::Note,
                title: h.title,
                space_name: h.space_name,
                private: h.private,
            }),
        })
        .collect();
    pages::render_status(
        &LinkPage {
            layout: notiz::layout(state, current),
            csrf: current.csrf.clone(),
            id,
            title,
            // Überlanges nicht zurückspiegeln.
            q: raw.chars().take(search::MAX_QUERY).collect(),
            offers,
            more: found.more,
            error,
        },
        if error.is_some() {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::OK
        },
    )
}

/// Formular: verknüpfen oder lösen.
#[derive(Debug, Deserialize)]
pub struct LinkForm {
    csrf: String,
    /// Notiz oder Datei.
    entry: i64,
    /// `ja` oder `nein`.
    on: String,
}

/// Verknüpfung setzen oder lösen.
pub async fn set(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(f): Form<LinkForm>,
) -> Response {
    let on = f.on == "ja";
    let res = change(
        &state,
        &current,
        &f.csrf,
        false,
        Cost::default(),
        move |c, uid| links::set(c, uid, id, f.entry, on),
    );
    match res.await {
        Ok(()) => done(false, &format!("/karte/{id}#verknuepft")),
        Err(r) => r,
    }
}
