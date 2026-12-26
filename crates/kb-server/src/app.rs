//! Router, Zugriffsprüfung und Anfrage-Protokoll.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Instant,
};

use axum::{
    Router,
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use tower_http::timeout::TimeoutLayer;

use crate::{
    ablage, ablage_admin, access, account, admin, admin_backup, aehnlich, assets, auth, bereiche,
    bestaetigen, boardseite,
    config::{Config, TlsMode},
    eintrag,
    embedder::Embedder,
    extract::Extractor,
    headers::{HeaderPolicy, security_headers},
    karte,
    live::{self, Live},
    net::{AccessPolicy, SharedPolicy, Verdict},
    notiz, notiz_verlauf, ordner, pages,
    recent::Recent,
    regel_konflikte, regeln, setup,
    store::{Phase, Store},
    suche, tagseite,
    throttle::Throttle,
    upload, verknuepfen,
};

/// Gemeinsamer Zustand aller Handler.
#[derive(Debug)]
pub struct AppState {
    /// Geprüfte Konfiguration.
    pub config: Config,
    /// Netz- und Host-Richtlinie (Konfiguration plus Ergänzungen).
    pub policy: SharedPolicy,
    /// Richtlinie nur aus der Konfiguration (Untergrenze).
    pub base_policy: AccessPolicy,
    /// Ergänzungen aus der Einrichtung.
    pub extras: std::sync::RwLock<access::Extras>,
    /// Betriebszustand und Datenbank.
    pub store: Store,
    /// Bremse gegen Raten (Anmeldung, Einrichtungs-Code, Entsperren).
    pub throttle: Throttle,
    /// Einrichtungs-Assistent.
    pub wizard: setup::Wizard,
    /// Isolierter Hilfsprozess für Dateien und Bilder.
    pub extractor: Extractor,
    /// Sprachmodell für „Ähnliche Inhalte“.
    pub embedder: Embedder,
    /// Laufendes Backup und letztes Ergebnis.
    pub backups: admin_backup::Jobs,
    /// Offene Seiten, die Änderungen sofort zeigen.
    pub live: Arc<Live>,
    /// Letzte Suchen je Sitzung für „Zurück zur Suche“.
    pub recent: Recent,
}

impl AppState {
    /// Aktuelle Ergänzungen.
    pub fn extras(&self) -> access::Extras {
        self.extras
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Übernimmt neue Ergänzungen sofort in die Richtlinie.
    pub fn apply_extras(&self, e: access::Extras) {
        self.policy
            .replace(self.base_policy.with_extras(&e.networks, &e.hosts));
        *self
            .extras
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = e;
    }

    /// Gibt es „Ähnliche Inhalte“? Das Modell muss beiliegen und der Schalter in
    /// der Verwaltung an sein.
    pub fn similar(&self) -> bool {
        self.embedder.available() && self.store.db().is_some_and(|db| db.similar())
    }

    /// Untertitel: `KB_SUBTITLE` hat Vorrang vor dem Wert aus der Einrichtung.
    pub fn subtitle(&self) -> Option<String> {
        self.config
            .subtitle
            .clone()
            .or_else(|| self.store.stored_subtitle())
            .filter(|s| !s.is_empty())
    }
}

/// Geprüfte Client-Adresse einer Anfrage (nach Proxy-Auswertung).
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

/// Höchstgröße eines Formulars. Datei-Uploads bekommen eigene Grenzen.
const FORM_LIMIT: usize = 64 * 1024;
/// Notizen: 200 000 Zeichen zu je höchstens 4 Byte, URL-kodiert bis zu dreifach.
const NOTE_LIMIT: usize = 3 * 1024 * 1024;
/// Karten: 20 000 Zeichen Beschreibung, gerechnet wie bei Notizen.
const CARD_LIMIT: usize = 320 * 1024;
/// Höchstgröße eines Bild-Uploads samt Formular-Rahmen.
const UPLOAD_LIMIT: usize = upload::MAX_UPLOAD + 64 * 1024;

async fn admin_index() -> axum::response::Redirect {
    axum::response::Redirect::to("/admin/benutzer")
}

/// Zeitlimit für eine einzelne Anfrage.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Zeitlimit für Upload und Download (bis 512 MB auch über langsame Leitungen).
const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Verwaltung. Die Admin-Prüfung hängt an den Routen selbst (`route_layer`),
/// zusätzlich zur Pfad-Prüfung in `auth::gate`: so greift sie auch, falls ein
/// Pfad anders geschrieben ankommt, als `gate` ihn vergleicht.
///
/// Alle Seiten verlangen dazu, dass das Passwort vor Kurzem eingegeben wurde.
fn admin_routes(state: &Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin", get(admin_index))
        .route(
            "/admin/benutzer",
            get(admin::users_page).post(admin::create_user),
        )
        .route("/admin/benutzer/{id}", post(admin::user_action))
        .route("/admin/benutzer/{id}/passwort", post(admin::reset_password))
        .route(
            "/admin/einstellungen",
            get(admin::settings_page).post(admin::settings_save),
        )
        .route("/admin/speicher", post(admin::quota_save))
        .route("/admin/aehnlich", post(admin::similar_save))
        .route(
            "/admin/logo",
            post(admin::logo_upload).layer(DefaultBodyLimit::max(UPLOAD_LIMIT)),
        )
        .route("/admin/logo-entfernen", post(admin::logo_delete))
        .route("/admin/bereiche", get(admin::spaces_page))
        .route(
            "/admin/bereiche/{id}/verwalter",
            post(admin::assign_manager),
        )
        .route(
            "/admin/bereiche/{id}/loeschen",
            post(admin::delete_abandoned),
        )
        .route(
            "/admin/regeln",
            get(regel_konflikte::report).post(regel_konflikte::answer_group),
        )
        .route(
            "/admin/backup",
            get(admin_backup::page).post(admin_backup::create),
        )
        .route("/admin/backup/{name}/pruefen", post(admin_backup::verify))
        .route("/admin/backup/{name}/datei", get(admin_backup::file))
        .route("/admin/ablage", get(ablage_admin::page))
        .route("/admin/ablage/struktur", post(ablage_admin::save_structure))
        .route("/admin/ablage/arten", post(ablage_admin::add_type))
        .route("/admin/ablage/arten/{id}", post(ablage_admin::change_type))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            bestaetigen::require,
        ))
        .route_layer(middleware::from_fn(auth::require_admin))
}

