//! Formulare für Tags: Tags am Eintrag ändern. Die Übersicht steht auf der
//! Suchseite (suche.rs).

use std::sync::Arc;

use axum::{
    Extension, Form,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    db::DbError,
    entries::{self, Kind},
    pages,
    session::Current,
    spaces::{Denied, Role},
    tags::{self, Change},
};

fn db_error(e: &DbError) -> Response {
    tracing::error!(error = %e, "Tags: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn denied(state: &AppState, current: &Current, d: Denied) -> Response {
    match d {
        Denied::NotFound => pages::error_page(
            state,
            current,
            StatusCode::NOT_FOUND,
            "Nicht gefunden",
            "Diesen Eintrag gibt es nicht, oder du hast keinen Zugriff.",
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

/// Seite eines Eintrags nach einer Tag-Änderung.
fn back(kind: Kind, id: i64) -> Response {
    let path = match kind {
        Kind::Note => "notiz",
        Kind::Card => "karte",
        Kind::File | Kind::Mail => "eintrag",
    };
    Redirect::to(&format!("/{path}/{id}?ok=tags")).into_response()
}

/// Formular: Tags hinzufügen.
#[derive(Debug, Deserialize)]
pub struct AddForm {
    csrf: String,
    tags: String,
}

/// Tags an einen Eintrag hängen.
pub async fn add(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<AddForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(list) = tags::parse_list(&form.tags) else {
        return pages::error_page(
            &state,
            &current,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Tags nicht gespeichert",
            "Tags: höchstens 30, je bis 50 Zeichen, durch Kommas getrennt, ohne Steuerzeichen.",
        );
    };
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let res = db
        .call(move |c| {
            let changed = tags::add(c, uid, id, &list)?;
            let kind = entries::get(c, uid, id, Role::Read)?.map(|e| e.kind);
            Ok(changed.and_then(|ch| kind.map(|k| (ch, k))))
        })
        .await;
    match res {
        Ok(Ok((Change::Done, kind))) => back(kind, id),
        Ok(Ok((Change::TooMany, _))) => pages::error_page(
            &state,
            &current,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Tags nicht gespeichert",
            "Ein Eintrag hat höchstens 30 Tags.",
        ),
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}

/// Formular: einen Tag entfernen.
#[derive(Debug, Deserialize)]
pub struct RemoveForm {
    csrf: String,
    tag: String,
}

/// Einen Tag von einem Eintrag entfernen.
pub async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<RemoveForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let tag = form.tag;
    let res = db
        .call(move |c| {
            let removed = tags::remove(c, uid, id, &tag)?;
            let kind = entries::get(c, uid, id, Role::Read)?.map(|e| e.kind);
            Ok(removed.and(kind))
        })
        .await;
    match res {
        Ok(Ok(kind)) => back(kind, id),
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}
