//! Anmeldung, Abmeldung und die Schutzschichten davor (ASVS 6, 7, 3.5).

use std::sync::Arc;

use axum::{
    Extension, Form,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::{
    app::{AppState, ClientIp},
    bestaetigen,
    db::{Db, DbError},
    devices, live,
    pages::{self, Layout},
    password::{self, Verified},
    recent,
    session::{self, Current, Origin},
    store::Phase,
    throttle::{self, Key},
    token, users,
};

/// Pfade ohne Anmeldung, in jedem Zustand.
fn always_public(path: &str) -> bool {
    path == "/healthz" || path.starts_with("/static/")
}

/// Seite und Formular für ein eigenes Passwort.
const PASSWORD_PATH: &str = "/konto/passwort";

/// Was geht, solange noch das vom Admin gesetzte Passwort gilt.
fn allowed_before_change(path: &str) -> bool {
    matches!(path, PASSWORD_PATH | "/abmelden")
}

/// Prüft bei ändernden Anfragen, dass sie von der eigenen Seite kommen
/// (Fetch Metadata, sonst `Origin`, OWASP CSRF Prevention).
/// Ergänzt das Synchronizer-Token, ersetzt es nicht.
pub async fn same_origin_guard(req: Request, next: Next) -> Response {
    if is_safe(req.method()) || same_origin(req.headers()) {
        return next.run(req).await;
    }
    tracing::warn!(path = ?req.uri().path(), "Fremde ändernde Anfrage abgelehnt");
    (StatusCode::FORBIDDEN, "Anfrage abgelehnt").into_response()
}

fn is_safe(m: &Method) -> bool {
    matches!(*m, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn same_origin(h: &HeaderMap) -> bool {
    if let Some(site) = h.get("sec-fetch-site") {
        return site.as_bytes() == b"same-origin";
    }
    // Ältere Browser ohne Fetch Metadata: Origin muss zum Host passen.
    let (Some(origin), Some(host)) = (
        h.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
        h.get(header::HOST).and_then(|v| v.to_str().ok()),
    ) else {
        return false;
    };
    origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .is_some_and(|o| o.eq_ignore_ascii_case(host))
}

/// Kopfzeile von live.js, wenn es eine Seite von selbst neu holt.
const LIVE_HEADER: &str = "x-kb-live";

/// Strom für die Live-Aktualisierung ([`live`])?
fn is_live(path: &str) -> bool {
    path.ends_with("/live")
}

/// Was die Seite von selbst holt (auch neue Profilbilder auf einem Board), hält niemanden angemeldet: Sonst liefe eine
/// Sitzung nie ab, solange irgendwo ein Board offen steht.
fn request_origin(path: &str, headers: &HeaderMap) -> Origin {
    if is_live(path) || path.starts_with("/bild/profil/") || headers.contains_key(LIVE_HEADER) {
        Origin::Page
    } else {
        Origin::Person
    }
}

/// Öffnet jemand eine Seite? Bilder, Symbole und Anfragen aus Skripten zählen
/// nicht; ältere Browser ohne Fetch Metadata verrät `Accept`.
fn opens_page(h: &HeaderMap) -> bool {
    match h.get("sec-fetch-dest") {
        Some(dest) => dest.as_bytes() == b"document",
        None => h
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/html")),
    }
}

/// Suche, aus der ein Eintrag geöffnet wurde (siehe [`recent`]).
#[derive(Deserialize)]
struct OpenedFrom {
    suche: String,
}

/// Höchstdauer der Sitzungsprüfung in [`gate`].
const SESSION_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Leitet je nach Zustand um und verlangt im Betrieb eine gültige Sitzung.
/// Legt bei Erfolg `Current` in die Anfrage.
pub async fn gate(State(state): State<Arc<AppState>>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if always_public(path) {
        return next.run(req).await;
    }
    let get = req.method() == Method::GET;
    // Eine Suche ist ein Formular, ändert aber nichts: Ist die Sitzung abgelaufen,
    // geht es wie bei jeder Seite zur Anmeldung.
    let search = path.starts_with("/suche") || path.ends_with("/verknuepfen/suche");
    match state.store.phase() {
        Phase::Locked => {
            if path == "/entsperren" {
                return next.run(req).await;
            }
            return redirect_or(get, "/entsperren", StatusCode::SERVICE_UNAVAILABLE);
        }
        Phase::Setup => {
            if path == "/einrichtung" {
                return next.run(req).await;
            }
            return redirect_or(get, "/einrichtung", StatusCode::SERVICE_UNAVAILABLE);
        }
        Phase::Ready => {}
    }
    if matches!(path, "/anmelden" | "/einrichtung" | "/entsperren" | "/logo") {
        return next.run(req).await;
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(cookie) = session::read_cookie(req.headers()) else {
        if is_live(path) {
            return live::ended();
        }
        return redirect_or(get || search, "/anmelden", StatusCode::UNAUTHORIZED);
    };
    let life = state.config.session;
    let origin = request_origin(path, req.headers());
    // Eigenes Zeitlimit: die Prüfung liegt außerhalb des Anfrage-Zeitlimits der Routen.
    let lookup = tokio::time::timeout(
        SESSION_LOOKUP_TIMEOUT,
        db.call(move |c| session::lookup(c, &cookie, life, origin)),
    )
    .await;
    let Ok(lookup) = lookup else {
        tracing::error!("Sitzung: Prüfung dauerte zu lange");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match lookup {
        Ok(Some(current)) => {
            // Verwaltung nur für Admins; Prüfung zentral, nicht nur im Menü (ASVS 8.2).
            let admin_path = path == "/admin" || path.starts_with("/admin/");
            if admin_path && !current.user.is_admin {
                tracing::warn!(user = %current.user.username, path = ?path, "Verwaltung ohne Admin-Rechte abgelehnt");
                return pages::forbidden(&state, &current);
            }
            if current.must_change_password && !allowed_before_change(path) {
                if is_live(path) {
                    return live::ended();
                }
                return redirect_or(get, PASSWORD_PATH, StatusCode::FORBIDDEN);
            }
            if get && opens_page(req.headers()) {
                if !recent::on_the_way(path) {
                    state.recent.forget(&current.token_hash);
                } else if let Ok(Query(f)) = Query::<OpenedFrom>::try_from_uri(req.uri()) {
                    state.recent.opened_from(current.token_hash, &f.suche);
                }
            }
            req.extensions_mut().insert(current);
            next.run(req).await
        }
        Ok(None) => {
            // Das Cookie bleibt: Vielleicht hat eine andere Anfrage gerade ein neues
            // bekommen (`session::confirm`), und diese hier kam noch mit dem alten.
            if is_live(path) {
                live::ended()
            } else if !get && path == bestaetigen::PATH {
                bestaetigen::again(req.uri())
            } else {
                redirect_or(get || search, "/anmelden", StatusCode::UNAUTHORIZED)
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "Sitzung konnte nicht geprüft werden");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Lässt nur Admins durch; ohne Sitzung oder Rechte: 403.
pub async fn require_admin(req: Request, next: Next) -> Response {
    let ok = req
        .extensions()
        .get::<Current>()
        .is_some_and(|c| c.user.is_admin);
    if ok {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, "Kein Zugriff").into_response()
    }
}

fn redirect_or(get: bool, to: &str, status: StatusCode) -> Response {
    if get {
        Redirect::to(to).into_response()
    } else {
        status.into_response()
    }
}

/// Formular der Anmeldung.
#[derive(Deserialize)]
pub struct LoginForm {
    username: String,
    password: Zeroizing<String>,
}

impl std::fmt::Debug for LoginForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginForm")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// Anmeldeseite.
pub async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if state.store.phase() != Phase::Ready {
        return Redirect::to("/").into_response();
    }
    if let (Some(db), Some(cookie)) = (state.store.db(), session::read_cookie(&headers)) {
        let life = state.config.session;
        let found = db.call(move |c| session::lookup(c, &cookie, life, Origin::Person));
        if let Ok(Some(_)) = found.await {
            return Redirect::to("/").into_response();
        }
    }
    pages::login(Layout::bare(&state), "", None, StatusCode::OK)
}

const LOGIN_FAILED: &str = "Benutzername oder Passwort ist falsch.";

/// Anmeldung prüfen.
pub async fn login_submit(
    State(state): State<Arc<AppState>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let Some(db) = state.store.db() else {
        return Redirect::to("/").into_response();
    };
    let layout = Layout::bare(&state);
    let raw_name: String = form.username.chars().take(64).collect();
    let name = users::normalize_username(&raw_name);
    let device = devices::from_cookie(&headers);
    let known = match known_device(&db, device, name.clone()).await {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(error = %e, "Anmeldung: DB-Fehler");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let account = name.as_deref().unwrap_or(raw_name.trim());
    let user_key = Key::shared(format!("user:{account}"));
    let client = Key::client("ip", ip);
    let keys = match known {
        // Nur die eigenen Versuche zählen, siehe `devices`.
        Some(number) => vec![Key::own(format!("device:{number}"))],
        None => [&client[..], std::slice::from_ref(&user_key)].concat(),
    };

    let begun = match state.throttle.begin(&keys) {
        Ok(t) => t,
        Err(wait) => {
            tracing::warn!(client = %ip, "Anmeldung gebremst");
            let msg = format!(
                "Zu viele Fehlversuche. Bitte in {} erneut versuchen.",
                throttle::human(wait)
            );
            return pages::login(layout, &raw_name, Some(&msg), StatusCode::TOO_MANY_REQUESTS);
        }
    };

    let lookup_name = name.clone();
    let found = match lookup_name {
        Some(n) => db.call(move |c| users::for_login(c, &n)).await,
        None => Ok(None),
    };
    let found = match found {
        Ok(f) => f,
        Err(e) => {
            tracing::error!(error = %e, "Anmeldung: DB-Fehler");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let (user, stored) = match found {
        Some((u, p)) => (Some(u), Some(p)),
        None => (None, None),
    };
    let version = stored.as_ref().map(|p| p.version);
    // Eingaben ohne Konto nicht protokollieren: Im Namensfeld landet
    // gelegentlich das Passwort (ASVS 16.2.5).
    let logged_name = user
        .as_ref()
        .map_or("(kein solches Konto)", |u| u.username.as_str())
        .to_owned();
    let verdict = password::verify(form.password.clone(), stored.map(|p| p.hash)).await;
    let ip_text = ip.to_string();

    let (user, needs_rehash) = match (user, verdict) {
        (Some(u), Verified::Ok { needs_rehash }) => (u, needs_rehash),
        (user, _) => {
            if let Some(u) = user {
                // Nicht abwarten: sonst verriete die Antwortzeit, dass es das Konto gibt.
                let ip_text = ip_text.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    if let Err(e) = db
                        .call(move |c| users::record_attempt(c, u.id, &ip_text, false))
                        .await
                    {
                        tracing::error!(error = %e, "Fehlversuch nicht protokolliert");
                    }
                });
            }
            tracing::warn!(client = %ip, user = %logged_name, "Anmeldung fehlgeschlagen");
            return pages::login(
                layout,
                &raw_name,
                Some(LOGIN_FAILED),
                StatusCode::UNAUTHORIZED,
            );
        }
    };
    if known.is_some() {
        state.throttle.succeeded(begun, &keys, &[]);
    } else {
        state.throttle.succeeded(begun, &[user_key], &client);
    }

    let new_hash = if needs_rehash {
        password::hash(form.password.clone())
            .await
            .inspect_err(|e| tracing::error!(error = %e, "Hash-Erneuerung fehlgeschlagen"))
            .ok()
    } else {
        None
    };

    let old_cookie = session::read_cookie(&headers);
    let ua = session::clean_user_agent(&headers);
    let uid = user.id;
    let created = db
        .call(move |c| {
            let tx = c.transaction()?;
            // Die Prüfung dauert: Wurde das Konto inzwischen gesperrt oder das
            // Passwort geändert, gilt das alte nicht mehr.
            if users::password_version(&tx, uid)? != version {
                if users::get(&tx, uid)?.is_some() {
                    users::record_attempt(&tx, uid, &ip_text, false)?;
                    tx.commit()?;
                }
                return Ok(None);
            }
            if let Some(h) = &new_hash {
                users::set_password_hash(&tx, uid, h, false)?;
            }
            // Alte Sitzung dieses Browsers verwerfen (Session Fixation, ASVS 7.2.4).
            if let Some(raw) = old_cookie.as_deref().and_then(token::unhex32) {
                session::delete(&tx, &token::sha256(&raw))?;
            }
            users::record_attempt(&tx, uid, &ip_text, true)?;
            let tok = session::create(&tx, uid, &ip_text, &ua)?;
            let device = devices::remember(&tx, uid, device.as_ref())?;
            tx.commit()?;
            Ok(Some((tok, device)))
        })
        .await;
    match created {
        Ok(None) => {
            tracing::warn!(client = %ip, user = %logged_name, "Anmeldung fehlgeschlagen");
            pages::login(
                layout,
                &raw_name,
                Some(LOGIN_FAILED),
                StatusCode::UNAUTHORIZED,
            )
        }
        Ok(Some((tok, device))) => {
            tracing::info!(client = %ip, user = %user.username, "Anmeldung erfolgreich");
            let res = with_session_cookie(Redirect::to("/").into_response(), &tok, &state);
            with_device_cookie(res, &device)
        }
        Err(e) => {
            tracing::error!(error = %e, "Sitzung konnte nicht angelegt werden");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Nummer des Geräts aus dem Cookie, wenn sich `name` dort schon einmal
/// angemeldet hat.
async fn known_device(
    db: &Db,
    device: Option<[u8; 32]>,
    name: Option<String>,
) -> Result<Option<i64>, DbError> {
    let (Some(device), Some(name)) = (device, name) else {
        return Ok(None);
    };
    db.call(move |c| devices::find(c, &device, &name)).await
}

/// Merkt sich im Browser, dass er bekannt ist ([`devices`]).
pub fn with_device_cookie(mut res: Response, token: &str) -> Response {
    if let Some(v) = devices::cookie(token) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res
}

/// Setzt das Sitzungs-Cookie auf eine Antwort.
pub fn with_session_cookie(mut res: Response, token: &str, state: &AppState) -> Response {
    if let Some(v) = session::set_cookie(session::COOKIE, token, state.config.session.absolute) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res
}

/// Formular mit nur dem CSRF-Token.
#[derive(Debug, Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

impl CsrfForm {
    /// Passt das Token zur Sitzung?
    pub fn matches(&self, current: &Current) -> bool {
        current.csrf_ok(&self.csrf)
    }
}

/// Abmelden: Sitzung serverseitig löschen (ASVS 7.4.1).
pub async fn logout(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<CsrfForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    if let Some(db) = state.store.db() {
        let h = current.token_hash;
        if let Err(e) = db.call(move |c| session::delete(c, &h)).await {
            tracing::error!(error = %e, "Abmelden fehlgeschlagen");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    state.recent.forget(&current.token_hash);
    tracing::info!(user = %current.user.username, "Abgemeldet");
    let mut res = Redirect::to("/anmelden").into_response();
    if let Some(v) = session::clear_cookie(session::COOKIE) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res.headers_mut().insert(
        header::HeaderName::from_static("clear-site-data"),
        HeaderValue::from_static("\"cache\""),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pages_count_as_opened() {
        let h = |name, value| {
            let mut h = HeaderMap::new();
            h.insert(name, HeaderValue::from_static(value));
            h
        };
        assert!(opens_page(&h("sec-fetch-dest", "document")));
        assert!(opens_page(&h("accept", "text/html,*/*")));
        // /favicon.ico, Vorschaubilder, Hochladen im Hintergrund.
        assert!(!opens_page(&h("sec-fetch-dest", "image")));
        assert!(!opens_page(&h("sec-fetch-dest", "empty")));
        assert!(!opens_page(&h("accept", "*/*")));
    }

    fn h(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(*k, HeaderValue::from_static(v));
        }
        m
    }

    #[test]
    fn only_password_and_logout_before_change() {
        for p in ["/konto/passwort", "/abmelden"] {
            assert!(allowed_before_change(p), "{p}");
        }
        for p in [
            "/",
            "/konto",
            "/konto/passwort/",
            "/konto/name",
            "/admin",
            "/eintrag/1/datei",
        ] {
            assert!(!allowed_before_change(p), "{p}");
        }
    }

    #[test]
    fn origin_rules() {
        assert!(same_origin(&h(&[("sec-fetch-site", "same-origin")])));
        assert!(!same_origin(&h(&[("sec-fetch-site", "cross-site")])));
        assert!(!same_origin(&h(&[("sec-fetch-site", "same-site")])));
        assert!(!same_origin(&h(&[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://kb.local"),
            ("host", "kb.local")
        ])));
        assert!(same_origin(&h(&[
            ("origin", "https://kb.local:8080"),
            ("host", "kb.local:8080")
        ])));
        assert!(!same_origin(&h(&[
            ("origin", "https://evil.example"),
            ("host", "kb.local")
        ])));
        assert!(!same_origin(&h(&[
            ("origin", "null"),
            ("host", "kb.local")
        ])));
        assert!(!same_origin(&h(&[("host", "kb.local")])));
    }
}
