//! Gemeinsames aller Seiten: Rahmen, Fehlerseiten und das Rendern der Vorlagen.

use std::sync::Arc;

use askama::Template;
use axum::{
    Extension,
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
};

use crate::{
    account::AccountView,
    admin::{SettingsView, SpacesView, UsersView},
    app::AppState,
    assets::STATIC_BASE,
    config::APP_NAME,
    password,
    session::Current,
    setup, vault,
};

/// Ein Eintrag der Hauptnavigation.
#[derive(Debug)]
pub struct NavItem {
    pub(crate) href: &'static str,
    pub(crate) label: &'static str,
    pub(crate) active: bool,
}

/// Angemeldeter Benutzer in der Kopfzeile.
#[derive(Debug)]
pub struct UserBar {
    pub(crate) name: String,
    pub(crate) csrf: String,
    pub(crate) id: i64,
    pub(crate) avatar: Option<i64>,
    pub(crate) is_admin: bool,
}

impl UserBar {
    /// Anfangsbuchstabe für das Platzhalter-Profilbild.
    pub(crate) fn initial(&self) -> String {
        self.name
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_default()
    }
}

/// Gemeinsame Daten für `base.html`.
#[derive(Debug)]
pub struct Layout {
    pub(crate) app_name: &'static str,
    pub(crate) subtitle: Option<String>,
    pub(crate) version: &'static str,
    pub(crate) static_base: &'static str,
    pub(crate) nav: Vec<NavItem>,
    pub(crate) user: Option<UserBar>,
    pub(crate) logo: Option<i64>,
    /// Adresse der letzten Suche, solange es sie noch gibt.
    pub(crate) back: Option<String>,
    /// Gibt es „Ähnliche Einträge“?
    pub(crate) similar: bool,
}

/// Bereiche der Oberfläche.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Ablage,
    Suche,
    Arbeitsbereich,
    Bereiche,
}

const SECTIONS: [(Section, &str, &str); 4] = [
    (Section::Ablage, "/ablage", "Ablage"),
    (Section::Suche, "/suche", "Suche"),
    (Section::Arbeitsbereich, "/arbeitsbereich", "Arbeitsbereich"),
    (Section::Bereiche, "/bereiche", "Bereiche"),
];

impl Layout {
    /// Layout für angemeldete Benutzer mit Navigation.
    pub fn new(state: &AppState, active: Option<Section>, current: &Current) -> Self {
        let mut l = Self::bare(state);
        l.nav = SECTIONS
            .iter()
            .map(|(s, href, label)| NavItem {
                href,
                label,
                active: Some(*s) == active,
            })
            .collect();
        l.user = Some(UserBar {
            name: current.user.display_name.clone(),
            csrf: current.csrf.clone(),
            id: current.user.id,
            avatar: current.user.avatar_version,
            is_admin: current.user.is_admin,
        });
        l.back = state.recent.back(current.token_hash);
        l.similar = state.similar();
        l
    }

    /// Layout ohne Navigation (Anmeldung, Einrichtung, Fehler).
    pub fn bare(state: &AppState) -> Self {
        Self {
            app_name: APP_NAME,
            subtitle: state.subtitle(),
            version: env!("CARGO_PKG_VERSION"),
            static_base: &STATIC_BASE,
            nav: Vec::new(),
            user: None,
            logo: state.store.logo_version(),
            back: None,
            similar: false,
        }
    }

    fn maybe(state: &AppState, current: Option<&Current>) -> Self {
        match current {
            Some(c) => Self::new(state, None, c),
            None => Self::bare(state),
        }
    }
}

#[derive(Template)]
#[template(path = "section.html")]
struct SectionPage {
    layout: Layout,
    heading: &'static str,
    lead: &'static str,
    empty: &'static str,
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage<'a> {
    layout: Layout,
    heading: &'a str,
    message: &'a str,
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage<'a> {
    layout: Layout,
    username: &'a str,
    error: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "setup.html")]
struct SetupPage {
    layout: Layout,
    v: setup::View,
    min_password: usize,
    min_passphrase: usize,
}

#[derive(Template)]
#[template(path = "unlock.html")]
struct UnlockPage<'a> {
    layout: Layout,
    error: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "first_password.html")]
struct FirstPasswordPage<'a> {
    layout: Layout,
    username: &'a str,
    csrf: &'a str,
    error: Option<&'a str>,
    min_password: usize,
}

#[derive(Template)]
#[template(path = "account.html")]
struct AccountPage {
    layout: Layout,
    v: AccountView,
    csrf: String,
    min_password: usize,
}

#[derive(Template)]
#[template(path = "admin_users.html")]
struct AdminUsersPage {
    layout: Layout,
    v: UsersView,
    csrf: String,
    min_password: usize,
    tab: &'static str,
}

#[derive(Template)]
#[template(path = "admin_settings.html")]
struct AdminSettingsPage {
    layout: Layout,
    v: SettingsView,
    csrf: String,
    tab: &'static str,
}

#[derive(Template)]
#[template(path = "admin_spaces.html")]
struct AdminSpacesPage {
    layout: Layout,
    v: SpacesView,
    csrf: String,
    tab: &'static str,
}