/// Datei-Uploads und -Downloads: größere Anfragen und mehr Zeit als alle
/// anderen Routen. Anmeldung, Herkunft und Netz prüfen dieselben äußeren
/// Schichten wie überall.
fn file_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/ablage/hochladen", post(ablage::upload))
        .route("/eintrag/{id}/datei", get(eintrag::file))
        .layer(DefaultBodyLimit::max(ablage::BODY_LIMIT))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            UPLOAD_TIMEOUT,
        ))
}

/// Baut den Router mit allen Schutzschichten.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(pages::index))
        .route("/ablage", get(ablage::page))
        .route("/ablage/galerie", get(ablage::gallery))
        .route("/eintrag/{id}", get(eintrag::page))
        .route("/eintrag/{id}/titel", post(eintrag::rename))
        .route("/eintrag/{id}/bereich", post(eintrag::move_to))
        .route("/eintrag/{id}/loeschen", post(eintrag::delete))
        .route("/eintrag/{id}/vorschau/{size}", get(eintrag::preview))
        .route("/eintrag/{id}/einordnen", post(eintrag::classify))
        .route("/eintrag/{id}/ordner", post(eintrag::move_to_folder))
        .route("/eintrag/{id}/inhaltssuche", post(eintrag::content_search))
        .route(
            "/eintrag/{id}/mail",
            get(eintrag::mail).post(eintrag::mail_confirmed),
        )
        .route("/eintrag/{id}/tags", post(tagseite::add))
        .route("/eintrag/{id}/tags/entfernen", post(tagseite::remove))
        .route("/ordner/{id}", get(ordner::page))
        .route("/ordner/{id}/neu", post(ordner::create_below))
        .route("/ordner/{id}/name", post(ordner::rename))
        .route("/ordner/{id}/loeschen", post(ordner::delete))
        .route("/suche", get(suche::page).post(suche::search))
        .route("/suche/treffer/{id}", get(suche::hits))
        .route("/suche/treffer/{id}/aehnlich", get(aehnlich::for_search))
        .route("/eintrag/{id}/aehnlich", get(aehnlich::for_entry))
        .route("/notiz/{id}/aehnlich", get(aehnlich::for_entry))
        .route("/karte/{id}/aehnlich", get(aehnlich::for_entry))
        .route("/suche/ansichten", post(suche::save_view))
        .route("/suche/ansichten/{id}", post(suche::open_view))
        .route("/suche/ansichten/{id}/loeschen", post(suche::delete_view))
        .route("/arbeitsbereich", get(notiz::list))
        .route(
            "/notiz/neu",
            get(notiz::new_page)
                .merge(post(notiz::create).layer(DefaultBodyLimit::max(NOTE_LIMIT))),
        )
        .route("/notiz/{id}", get(notiz::page))
        .route(
            "/notiz/{id}/bearbeiten",
            get(notiz::edit_page).merge(post(notiz::save).layer(DefaultBodyLimit::max(NOTE_LIMIT))),
        )
        .route("/notiz/{id}/live", get(live::note))
        .route("/notiz/{id}/loeschen", post(notiz::delete))
        .route("/notiz/{id}/verlauf", get(notiz_verlauf::history))
        .route("/notiz/{id}/version/{number}", get(notiz_verlauf::version))
        .route(
            "/notiz/{id}/version/{number}/zuruecksetzen",
            post(notiz_verlauf::restore),
        )
        .route(
            "/notiz/{id}/version/{number}/loeschen",
            post(notiz_verlauf::delete),
        )
        .route(
            "/board/neu",
            get(boardseite::new_page).post(boardseite::create),
        )
        .route("/board/{id}", get(boardseite::page))
        .route("/board/{id}/live", get(live::board))
        .route("/board/{id}/name", post(boardseite::rename))
        .route("/board/{id}/loeschen", post(boardseite::delete))
        .route("/board/{id}/listen", post(boardseite::add_list))
        .route("/liste/{id}/name", post(boardseite::rename_list))
        .route("/liste/{id}/verschieben", post(boardseite::move_list))
        .route("/liste/{id}/loeschen", post(boardseite::delete_list))
        .route("/liste/{id}/karten", post(boardseite::add_card))
        .route(
            "/karte/{id}",
            get(karte::page).merge(post(karte::save).layer(DefaultBodyLimit::max(CARD_LIMIT))),
        )
        .route("/karte/{id}/live", get(live::card))
        .route(
            "/karte/{id}/kommentare",
            post(karte::add_comment).layer(DefaultBodyLimit::max(CARD_LIMIT)),
        )
        .route(
            "/karte/{id}/kommentare/{comment}",
            post(karte::edit_comment).layer(DefaultBodyLimit::max(CARD_LIMIT)),
        )
        .route(
            "/karte/{id}/kommentare/{comment}/loeschen",
            post(karte::delete_comment),
        )
        .route("/karte/{id}/termin", post(karte::due))
        .route("/karte/{id}/erledigt", post(karte::set_done))
        .route("/karte/{id}/verschieben", post(karte::move_to))
        .route("/karte/{id}/zustaendig", post(karte::assign))
        .route(
            "/karte/{id}/verknuepfen",
            get(verknuepfen::page).post(verknuepfen::set),
        )
        .route(
            "/karte/{id}/verknuepfen/suche",
            get(verknuepfen::hits).post(verknuepfen::search),
        )
        .route("/karte/{id}/checkliste", post(karte::add_check))
        .route("/karte/{id}/checkliste/{check}", post(karte::set_check))
        .route(
            "/karte/{id}/checkliste/{check}/loeschen",
            post(karte::delete_check),
        )
        .route("/karte/{id}/loeschen", post(karte::delete))
        .route("/static/{hash}/{name}", get(assets::serve))
        .route("/healthz", get(health))
        .route("/anmelden", get(auth::login_page).post(auth::login_submit))
        .route("/abmelden", post(auth::logout))
        .route("/einrichtung", get(setup::page).post(setup::submit))
        .route(
            "/entsperren",
            get(setup::unlock_page).post(setup::unlock_submit),
        )
        .route("/bereiche", get(bereiche::list).post(bereiche::create))
        .route("/bereiche/{id}", get(bereiche::detail))
        .route("/bereiche/{id}/name", post(bereiche::rename))
        .route("/bereiche/{id}/mitglieder", post(bereiche::add_member))
        .route(
            "/bereiche/{id}/mitglieder/{uid}",
            post(bereiche::member_action),
        )
        .route("/bereiche/{id}/verlassen", post(bereiche::leave))
        .route("/bereiche/{id}/ordner", post(ordner::create_in_space))
        .route("/bereiche/{id}/loeschen", post(bereiche::delete))
        .route("/bereiche/{id}/regeln", get(regeln::list))
        .route(
            "/bereiche/{id}/regeln/neu",
            get(regeln::new_page).post(regeln::create),
        )
        .route("/bereiche/{id}/regeln/anwenden", post(regeln::reapply))
        .route("/regeln/{id}", get(regeln::edit_page).post(regeln::update))
        .route("/regeln/{id}/loeschen", post(regeln::delete))
        .route("/eintrag/{id}/regeln", post(regeln::reapply_entry))
        .route("/eintrag/{id}/regelwahl", post(regel_konflikte::answer))
        .route(
            bestaetigen::PATH,
            get(bestaetigen::page).post(bestaetigen::submit),
        )
        .route("/konto", get(account::page))
        .route(
            "/konto/passwort",
            get(account::password_page).post(account::change_password),
        )
        .route("/konto/sitzung-beenden", post(account::end_session))
        .route("/konto/name", post(account::change_name))
        .route(
            "/konto/bild",
            post(account::avatar_upload).layer(DefaultBodyLimit::max(UPLOAD_LIMIT)),
        )
        .route("/konto/bild-entfernen", post(account::avatar_delete))
        .route("/bild/profil/{id}", get(upload::avatar))
        .route("/logo", get(upload::logo))
        .merge(admin_routes(&state))
        .fallback(pages::not_found)
        .layer(DefaultBodyLimit::max(FORM_LIMIT))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .merge(file_routes())
        .layer(middleware::from_fn_with_state(state.clone(), auth::gate))
        .layer(middleware::from_fn(auth::same_origin_guard))
        .layer(middleware::from_fn_with_state(state.clone(), access_guard))
        // Obergrenze für alles, auch die Schutzschichten; die Routen haben kürzere.
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            UPLOAD_TIMEOUT,
        ))
        .layer(middleware::from_fn_with_state(
            HeaderPolicy {
                hsts: state.config.tls != TlsMode::Off,
            },
            security_headers,
        ))
        .with_state(state)
}

