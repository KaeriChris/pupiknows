//! Verwaltung der Ablage: Grundstruktur und Dokumentarten, nur für Admins.
//!
//! Der Pfad liegt unter `/admin`; `auth::gate` lässt dort nur Admins durch.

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
    db::DbError,
    folders::{self, DocType, Refusal},
    pages::{self, Layout},
    session::Current,
};

/// Daten der Seite (Name `v` wie bei den anderen Verwaltungsseiten).
#[derive(Debug, Default)]
pub struct AblageView {
    /// Gewählte Grundstruktur.
    pub structure: &'static str,
    /// Dokumentarten.
    pub types: Vec<DocType>,
    /// Erfolgsmeldung.
    pub notice: Option<&'static str>,
    /// Fehlermeldung.
    pub error: Option<String>,
}

#[derive(Template)]
#[template(path = "admin_ablage.html")]
struct AdminAblagePage {
    layout: Layout,
    v: AblageView,
    csrf: String,
    tab: &'static str,
    structures: &'static [(&'static str, &'static str, &'static [folders::Level])],
}

/// Meldung nach Weiterleitung.
#[derive(Debug, Deserialize)]
pub struct Notice {
    #[serde(default)]
    ok: String,
}

fn notice_text(key: &str) -> Option<&'static str> {
    Some(match key {
        "struktur" => {
            "Grundstruktur gespeichert. Sie gilt für alles, was ab jetzt eingeordnet wird."
        }
        "angelegt" => "Dokumentart angelegt.",
        "umbenannt" => "Dokumentart umbenannt.",
        "geloescht" => "Dokumentart gelöscht.",
        _ => return None,
    })
}

fn internal(e: &DbError) -> Response {
    tracing::error!(error = %e, "Verwaltung Ablage: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

async fn show(
    state: &AppState,
    current: &Current,
    notice: Option<&'static str>,
    error: Option<String>,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let loaded = db
        .call(|c| Ok((folders::structure_key(c)?, folders::doc_types(c)?)))
        .await;
    let (structure, types) = match loaded {
        Ok(v) => v,
        Err(e) => return internal(&e),
    };
    pages::render_status(
        &AdminAblagePage {
            layout: Layout::new(state, None, current),
            v: AblageView {
                structure,
                types,
                notice,
                error,
            },
            csrf: current.csrf.clone(),
            tab: "ablage",
            structures: &folders::STRUCTURES,
        },
        status,
    )
}

/// Seite „Ablage“ der Verwaltung.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    show(&state, &current, notice_text(&q.ok), None, StatusCode::OK).await
}

/// Formular Grundstruktur.
#[derive(Debug, Deserialize)]
pub struct StructureForm {
    csrf: String,
    #[serde(default)]
    structure: String,
}

/// Speichert die Grundstruktur.
pub async fn save_structure(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<StructureForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let key = form.structure.clone();
    match db.call(move |c| folders::set_structure(c, &key)).await {
        Ok(true) => {
            tracing::info!(by = %current.user.username, structure = %form.structure, "Grundstruktur gespeichert");
            Redirect::to("/admin/ablage?ok=struktur").into_response()
        }
        Ok(false) => {
            show(
                &state,
                &current,
                None,
                Some("Diese Grundstruktur gibt es nicht.".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
        Err(e) => internal(&e),
    }
}

/// Formular Dokumentart.
#[derive(Debug, Deserialize)]
pub struct TypeForm {
    csrf: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    action: String,
}

async fn refused(state: &AppState, current: &Current, r: Refusal) -> Response {
    show(
        state,
        current,
        None,
        Some(r.message().into()),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await
}

/// Legt eine Dokumentart an.
pub async fn add_type(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<TypeForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let name = form.name.clone();
    match db.call(move |c| folders::add_doc_type(c, &name)).await {
        Ok(Ok(id)) => {
            tracing::info!(by = %current.user.username, id, "Dokumentart angelegt");
            Redirect::to("/admin/ablage?ok=angelegt").into_response()
        }
        Ok(Err(r)) => refused(&state, &current, r).await,
        Err(e) => internal(&e),
    }
}

/// Benennt eine Dokumentart um oder löscht sie (`action`).
pub async fn change_type(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<TypeForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (result, ok) = match form.action.as_str() {
        "umbenennen" => {
            let name = form.name.clone();
            (
                db.call(move |c| folders::rename_doc_type(c, id, &name))
                    .await,
                "umbenannt",
            )
        }
        "loeschen" => (
            db.call(move |c| folders::delete_doc_type(c, id)).await,
            "geloescht",
        ),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match result {
        Ok(Ok(true)) => {
            tracing::info!(by = %current.user.username, id, what = ok, "Dokumentart geändert");
            Redirect::to(&format!("/admin/ablage?ok={ok}")).into_response()
        }
        Ok(Ok(false)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(r)) => refused(&state, &current, r).await,
        Err(e) => internal(&e),
    }
}