fn render(t: &impl Template) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Vorlage konnte nicht gerendert werden");
            (StatusCode::INTERNAL_SERVER_ERROR, "Interner Fehler").into_response()
        }
    }
}

fn with_status(mut res: Response, status: StatusCode) -> Response {
    if res.status().is_success() {
        *res.status_mut() = status;
    }
    res
}

/// Rendert eine Vorlage mit Status (für Seiten aus anderen Modulen).
pub fn render_status(t: &impl Template, status: StatusCode) -> Response {
    with_status(render(t), status)
}

/// Fehlerseite für angemeldete Benutzer.
pub fn error_page(
    state: &AppState,
    current: &Current,
    status: StatusCode,
    heading: &str,
    message: &str,
) -> Response {
    with_status(
        render(&ErrorPage {
            layout: Layout::new(state, None, current),
            heading,
            message,
        }),
        status,
    )
}

/// Anmeldeseite.
pub fn login(layout: Layout, username: &str, error: Option<&str>, status: StatusCode) -> Response {
    with_status(
        render(&LoginPage {
            layout,
            username,
            error,
        }),
        status,
    )
}

/// Seite des Einrichtungs-Assistenten.
pub fn setup(layout: Layout, v: setup::View, status: StatusCode) -> Response {
    with_status(
        render(&SetupPage {
            layout,
            v,
            min_password: password::MIN_CHARS,
            min_passphrase: vault::MIN_CHARS,
        }),
        status,
    )
}

/// Seite zum Entsperren.
pub fn unlock(layout: Layout, error: Option<&str>, status: StatusCode) -> Response {
    with_status(render(&UnlockPage { layout, error }), status)
}

/// Erstes eigenes Passwort. Ohne Navigation, weil bis dahin nichts anderes geht.
pub fn first_password(
    state: &AppState,
    current: &Current,
    error: Option<&str>,
    status: StatusCode,
) -> Response {
    let page = FirstPasswordPage {
        layout: Layout::bare(state),
        username: &current.user.username,
        csrf: &current.csrf,
        error,
        min_password: password::MIN_CHARS,
    };
    with_status(render(&page), status)
}

/// Kontoseite.
pub fn account(layout: Layout, v: AccountView, status: StatusCode) -> Response {
    let csrf = layout
        .user
        .as_ref()
        .map(|u| u.csrf.clone())
        .unwrap_or_default();
    with_status(
        render(&AccountPage {
            layout,
            v,
            csrf,
            min_password: password::MIN_CHARS,
        }),
        status,
    )
}

fn csrf_of(layout: &Layout) -> String {
    layout
        .user
        .as_ref()
        .map(|u| u.csrf.clone())
        .unwrap_or_default()
}

/// Benutzerverwaltung.
pub fn admin_users(layout: Layout, v: UsersView, status: StatusCode) -> Response {
    let csrf = csrf_of(&layout);
    with_status(
        render(&AdminUsersPage {
            layout,
            v,
            csrf,
            min_password: password::MIN_CHARS,
            tab: "benutzer",
        }),
        status,
    )
}

/// Einstellungen der Verwaltung.
pub fn admin_settings(layout: Layout, v: SettingsView, status: StatusCode) -> Response {
    let csrf = csrf_of(&layout);
    with_status(
        render(&AdminSettingsPage {
            layout,
            v,
            csrf,
            tab: "einstellungen",
        }),
        status,
    )
}

/// Bereichs-Übersicht der Verwaltung.
pub fn admin_spaces(layout: Layout, v: SpacesView, status: StatusCode) -> Response {
    let csrf = csrf_of(&layout);
    with_status(
        render(&AdminSpacesPage {
            layout,
            v,
            csrf,
            tab: "bereiche",
        }),
        status,
    )
}

/// Kein Zugriff (z. B. Verwaltung ohne Admin-Rechte).
pub fn forbidden(state: &AppState, current: &Current) -> Response {
    with_status(
        render(&ErrorPage {
            layout: Layout::new(state, None, current),
            heading: "Kein Zugriff",
            message: "Diese Seite ist nur für Administratoren.",
        }),
        StatusCode::FORBIDDEN,
    )
}

/// Antwort bei falschem oder fehlendem CSRF-Token.
pub fn csrf_failed(state: &AppState) -> Response {
    tracing::warn!("Formular mit ungültigem CSRF-Token abgelehnt");
    with_status(
        render(&ErrorPage {
            layout: Layout::bare(state),
            heading: "Formular abgelaufen",
            message: "Bitte die Seite neu laden und es noch einmal versuchen.",
        }),
        StatusCode::FORBIDDEN,
    )
}

/// Startseite leitet zur Ablage.
pub async fn index() -> Redirect {
    Redirect::to("/ablage")
}

/// 404-Seite.
pub async fn not_found(
    State(state): State<Arc<AppState>>,
    current: Option<Extension<Current>>,
) -> Response {
    with_status(
        render(&ErrorPage {
            layout: Layout::maybe(&state, current.as_ref().map(|c| &c.0)),
            heading: "Nicht gefunden",
            message: "Diese Seite gibt es nicht.",
        }),
        StatusCode::NOT_FOUND,
    )
}
