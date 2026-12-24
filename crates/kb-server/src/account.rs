//! Eigenes Konto: Passwort ändern, Sitzungen und Anmeldeprotokoll (ASVS 6.2.2, 7.5).

use std::sync::Arc;

use axum::{
    Extension, Form,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::{
    app::{AppState, ClientIp},
    auth,
    db::{Db, DbError},
    devices,
    eintrag::human_size,
    extract::ImageShape,
    images,
    pages::{self, Layout},
    password::{self, Verified},
    quota,
    session::{self, Current},
    throttle::{self, Key},
    upload, users,
};

/// Daten der Kontoseite.
#[derive(Debug, Default)]
pub struct AccountView {
    /// Anmeldename.
    pub username: String,
    /// Anzeigename.
    pub display_name: String,
    /// Administrator.
    pub is_admin: bool,
    /// Konto-ID (für die Profilbild-URL).
    pub user_id: i64,
    /// Version des Profilbilds.
    pub avatar_version: Option<i64>,
    /// Offene Sitzungen.
    pub sessions: Vec<session::Info>,
    /// Letzte Anmeldeversuche.
    pub attempts: Vec<users::Attempt>,
    /// Belegter Speicher.
    pub used: String,
    /// Höchstens so viel.
    pub max: String,
    /// Angelegte Einträge.
    pub entries: u64,
    /// Höchstens so viele.
    pub max_entries: u64,
    /// Erfolgsmeldung.
    pub notice: Option<&'static str>,
    /// Fehlermeldung.
    pub error: Option<String>,
}

async fn load(state: &AppState, db: &Db, current: &Current) -> Result<AccountView, DbError> {
    let uid = current.user.id;
    let hash = current.token_hash;
    let life = state.config.session;
    let quota = db.quota();
    let (sessions, attempts, usage) = db
        .call(move |c| {
            Ok((
                session::list(c, uid, &hash, life)?,
                users::recent_attempts(c, uid, 20)?,
                quota::usage(c, uid)?,
            ))
        })
        .await?;
    Ok(AccountView {
        username: current.user.username.clone(),
        display_name: current.user.display_name.clone(),
        is_admin: current.user.is_admin,
        user_id: uid,
        avatar_version: current.user.avatar_version,
        sessions,
        attempts,
        used: human_size(usage.bytes),
        max: human_size(quota.bytes),
        entries: usage.entries,
        max_entries: quota.entries,
        notice: None,
        error: None,
    })
}

async fn show(
    state: &AppState,
    current: &Current,
    notice: Option<&'static str>,
    error: Option<String>,
    status: StatusCode,
) -> Response {
    if current.must_change_password {
        return pages::first_password(state, current, error.as_deref(), status);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match load(state, &db, current).await {
        Ok(mut v) => {
            v.notice = notice;
            v.error = error;
            pages::account(Layout::new(state, None, current), v, status)
        }
        Err(e) => {
            tracing::error!(error = %e, "Kontoseite: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Query-Parameter für Meldungen nach Weiterleitung.
#[derive(Debug, Deserialize)]
pub struct Notice {
    #[serde(default)]
    ok: String,
}

/// Kontoseite.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    axum::extract::Query(q): axum::extract::Query<Notice>,
) -> Response {
    let notice = match q.ok.as_str() {
        "passwort" => Some("Passwort geändert. Andere Sitzungen wurden beendet."),
        "sitzung" => Some("Sitzung beendet."),
        "sitzung-weg" => Some(
            "Nichts beendet: Diese Sitzung gab es nicht mehr. Bitte die Liste noch einmal prüfen.",
        ),
        "sitzungen" => Some("Alle anderen Sitzungen wurden beendet."),
        "name" => Some("Anzeigename geändert."),
        "bild" => Some("Profilbild gespeichert."),
        "bild-weg" => Some("Profilbild entfernt."),
        _ => None,
    };
    show(&state, &current, notice, None, StatusCode::OK).await
}

/// Seite für das erste eigene Passwort; sonst steht das Formular unter „Konto“.
pub async fn password_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
) -> Response {
    if current.must_change_password {
        pages::first_password(&state, &current, None, StatusCode::OK)
    } else {
        Redirect::to("/konto").into_response()
    }
}

/// Formular „Passwort ändern“.
#[derive(Deserialize)]
pub struct PasswordForm {
    csrf: String,
    current: Zeroizing<String>,
    password: Zeroizing<String>,
    password2: Zeroizing<String>,
}

impl std::fmt::Debug for PasswordForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PasswordForm(***)")
    }
}

/// Passwort ändern: altes Passwort nötig, danach neue Sitzung, alle anderen enden.
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let key = [Key::own(format!("pwchange:{}", current.user.id))];
    let begun = match state.throttle.begin(&key) {
        Ok(t) => t,
        Err(wait) => {
            let msg = format!(
                "Zu viele Fehlversuche. Bitte in {} erneut versuchen.",
                throttle::human(wait)
            );
            return show(
                &state,
                &current,
                None,
                Some(msg),
                StatusCode::TOO_MANY_REQUESTS,
            )
            .await;
        }
    };
    let uid = current.user.id;
    let stored = match db.call(move |c| users::stored_password(c, uid)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "Passwort ändern: DB-Fehler");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let version = stored.as_ref().map(|p| p.version);
    if !matches!(
        password::verify(form.current.clone(), stored.map(|p| p.hash)).await,
        Verified::Ok { .. }
    ) {
        tracing::warn!(user = %current.user.username, "Passwort ändern: altes Passwort falsch");
        let msg = "Das bisherige Passwort ist falsch.".to_owned();
        return show(
            &state,
            &current,
            None,
            Some(msg),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    state.throttle.succeeded(begun, &key, &[]);
    if let Err(w) = password::check_new(&form.password, &form.password2, &current.user.username) {
        let msg = w.message().to_owned();
        return show(
            &state,
            &current,
            None,
            Some(msg),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    if *form.password == *form.current {
        let msg = "Das neue Passwort muss sich vom bisherigen unterscheiden.".to_owned();
        return show(
            &state,
            &current,
            None,
            Some(msg),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    let hash = match password::hash(form.password.clone()).await {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(error = %e, "Passwort ändern: Hash fehlgeschlagen");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let ip_text = ip.to_string();
    let ua = session::clean_user_agent(&headers);
    let device = devices::from_cookie(&headers);
    let result = db
        .call(move |c| {
            let tx = c.transaction()?;
            // Inzwischen gesperrt oder vom Admin zurückgesetzt: Das gilt.
            if users::password_version(&tx, uid)? != version {
                return Ok(None);
            }
            users::set_password_hash(&tx, uid, &hash, true)?;
            // Alle Sitzungen enden, diese bekommt ein neues Token (ASVS 7.4.3).
            session::delete_others(&tx, uid, None)?;
            devices::forget(&tx, uid, device.as_ref())?;
            let tok = session::create(&tx, uid, &ip_text, &ua)?;
            tx.commit()?;
            Ok(Some(tok))
        })
        .await;
    match result {
        Ok(None) => Redirect::to("/anmelden").into_response(),
        Ok(Some(tok)) => {
            tracing::info!(user = %current.user.username, "Passwort geändert");
            auth::with_session_cookie(
                Redirect::to("/konto?ok=passwort").into_response(),
                &tok,
                &state,
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "Passwort ändern: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Formular „Sitzung beenden“.
#[derive(Debug, Deserialize)]
pub struct EndSessionForm {
    csrf: String,
    /// Öffentliche Kennung oder `others` für alle anderen.
    id: String,
}

/// Beendet eine eigene Sitzung oder alle anderen.
pub async fn end_session(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<EndSessionForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let keep = current.token_hash;
    let others = form.id == "others";
    let id: String = form.id.chars().take(64).collect();
    let result = db
        .call(move |c| {
            if others {
                session::delete_others(c, uid, Some(&keep)).map(|_| true)
            } else {
                session::delete_by_public_id(c, uid, &id)
            }
        })
        .await;
    match result {
        Ok(false) => Redirect::to("/konto?ok=sitzung-weg").into_response(),
        Ok(true) => {
            tracing::info!(user = %current.user.username, others, "Sitzung(en) beendet");
            let to = if others {
                "/konto?ok=sitzungen"
            } else {
                "/konto?ok=sitzung"
            };
            Redirect::to(to).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "Sitzung beenden: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Formular „Anzeigename ändern“.
#[derive(Debug, Deserialize)]
pub struct NameForm {
    csrf: String,
    display_name: String,
}

/// Ändert den eigenen Anzeigenamen.
pub async fn change_name(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<NameForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(name) = users::normalize_display_name(&form.display_name) else {
        let msg = "Anzeigename: 1 bis 64 Zeichen ohne Steuerzeichen.".to_owned();
        return show(
            &state,
            &current,
            None,
            Some(msg),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    };
    let uid = current.user.id;
    match db
        .call(move |c| users::set_display_name(c, uid, &name))
        .await
    {
        Ok(()) => Redirect::to("/konto?ok=name").into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Anzeigename: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Lädt ein Profilbild hoch (wird im Hilfsprozess neu kodiert).
pub async fn avatar_upload(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    mp: axum::extract::Multipart,
) -> Response {
    let form = match upload::read_form(mp, true).await {
        Ok(f) => f,
        Err(e) => {
            let msg = e.message().to_owned();
            return show(
                &state,
                &current,
                None,
                Some(msg),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        }
    };
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let png = match upload::process(&state, ImageShape::Avatar(form.crop), form.file).await {
        Ok(p) => p,
        Err(e) => {
            let msg = e.message().to_owned();
            return show(
                &state,
                &current,
                None,
                Some(msg),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        }
    };
    let uid = current.user.id;
    match db.call(move |c| images::set_avatar(c, uid, &png)).await {
        Ok(_) => Redirect::to("/konto?ok=bild").into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Profilbild: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Entfernt das eigene Profilbild.
pub async fn avatar_delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<auth::CsrfForm>,
) -> Response {
    if !form.matches(&current) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db.call(move |c| images::delete_avatar(c, uid)).await {
        Ok(()) => Redirect::to("/konto?ok=bild-weg").into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Profilbild: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