/// Health-Endpunkt ohne Details. Im gesperrten Tresor-Modus ist der Dienst
/// gesund, wartet aber auf die Passphrase.
async fn health(State(state): State<Arc<AppState>>) -> (StatusCode, &'static str) {
    match state.store.any_db() {
        Some(db) if db.ping().await => (StatusCode::OK, "ok"),
        Some(_) => (StatusCode::SERVICE_UNAVAILABLE, "nicht bereit"),
        None if state.store.phase() == Phase::Locked => (StatusCode::OK, "gesperrt"),
        None => (StatusCode::OK, "einrichtung"),
    }
}

/// Prüft Netz, Proxy-Kopfzeilen und Host für jede Anfrage und protokolliert sie.
async fn access_guard(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() else {
        tracing::error!("Anfrage ohne Verbindungsinformation abgelehnt");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let start = Instant::now();

    let client = state.policy.log_address(peer.ip(), req.headers());
    let deny = |status: StatusCode, text: &'static str, reason: &str| {
        tracing::warn!(peer = %peer.ip(), client = %client, "{reason}");
        (status, text).into_response()
    };

    let res = match state.policy.check(peer.ip(), req.uri(), req.headers()) {
        Verdict::Allow(client) => {
            req.extensions_mut().insert(ClientIp(client));
            next.run(req).await
        }
        Verdict::DenyNetwork => deny(
            StatusCode::FORBIDDEN,
            "Zugriff verweigert",
            "Zugriff aus nicht erlaubtem Netz abgelehnt",
        ),
        Verdict::BadForwarding => deny(
            StatusCode::BAD_REQUEST,
            "Ungültige Anfrage",
            "Proxy-Anfrage ohne gültiges X-Forwarded-For abgelehnt",
        ),
        Verdict::BadHost => deny(
            StatusCode::BAD_REQUEST,
            "Ungültige Anfrage",
            "Anfrage mit nicht erlaubtem Host abgelehnt",
        ),
    };

    // Pfad per Debug-Format: Steuerzeichen werden maskiert (Log-Injection, ASVS 16.4).
    // Query-Strings werden bewusst nicht protokolliert.
    tracing::info!(
        client = %client,
        method = %method,
        path = ?path,
        status = res.status().as_u16(),
        ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        "Anfrage"
    );
    res
}
