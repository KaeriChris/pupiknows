//! Erneute Passwortabfrage vor der Verwaltung (ASVS 7.5).
//!
//! Wer an einem offenen Browser oder an ein Sitzungs-Cookie kommt, soll damit nicht
//! gleich Konten und Einstellungen ändern können. Die Verwaltung öffnet deshalb nur,
//! wenn das Passwort in dieser Sitzung vor Kurzem eingegeben wurde; die Anmeldung
//! zählt mit.

use std::sync::Arc;

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Query, Request, State},
    http::{Method, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::{
    app::AppState,
    auth,
    pages::{self, Layout},
    password::{self, Verified},
    session::{self, Current},
    throttle::{self, Key},
    token, users,
};

/// Seite und Formular.
pub const PATH: &str = "/bestaetigen";
/// So lange nach der Passworteingabe öffnen sich Seiten der Verwaltung (Sekunden).
const PAGES: i64 = 15 * 60;
/// So lange nimmt sie Formulare an. Länger, damit eine gerade noch geöffnete Seite
/// sich auch ausfüllen und absenden lässt.
const FORMS: i64 = 30 * 60;

/// Seiten der Verwaltung, zu denen es danach weitergeht.
const TABS: [&str; 6] = [
    "benutzer",
    "bereiche",
    "ablage",
    "regeln",
    "backup",
    "einstellungen",
];

/// Seite der Verwaltung zu einem Pfad oder Formularwert. Nur Werte aus [`TABS`]
/// kommen zurück, die Weiterleitung führt also nie nach draußen.
fn tab(raw: &str) -> &'static str {
    match raw {
        // Formulare auf der Seite „Einstellungen“ mit eigenem Pfad.
        "speicher" | "logo" | "logo-entfernen" => "einstellungen",
        _ => TABS.into_iter().find(|t| *t == raw).unwrap_or(TABS[0]),
    }
}

/// Lässt nur durch, wer das Passwort vor Kurzem eingegeben hat.
pub async fn require(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let Some(current) = req.extensions().get::<Current>().cloned() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let reads = matches!(*req.method(), Method::GET | Method::HEAD);
    if current.confirmed_within(if reads { PAGES } else { FORMS }) {
        return next.run(req).await;
    }
    let to = tab(req.uri().path().split('/').nth(2).unwrap_or_default());
    if reads {
        return Redirect::to(&format!("{PATH}?weiter={to}")).into_response();
    }
    let msg = "Die letzte Passworteingabe ist zu lange her, deshalb wurde nichts geändert. Bitte \
               bestätigen und das Formular danach noch einmal absenden.";
    show(&state, &current, to, Some(msg), StatusCode::FORBIDDEN)
}

#[derive(Template)]
#[template(path = "bestaetigen.html")]
struct ConfirmPage<'a> {
    layout: Layout,
    username: &'a str,
    csrf: &'a str,
    to: &'static str,
    error: Option<&'a str>,
}

fn show(
    state: &AppState,
    current: &Current,
    to: &'static str,
    error: Option<&str>,
    status: StatusCode,
) -> Response {
    let page = ConfirmPage {
        layout: Layout::new(state, None, current),
        username: &current.user.username,
        csrf: &current.csrf,
        to,
        error,
    };
    pages::render_status(&page, status)
}

/// Wohin es danach geht.
#[derive(Debug, Deserialize)]
pub struct Target {
    #[serde(default)]
    weiter: String,
}

/// Noch einmal zur Seite. Für Formulare, die nach einem Doppelklick mit dem alten
/// Token ankommen: Im Browser liegt dann schon das neue, und [`page`] leitet
/// weiter. Ist die Sitzung wirklich zu Ende, geht es von dort zur Anmeldung.
pub fn again(uri: &Uri) -> Response {
    let to = Query::<Target>::try_from_uri(uri).map_or(TABS[0], |q| tab(&q.weiter));
    Redirect::to(&format!("{PATH}?weiter={to}")).into_response()
}

/// Seite „Passwort bestätigen“.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Target>,
) -> Response {
    let to = tab(&q.weiter);
    if current.confirmed_within(PAGES) {
        return Redirect::to(&format!("/admin/{to}")).into_response();
    }
    show(&state, &current, to, None, StatusCode::OK)
}

/// Formular „Passwort bestätigen“.
#[derive(Deserialize)]
pub struct ConfirmForm {
    csrf: String,
    password: Zeroizing<String>,
}

impl std::fmt::Debug for ConfirmForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConfirmForm(***)")
    }
}

/// Prüft das Passwort und gibt die Verwaltung frei.
pub async fn submit(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    uri: Uri,
    Query(q): Query<Target>,
    Form(form): Form<ConfirmForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let to = tab(&q.weiter);
    // Je Sitzung: Wer eine fremde benutzt, sperrt damit niemanden sonst aus.
    let key = [Key::own(format!(
        "confirm:{}",
        token::hex(&current.token_hash)
    ))];
    let begun = match state.throttle.begin(&key) {
        Ok(t) => t,
        Err(wait) => {
            let msg = format!(
                "Zu viele Fehlversuche. Bitte in {} erneut versuchen.",
                throttle::human(wait)
            );
            let status = StatusCode::TOO_MANY_REQUESTS;
            return show(&state, &current, to, Some(&msg), status);
        }
    };
    let uid = current.user.id;
    let stored = match db.call(move |c| users::stored_password(c, uid)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "Passwort bestätigen: DB-Fehler");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let version = stored.as_ref().map(|p| p.version);
    if !matches!(
        password::verify(form.password, stored.map(|p| p.hash)).await,
        Verified::Ok { .. }
    ) {
        tracing::warn!(user = %current.user.username, "Passwort bestätigen: falsches Passwort");
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        return show(
            &state,
            &current,
            to,
            Some("Das Passwort ist falsch."),
            status,
        );
    }
    state.throttle.succeeded(begun, &key, &[]);
    let hash = current.token_hash;
    let renewed = db
        .call(move |c| {
            let tx = c.transaction()?;
            // Inzwischen geändert oder gesperrt: Dann gilt das eben geprüfte nicht mehr.
            if users::password_version(&tx, uid)? != version {
                return Ok(None);
            }
            let tok = session::confirm(&tx, &hash)?;
            tx.commit()?;
            Ok(tok)
        })
        .await;
    match renewed {
        Ok(Some(tok)) => {
            tracing::info!(user = %current.user.username, "Passwort bestätigt");
            let res = Redirect::to(&format!("/admin/{to}")).into_response();
            auth::with_session_cookie(res, &tok, &state)
        }
        Ok(None) => again(&uri),
        Err(e) => {
            tracing::error!(error = %e, "Passwort bestätigen: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_stay_inside() {
        assert_eq!(tab("backup"), "backup");
        assert_eq!(tab("logo"), "einstellungen");
        for odd in ["", "//evil.example", "https://evil.example", "../konto"] {
            assert_eq!(tab(odd), "benutzer", "{odd}");
        }
    }
}
