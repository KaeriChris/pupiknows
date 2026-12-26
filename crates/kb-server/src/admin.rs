//! Verwaltung für Administratoren: Benutzer, Einstellungen, Logo.
//!
//! Alle Pfade unter `/admin` prüft zusätzlich `auth::gate` auf Admin-Rechte.
//! Schutzregeln: Niemand entzieht sich selbst die Rechte, sperrt oder löscht sich
//! selbst, und der letzte aktive Admin bleibt immer erhalten.

use std::sync::Arc;

use axum::{
    Extension, Form,
    extract::{Multipart, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::{
    access,
    app::AppState,
    config::KeyMode,
    db::{self, Db, DbError},
    devices,
    extract::ImageShape,
    images,
    pages::{self, Layout},
    password,
    quota::{self, Quota},
    session,
    session::Current,
    spaces, upload, users,
};

/// Daten der Benutzerliste.
#[derive(Debug, Default)]
pub struct UsersView {
    /// Alle Konten.
    pub rows: Vec<users::Row>,
    /// Eigene ID (für Schutzregeln in der Anzeige).
    pub me: i64,
    /// Erfolgsmeldung.
    pub notice: Option<&'static str>,
    /// Fehlermeldung.
    pub error: Option<String>,
    /// Formularwerte „Neues Konto“ nach Fehler.
    pub new_username: String,
    /// Anzeigename nach Fehler.
    pub new_display_name: String,
    /// Admin-Haken nach Fehler.
    pub new_admin: bool,
}

/// Meldungen nach Weiterleitung.
#[derive(Debug, Deserialize)]
pub struct Notice {
    #[serde(default)]
    ok: String,
}

fn notice_text(key: &str) -> Option<&'static str> {
    Some(match key {
        "angelegt" => {
            "Konto angelegt. Bei der ersten Anmeldung wählt die Person ein eigenes Passwort."
        }
        "admin" => "Admin-Rechte vergeben.",
        "kein-admin" => "Admin-Rechte entzogen.",
        "gesperrt" => "Konto gesperrt, alle Sitzungen beendet.",
        "entsperrt" => "Konto entsperrt.",
        "abgemeldet" => "Alle Sitzungen des Kontos beendet.",
        "geloescht" => "Konto gelöscht.",
        "passwort" => {
            "Passwort gesetzt, alle Sitzungen des Kontos beendet. Bei der nächsten Anmeldung wählt die Person ein eigenes."
        }
        "gespeichert" => "Einstellungen gespeichert.",
        "speicher" => "Grenzen gespeichert. Sie gelten ab sofort.",
        "aehnlich-an" => {
            "„Ähnliche Inhalte“ ist an. Vorhandene Einträge werden im Hintergrund verglichen."
        }
        "aehnlich-aus" => "„Ähnliche Inhalte“ ist aus, die Vektoren sind gelöscht.",
        "logo" => "Logo gespeichert.",
        "logo-weg" => "Logo entfernt, das Standard-Logo ist wieder aktiv.",
        "verwalter" => "Verwaltung des Bereichs zugewiesen.",
        "bereich-weg" => "Leeren Bereich gelöscht.",
        _ => return None,
    })
}

async fn show_users(
    state: &AppState,
    current: &Current,
    mut v: UsersView,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match db.call(|c| users::list(c)).await {
        Ok(rows) => {
            v.rows = rows;
            v.me = current.user.id;
            pages::admin_users(Layout::new(state, None, current), v, status)
        }
        Err(e) => internal(&e),
    }
}

fn internal(e: &DbError) -> Response {
    tracing::error!(error = %e, "Verwaltung: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// Benutzerliste.
pub async fn users_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    let v = UsersView {
        notice: notice_text(&q.ok),
        ..UsersView::default()
    };
    show_users(&state, &current, v, StatusCode::OK).await
}

/// Formular „Neues Konto“.
#[derive(Deserialize)]
pub struct NewUserForm {
    csrf: String,
    username: String,
    #[serde(default)]
    display_name: String,
    password: Zeroizing<String>,
    password2: Zeroizing<String>,
    #[serde(default)]
    is_admin: String,
}

impl std::fmt::Debug for NewUserForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewUserForm")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// Legt ein Konto an.
pub async fn create_user(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<NewUserForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let fail = |msg: String| UsersView {
        error: Some(msg),
        new_username: form.username.chars().take(64).collect(),
        new_display_name: form.display_name.chars().take(64).collect(),
        new_admin: form.is_admin == "yes",
        ..UsersView::default()
    };
    let Some(username) = users::normalize_username(&form.username) else {
        let v = fail(
            "Benutzername: 3 bis 32 Zeichen aus a–z, 0–9, Punkt, Unterstrich und Bindestrich."
                .into(),
        );
        return show_users(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await;
    };
    let display_name = if form.display_name.trim().is_empty() {
        username.clone()
    } else if let Some(d) = users::normalize_display_name(&form.display_name) {
        d
    } else {
        let v = fail("Anzeigename: 1 bis 64 Zeichen ohne Steuerzeichen.".into());
        return show_users(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await;
    };
    if let Err(w) = password::check_new(&form.password, &form.password2, &username) {
        let v = fail(w.message().into());
        return show_users(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let hash = match password::hash(form.password.clone()).await {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(error = %e, "Konto anlegen: Hash fehlgeschlagen");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let admin = form.is_admin == "yes";
    let name = username.clone();
    let result = db
        .call(move |c| {
            let tx = c.transaction()?;
            if users::username_taken(&tx, &name)? {
                return Ok(None);
            }
            let id = users::create(&tx, &name, &display_name, &hash, admin)?;
            users::require_password_change(&tx, id)?;
            tx.commit()?;
            Ok(Some(id))
        })
        .await;
    match result {
        Ok(Some(id)) => {
            tracing::info!(by = %current.user.username, user = %username, id, admin, "Konto angelegt");
            Redirect::to("/admin/benutzer?ok=angelegt").into_response()
        }
        Ok(None) => {
            let v = fail("Diesen Benutzernamen gibt es schon.".into());
            show_users(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(e) => internal(&e),
    }
}

/// Formular einer Aktion an einem Konto.
#[derive(Debug, Deserialize)]
pub struct ActionForm {
    csrf: String,
    action: String,
    #[serde(default)]
    confirm: String,
}

/// Was an einem Konto geändert werden soll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    MakeAdmin,
    RevokeAdmin,
    Disable,
    Enable,
    EndSessions,
    Delete,
}

impl Action {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "admin" => Self::MakeAdmin,
            "kein-admin" => Self::RevokeAdmin,
            "sperren" => Self::Disable,
            "entsperren" => Self::Enable,
            "abmelden" => Self::EndSessions,
            "loeschen" => Self::Delete,
            _ => return None,
        })
    }

    fn notice(self) -> &'static str {
        match self {
            Self::MakeAdmin => "admin",
            Self::RevokeAdmin => "kein-admin",
            Self::Disable => "gesperrt",
            Self::Enable => "entsperrt",
            Self::EndSessions => "abgemeldet",
            Self::Delete => "geloescht",
        }
    }

    /// Würde die Aktion dem Konto (falls aktiver Admin) die Admin-Wirkung nehmen?
    fn removes_admin(self) -> bool {
        matches!(self, Self::RevokeAdmin | Self::Disable | Self::Delete)
    }
}

/// Ergebnis der Schutzprüfung.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    NotFound,
    Self_,
    LastAdmin,
    NeedsConfirm,
}

impl Refusal {
    fn message(&self) -> &'static str {
        match self {
            Self::NotFound => "Dieses Konto gibt es nicht.",
            Self::Self_ => "Das eigene Konto lässt sich so nicht ändern.",
            Self::LastAdmin => "Es muss immer mindestens ein aktiver Admin bleiben.",
            Self::NeedsConfirm => "Zum Löschen bitte das Häkchen „Wirklich löschen“ setzen.",
        }
    }
}

fn apply_action(
    c: &mut rusqlite::Connection,
    me: i64,
    id: i64,
    action: Action,
    confirmed: bool,
) -> Result<Result<String, Refusal>, DbError> {
    let tx = c.transaction()?;
    let Some(target) = users::get(&tx, id)? else {
        return Ok(Err(Refusal::NotFound));
    };
    if id == me && action != Action::EndSessions {
        return Ok(Err(Refusal::Self_));
    }
    let active_admin = target.user.is_admin && !target.disabled;
    if action.removes_admin() && active_admin && users::active_admins(&tx)? <= 1 {
        return Ok(Err(Refusal::LastAdmin));
    }
    if action == Action::Delete && !confirmed {
        return Ok(Err(Refusal::NeedsConfirm));
    }
    match action {
        Action::MakeAdmin => users::set_admin(&tx, id, true)?,
        Action::RevokeAdmin => users::set_admin(&tx, id, false)?,
        Action::Disable => {
            users::set_disabled(&tx, id, true)?;
            session::delete_others(&tx, id, None)?;
        }
        Action::Enable => users::set_disabled(&tx, id, false)?,
        Action::EndSessions => {
            session::delete_others(&tx, id, None)?;
        }
        Action::Delete => users::delete(&tx, id)?,
    }
    tx.commit()?;
    Ok(Ok(target.user.username))
}

/// Führt eine Aktion an einem Konto aus.
pub async fn user_action(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<ActionForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(action) = Action::parse(&form.action) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let me = current.user.id;
    let confirmed = form.confirm == "yes";
    match db
        .call(move |c| apply_action(c, me, id, action, confirmed))
        .await
    {
        Ok(Ok(name)) => {
            tracing::info!(by = %current.user.username, user = %name, ?action, "Konto geändert");
            if action == Action::Delete {
                // Privater Bereich samt Einträgen ist per Kaskade weg.
                crate::entries::collect_garbage_later(db);
            }
            // Wer sich selbst abmeldet, landet über `gate` bei der Anmeldung.
            Redirect::to(&format!("/admin/benutzer?ok={}", action.notice())).into_response()
        }
        Ok(Err(r)) => {
            let v = UsersView {
                error: Some(r.message().into()),
                ..UsersView::default()
            };
            show_users(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(e) => internal(&e),
    }
}

/// Formular „Passwort setzen“ durch den Admin.
#[derive(Deserialize)]
pub struct ResetForm {
    csrf: String,
    password: Zeroizing<String>,
    password2: Zeroizing<String>,
}

impl std::fmt::Debug for ResetForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResetForm(***)")
    }
}

/// Setzt das Passwort eines anderen Kontos und beendet dessen Sitzungen.
pub async fn reset_password(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<ResetForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let err = |msg: &str| UsersView {
        error: Some(msg.to_owned()),
        ..UsersView::default()
    };
    if id == current.user.id {
        let v = err("Das eigene Passwort bitte unter „Konto“ ändern.");
        return show_users(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let target = match db.call(move |c| users::get(c, id)).await {
        Ok(Some(t)) => t,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return internal(&e),
    };
    if let Err(w) = password::check_new(&form.password, &form.password2, &target.user.username) {
        let v = err(w.message());
        return show_users(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let hash = match password::hash(form.password.clone()).await {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(error = %e, "Passwort setzen: Hash fehlgeschlagen");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let result = db
        .call(move |c| {
            let tx = c.transaction()?;
            users::set_password_hash(&tx, id, &hash, true)?;
            users::require_password_change(&tx, id)?;
            session::delete_others(&tx, id, None)?;
            devices::forget(&tx, id, None)?;
            tx.commit()?;
            Ok(())
        })
        .await;
    match result {
        Ok(()) => {
            tracing::info!(by = %current.user.username, user = %target.user.username, "Passwort durch Admin gesetzt");
            Redirect::to("/admin/benutzer?ok=passwort").into_response()
        }
        Err(e) => internal(&e),
    }
}

/// Daten der Einstellungsseite.
#[derive(Debug, Default)]
pub struct SettingsView {
    /// Untertitel.
    pub subtitle: String,
    /// Untertitel fest per `KB_SUBTITLE`.
    pub subtitle_locked: bool,
    /// Feste Netze aus der Konfiguration.
    pub base_networks: String,
    /// Feste Hostnamen aus der Konfiguration.
    pub base_hosts: String,
    /// Zusätzliche Netze.
    pub extra_networks: String,
    /// Zusätzliche Hostnamen.
    pub extra_hosts: String,
    /// Logo vorhanden (Version).
    pub logo_version: Option<i64>,
    /// Speicher je Konto in GB, wie im Formular (leer = Vorgabe).
    pub quota_gb: String,
    /// Einträge je Konto, wie im Formular (leer = Vorgabe).
    pub quota_entries: String,
    /// Was gerade gilt.
    pub quota: Quota,
    /// Vorgabe aus der Konfiguration.
    pub base_quota: Quota,
    /// „Ähnliche Inhalte“: an, aus oder ohne Modell nicht möglich.
    pub similar: Option<bool>,
    /// Tresor-Modus.
    pub passphrase_mode: bool,
    /// Erfolgsmeldung.
    pub notice: Option<&'static str>,
    /// Fehlermeldung.
    pub error: Option<String>,
}

fn settings_view(state: &AppState) -> SettingsView {
    let cfg = &state.config;
    let extras = state.extras();
    let db = state.store.db();
    let custom = db.as_ref().map(Db::custom_quota).unwrap_or_default();
    let shown = |n: Option<i64>| n.map(|n| n.to_string()).unwrap_or_default();
    SettingsView {
        subtitle: cfg
            .subtitle
            .clone()
            .or_else(|| state.store.stored_subtitle())
            .unwrap_or_default(),
        subtitle_locked: cfg.subtitle.is_some(),
        base_networks: cfg
            .allowed_networks
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        base_hosts: ["localhost und IP-Adressen".to_owned()]
            .into_iter()
            .chain(cfg.trusted_hosts.iter().cloned())
            .collect::<Vec<_>>()
            .join(", "),
        extra_networks: extras.networks_text(),
        extra_hosts: extras.hosts_text(),
        logo_version: state.store.logo_version(),
        quota_gb: shown(custom.gb),
        quota_entries: shown(custom.entries),
        quota: custom.over(cfg.quota),
        base_quota: cfg.quota,
        similar: state
            .embedder
            .available()
            .then(|| db.as_ref().is_some_and(Db::similar)),
        passphrase_mode: cfg.key_mode == KeyMode::Passphrase,
        notice: None,
        error: None,
    }
}

/// Einstellungsseite.
pub async fn settings_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    let mut v = settings_view(&state);
    v.notice = notice_text(&q.ok);
    pages::admin_settings(Layout::new(&state, None, &current), v, StatusCode::OK)
}

/// Formular der Einstellungen.
#[derive(Debug, Deserialize)]
pub struct SettingsForm {
    csrf: String,
    #[serde(default)]
    subtitle: String,
    #[serde(default)]
    networks: String,
    #[serde(default)]
    hosts: String,
}

/// Speichert Untertitel, Netze und Hostnamen.
pub async fn settings_save(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<SettingsForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let fail = |msg: String| {
        let mut v = settings_view(&state);
        v.error = Some(msg);
        v.extra_networks = form.networks.chars().take(4096).collect();
        v.extra_hosts = form.hosts.chars().take(4096).collect();
        if !v.subtitle_locked {
            v.subtitle = form.subtitle.chars().take(200).collect();
        }
        pages::admin_settings(
            Layout::new(&state, None, &current),
            v,
            StatusCode::UNPROCESSABLE_ENTITY,
        )
    };
    let subtitle = form.subtitle.trim().to_owned();
    // Fest vorgegeben: Das Feld ist gesperrt, sein Inhalt zählt nicht.
    if state.config.subtitle.is_none()
        && (subtitle.chars().count() > crate::config::MAX_SUBTITLE_CHARS
            || subtitle.chars().any(crate::text::is_hidden))
    {
        return fail("Der Untertitel darf höchstens 80 Zeichen ohne Steuerzeichen haben.".into());
    }
    let extras = match access::parse_form(&form.networks, &form.hosts, &state.config) {
        Ok(e) => e,
        Err(msg) => return fail(msg),
    };
    if let Err(e) = access::save(&state.config.data_dir, &extras) {
        tracing::error!(error = %e, "Netze und Hostnamen nicht gespeichert");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    tracing::info!(by = %current.user.username, networks = ?extras.networks, hosts = ?extras.hosts, "Netze und Hostnamen gespeichert");
    state.apply_extras(extras);
    if state.config.subtitle.is_none() {
        let value = (!subtitle.is_empty()).then_some(subtitle);
        let stored = value.clone();
        if let Err(e) = db
            .call(move |c| db::meta_set(c, "subtitle", stored.as_deref()))
            .await
        {
            return internal(&e);
        }
        state.store.set_stored_subtitle(value);
    }
    Redirect::to("/admin/einstellungen?ok=gespeichert").into_response()
}

/// Formular „Speicher je Konto“.
#[derive(Debug, Deserialize)]
pub struct QuotaForm {
    csrf: String,
    gb: String,
    entries: String,
}

/// Speichert die Grenzen, die für jedes Konto gelten.
pub async fn quota_save(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<QuotaForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let custom = match quota::Custom::parse(&form.gb, &form.entries) {
        Ok(c) => c,
        Err(msg) => {
            let mut v = settings_view(&state);
            v.error = Some(msg.to_owned());
            v.quota_gb = form.gb.chars().take(20).collect();
            v.quota_entries = form.entries.chars().take(20).collect();
            return pages::admin_settings(
                Layout::new(&state, None, &current),
                v,
                StatusCode::UNPROCESSABLE_ENTITY,
            );
        }
    };
    if let Err(e) = db.set_custom_quota(custom).await {
        return internal(&e);
    }
    tracing::info!(by = %current.user.username, gb = ?custom.gb, entries = ?custom.entries, "Grenzen je Konto gespeichert");
    Redirect::to("/admin/einstellungen?ok=speicher").into_response()
}

/// Formular „Ähnliche Inhalte“.
#[derive(Debug, Deserialize)]
pub struct SimilarForm {
    csrf: String,
    an: String,
}

/// Schaltet „Ähnliche Inhalte“ für alle ein oder aus.
pub async fn similar_save(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<SimilarForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let on = form.an == "ja";
    if let Err(e) = db.set_similar(on).await {
        return internal(&e);
    }
    tracing::info!(by = %current.user.username, on, "„Ähnliche Inhalte“ umgeschaltet");
    let notice = if on { "aehnlich-an" } else { "aehnlich-aus" };
    Redirect::to(&format!("/admin/einstellungen?ok={notice}")).into_response()
}

/// Lädt ein neues Logo hoch.
pub async fn logo_upload(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    mp: Multipart,
) -> Response {
    let show_err = |msg: &str| {
        let mut v = settings_view(&state);
        v.error = Some(msg.to_owned());
        pages::admin_settings(
            Layout::new(&state, None, &current),
            v,
            StatusCode::UNPROCESSABLE_ENTITY,
        )
    };
    let form = match upload::read_form(mp, false).await {
        Ok(f) => f,
        Err(e) => return show_err(e.message()),
    };
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let png = match upload::process(&state, ImageShape::Logo, form.file).await {
        Ok(p) => p,
        Err(e) => return show_err(e.message()),
    };
    match db.call(move |c| images::set_logo(c, &png)).await {
        Ok(v) => {
            state.store.set_logo_version(Some(v));
            tracing::info!(by = %current.user.username, "Logo geändert");
            Redirect::to("/admin/einstellungen?ok=logo").into_response()
        }
        Err(e) => internal(&e),
    }
}

/// Entfernt das Logo.
pub async fn logo_delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<crate::auth::CsrfForm>,
) -> Response {
    if !form.matches(&current) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match db.call(|c| images::delete_logo(c)).await {
        Ok(()) => {
            state.store.set_logo_version(None);
            tracing::info!(by = %current.user.username, "Logo entfernt");
            Redirect::to("/admin/einstellungen?ok=logo-weg").into_response()
        }
        Err(e) => internal(&e),
    }
}

/// Daten der Bereichs-Übersicht (nur Namen und Mitglieder, keine Inhalte).
#[derive(Debug, Default)]
pub struct SpacesView {
    /// Alle geteilten Bereiche.
    pub rows: Vec<spaces::AdminRow>,
    /// Erfolgsmeldung.
    pub notice: Option<&'static str>,
    /// Fehlermeldung.
    pub error: Option<String>,
}

async fn show_spaces(
    state: &AppState,
    current: &Current,
    mut v: SpacesView,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match db.call(|c| spaces::all_shared(c)).await {
        Ok(rows) => {
            v.rows = rows;
            pages::admin_spaces(Layout::new(state, None, current), v, status)
        }
        Err(e) => internal(&e),
    }
}

/// Übersicht der geteilten Bereiche.
pub async fn spaces_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    let v = SpacesView {
        notice: notice_text(&q.ok),
        ..SpacesView::default()
    };
    show_spaces(&state, &current, v, StatusCode::OK).await
}

/// Formular „Verwaltung zuweisen“ bzw. „leeren Bereich löschen“.
#[derive(Debug, Deserialize)]
pub struct AssignForm {
    csrf: String,
    #[serde(default)]
    user_id: Option<i64>,
}

/// Gibt in einem Bereich ohne aktiven Verwalter einem vorhandenen Mitglied „Verwalten“.
pub async fn assign_manager(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<AssignForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(uid) = form.user_id else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let me = current.user.id;
    let res = db
        .call(
            move |c| Ok(spaces::assign_manager(c, me, id, uid)?.map_err(spaces::Refusal::message)),
        )
        .await;
    match res {
        Ok(Ok(())) => {
            tracing::info!(by = %current.user.username, space = id, user = uid, "Bereich neu zugewiesen");
            Redirect::to("/admin/bereiche?ok=verwalter").into_response()
        }
        Ok(Err(msg)) => {
            let v = SpacesView {
                error: Some(msg.into()),
                ..SpacesView::default()
            };
            show_spaces(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(e) => internal(&e),
    }
}

/// Löscht einen verwaisten Bereich ohne Mitglieder.
pub async fn delete_abandoned(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<crate::auth::CsrfForm>,
) -> Response {
    if !form.matches(&current) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let res = db
        .call(move |c| Ok(spaces::delete_abandoned(c, id)?.map_err(spaces::Refusal::message)))
        .await;
    match res {
        Ok(Ok(())) => {
            tracing::info!(by = %current.user.username, space = id, "Leeren Bereich gelöscht");
            crate::entries::collect_garbage_later(db);
            Redirect::to("/admin/bereiche?ok=bereich-weg").into_response()
        }
        Ok(Err(msg)) => {
            let v = SpacesView {
                error: Some(msg.into()),
                ..SpacesView::default()
            };
            show_spaces(&state, &current, v, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(e) => internal(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::MasterKey;

    fn setup() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[4; 32])).unwrap();
        (dir, db)
    }

    #[tokio::test]
    async fn guard_rules() {
        let (_d, db) = setup();
        db.call(|c| {
            let me = users::create(c, "admin", "Admin", "$argon2id$dummy-hash-xx", true)?;
            let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
            // Selbst: nur Abmelden erlaubt.
            for a in [Action::RevokeAdmin, Action::Disable, Action::Delete] {
                assert_eq!(apply_action(c, me, me, a, true)?, Err(Refusal::Self_));
            }
            assert!(apply_action(c, me, me, Action::EndSessions, false)?.is_ok());
            // Unbekanntes Konto.
            assert_eq!(
                apply_action(c, me, 999, Action::Disable, false)?,
                Err(Refusal::NotFound)
            );
            // Bob zum Admin machen, dann darf er mir die Rechte entziehen, aber nicht
            // umgekehrt der letzte werden.
            assert!(apply_action(c, me, bob, Action::MakeAdmin, false)?.is_ok());
            assert!(apply_action(c, bob, me, Action::RevokeAdmin, false)?.is_ok());
            assert_eq!(
                apply_action(c, me, bob, Action::Disable, false)?,
                Err(Refusal::LastAdmin)
            );
            // Sperren beendet Sitzungen.
            assert!(apply_action(c, bob, me, Action::MakeAdmin, false)?.is_ok());
            session::create(c, bob, "10.0.0.1", "x")?;
            assert!(apply_action(c, me, bob, Action::Disable, false)?.is_ok());
            let n: i64 = c.query_row(
                "SELECT count(*) FROM sessions WHERE user_id = ?1",
                [bob],
                |r| r.get(0),
            )?;
            assert_eq!(n, 0);
            // Löschen braucht Bestätigung.
            assert_eq!(
                apply_action(c, me, bob, Action::Delete, false)?,
                Err(Refusal::NeedsConfirm)
            );
            assert!(apply_action(c, me, bob, Action::Delete, true)?.is_ok());
            assert!(users::get(c, bob)?.is_none());
            Ok(())
        })
        .await
        .unwrap();
    }
}
