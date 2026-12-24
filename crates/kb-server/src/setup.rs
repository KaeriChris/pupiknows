//! Einrichtungs-Assistent und Entsperren im Tresor-Modus.
//!
//! Sechs Schritte: 1) Einmal-Code aus dem Container-Log, 2) Untertitel,
//! 3) Admin-Konto, 4) erlaubte Netze und Hostnamen, 5) Schlüssel-Modus,
//! 6) Zusammenfassung. Erst der letzte Schritt schreibt etwas; bis dahin liegt
//! alles nur im Speicher. Es gibt nie ein Standard-Konto (ASVS 6.3.2).

use std::{
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Extension, Form,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::{
    access,
    app::{AppState, ClientIp},
    auth,
    config::{Config, KeyMode, TlsMode},
    db::{self, Db},
    devices,
    keys::MasterKey,
    pages::{self, Layout},
    password, session,
    store::{Phase, Store},
    throttle::{self, Key},
    token, users,
    vault::{self, Vault},
};

/// Cookie des laufenden Assistenten.
const COOKIE: &str = "__Host-kb_setup";
/// Ein angefangener Assistent verfällt nach einer Stunde.
const WIZARD_TTL: Duration = Duration::from_secs(60 * 60);
/// Zeichen des Einmal-Codes: ohne leicht verwechselbare (0/O, 1/I/L).
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789!";

/// Schritte nach dem Einmal-Code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// 2) Untertitel.
    Subtitle,
    /// 3) Admin-Konto.
    Admin,
    /// 4) Netze und Hostnamen.
    Network,
    /// 5) Schlüssel-Modus.
    Key,
    /// 6) Zusammenfassung.
    Summary,
}

impl Step {
    /// Nummer für die Anzeige (1 ist der Code).
    pub fn number(self) -> u8 {
        match self {
            Self::Subtitle => 2,
            Self::Admin => 3,
            Self::Network => 4,
            Self::Key => 5,
            Self::Summary => 6,
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Subtitle => Self::Admin,
            Self::Admin => Self::Network,
            Self::Network => Self::Key,
            Self::Key | Self::Summary => Self::Summary,
        }
    }

    fn back(self) -> Self {
        match self {
            Self::Subtitle | Self::Admin => Self::Subtitle,
            Self::Network => Self::Admin,
            Self::Key => Self::Network,
            Self::Summary => Self::Key,
        }
    }
}

/// Entwurf des Admin-Kontos (Passwort nur als Hash).
#[derive(Debug, Clone)]
pub struct AdminDraft {
    /// Benutzername.
    pub username: String,
    /// Anzeigename.
    pub display_name: String,
    hash: String,
}

/// Laufender Assistent eines Browsers.
#[derive(Debug)]
struct Run {
    token_hash: [u8; 32],
    csrf: String,
    started: Instant,
    step: Step,
    subtitle: Option<String>,
    admin: Option<AdminDraft>,
    vault: Option<(Vault, MasterKey)>,
    extras: Option<access::Extras>,
}

/// Zustand der Einrichtung (ein Assistent zur Zeit).
#[derive(Debug)]
pub struct Wizard {
    inner: Mutex<WizardInner>,
}

#[derive(Debug)]
struct WizardInner {
    code: Zeroizing<String>,
    run: Option<Run>,
}

/// Neuer Einmal-Code (rund 59 Bit). Ohne Zufall gibt es keinen Code: ein leerer
/// Code wird nie angenommen.
fn new_code() -> Zeroizing<String> {
    let Ok(raw) = token::random32() else {
        tracing::error!("Kein Zufall verfügbar: Einrichtungs-Code kann nicht erzeugt werden");
        return Zeroizing::new(String::new());
    };
    let mut s = Zeroizing::new(String::with_capacity(14));
    // 31 statt 32 Zeichen im Alphabet: das letzte ('!') wird nie benutzt,
    // deshalb Ablehnung statt Modulo (gleichverteilt).
    for b in raw.iter().map(|b| b & 0x1f).filter(|b| *b < 31).take(12) {
        if s.len() == 4 || s.len() == 9 {
            s.push('-');
        }
        s.push(char::from(
            CODE_ALPHABET.get(usize::from(b)).copied().unwrap_or(b'A'),
        ));
    }
    s
}

fn normalize_code(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(32)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

impl Wizard {
    /// Ohne Code (App ist schon eingerichtet oder gesperrt).
    pub fn idle() -> Self {
        Self {
            inner: Mutex::new(WizardInner {
                code: Zeroizing::new(String::new()),
                run: None,
            }),
        }
    }

    /// Neuer Assistent mit frischem Code; der Code wird ins Log geschrieben.
    pub fn new() -> Self {
        let code = new_code();
        log_code(&code);
        Self {
            inner: Mutex::new(WizardInner { code, run: None }),
        }
    }
}

fn log_code(code: &str) {
    if code.is_empty() {
        return;
    }
    tracing::warn!(
        "Einrichtungs-Code: {code}  (im Browser unter /einrichtung eingeben; gilt bis zum \
         Abschluss der Einrichtung oder bis zum Neustart)"
    );
}

/// Alle Formularfelder des Assistenten (je Schritt nur ein Teil davon).
#[derive(Deserialize, Default)]
pub struct SetupForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    subtitle: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    password: Zeroizing<String>,
    #[serde(default)]
    password2: Zeroizing<String>,
    #[serde(default)]
    passphrase: Zeroizing<String>,
    #[serde(default)]
    passphrase2: Zeroizing<String>,
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    networks: String,
    #[serde(default)]
    hosts: String,
}

impl std::fmt::Debug for SetupForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupForm")
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

/// Was die Seite eines Schritts anzeigt.
#[derive(Debug, Default)]
pub struct View {
    /// Aktueller Schritt; `None` = Code-Eingabe.
    pub step: Option<Step>,
    /// CSRF-Token des Assistenten.
    pub csrf: String,
    /// Fehlermeldung.
    pub error: Option<String>,
    /// Untertitel-Entwurf.
    pub subtitle: String,
    /// Untertitel fest per `KB_SUBTITLE`.
    pub subtitle_locked: bool,
    /// Admin-Name (Formular und Zusammenfassung).
    pub username: String,
    /// Anzeigename.
    pub display_name: String,
    /// Netze, Hostnamen, Proxys und HTTPS für Schritt 4.
    pub network: Vec<(&'static str, String)>,
    /// Adresse dieses Browsers.
    pub client_ip: String,
    /// Tresor-Modus aktiv.
    pub passphrase_mode: bool,
    /// Passphrase wurde schon gesetzt (in diesem Lauf oder früher).
    pub passphrase_set: bool,
    /// Pfad der Schlüsseldatei.
    pub key_file: String,
    /// Zusätzliche Netze (eine Zeile pro Eintrag).
    pub extra_networks: String,
    /// Zusätzliche Hostnamen (eine Zeile pro Eintrag).
    pub extra_hosts: String,
}

fn network_rows(config: &Config) -> Vec<(&'static str, String)> {
    let join = |v: Vec<String>| {
        if v.is_empty() {
            "keine".to_owned()
        } else {
            v.join(", ")
        }
    };
    vec![
        (
            "Feste Netze",
            join(
                config
                    .allowed_networks
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            ),
        ),
        (
            "Feste Hostnamen",
            join(
                ["localhost und IP-Adressen".to_owned()]
                    .into_iter()
                    .chain(config.trusted_hosts.iter().cloned())
                    .collect(),
            ),
        ),
        (
            "Reverse Proxys",
            join(
                config
                    .trusted_proxies
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            ),
        ),
        (
            "HTTPS",
            match &config.tls {
                TlsMode::SelfSigned => "eingebaut, selbst signiert".to_owned(),
                TlsMode::Files { .. } => "eingebaut, eigenes Zertifikat".to_owned(),
                TlsMode::Off => "über den Reverse Proxy".to_owned(),
            },
        ),
    ]
}

fn view_for(state: &AppState, run: Option<&Run>, client: IpAddr) -> View {
    let cfg = &state.config;
    let mut v = View {
        subtitle_locked: cfg.subtitle.is_some(),
        network: network_rows(cfg),
        client_ip: client.to_string(),
        passphrase_mode: cfg.key_mode == KeyMode::Passphrase,
        key_file: match &cfg.key_mode {
            KeyMode::File(p) => p.display().to_string(),
            KeyMode::Passphrase => String::new(),
        },
        ..View::default()
    };
    if let Some(r) = run {
        v.step = Some(r.step);
        v.csrf.clone_from(&r.csrf);
        v.subtitle = cfg
            .subtitle
            .clone()
            .or_else(|| r.subtitle.clone())
            .unwrap_or_default();
        if let Some(a) = &r.admin {
            v.username.clone_from(&a.username);
            v.display_name.clone_from(&a.display_name);
        }
        v.passphrase_set = r.vault.is_some() || state.store.setup_db().is_some();
        let extras = r.extras.clone().unwrap_or_else(|| state.extras());
        v.extra_networks = extras.networks_text();
        v.extra_hosts = extras.hosts_text();
    }
    v
}

/// Passt der Cookie zum laufenden Assistenten und ist er noch gültig?
fn active_run<'a>(inner: &'a mut WizardInner, headers: &HeaderMap) -> Option<&'a mut Run> {
    let cookie = session::cookie_value(headers, COOKIE)?;
    let raw = token::unhex32(&cookie)?;
    let hash = token::sha256(&raw);
    let expired = inner
        .run
        .as_ref()
        .is_some_and(|r| r.started.elapsed() > WIZARD_TTL);
    if expired {
        inner.run = None;
    }
    inner
        .run
        .as_mut()
        .filter(|r| token::ct_eq(&r.token_hash, &hash))
}

/// Seite des Assistenten.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
) -> Response {
    if state.store.phase() != Phase::Setup {
        return Redirect::to("/").into_response();
    }
    let mut inner = state.wizard.inner.lock().await;
    let run = active_run(&mut inner, &headers);
    let view = view_for(&state, run.as_deref(), ip);
    drop(inner);
    pages::setup(Layout::bare(&state), view, StatusCode::OK)
}

/// Formular des Assistenten.
pub async fn submit(
    State(state): State<Arc<AppState>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    if state.store.phase() != Phase::Setup {
        return Redirect::to("/").into_response();
    }
    let mut inner = state.wizard.inner.lock().await;
    if active_run(&mut inner, &headers).is_none() {
        return check_code(&state, &mut inner, ip, &form);
    }
    let Some(run) = active_run(&mut inner, &headers) else {
        return Redirect::to("/einrichtung").into_response();
    };
    if !token::ct_eq(run.csrf.as_bytes(), form.csrf.as_bytes()) {
        drop(inner);
        return pages::csrf_failed(&state);
    }
    if form.action == "back" {
        run.step = run.step.back();
        return Redirect::to("/einrichtung").into_response();
    }
    let error = match run.step {
        Step::Subtitle => step_subtitle(&state, run, &form),
        Step::Admin => step_admin(run, &form).await,
        Step::Network => access::parse_form(&form.networks, &form.hosts, &state.config)
            .map(|e| run.extras = Some(e)),
        Step::Key => step_key(&state, run, &form).await,
        Step::Summary => {
            if form.action != "finish" {
                Err("Bitte „Einrichtung abschließen“ wählen.".to_owned())
            } else {
                return finish(&state, &mut inner, ip, &headers).await;
            }
        }
    };
    match error {
        Ok(()) => {
            run.step = run.step.next();
            Redirect::to("/einrichtung").into_response()
        }
        Err(msg) => {
            let mut view = view_for(&state, Some(run), ip);
            view.error = Some(msg);
            if run.step == Step::Network {
                view.extra_networks = form.networks.chars().take(4096).collect();
                view.extra_hosts = form.hosts.chars().take(4096).collect();
            }
            if run.step == Step::Admin {
                view.username = form.username.chars().take(64).collect();
                view.display_name = form.display_name.chars().take(64).collect();
            }
            drop(inner);
            pages::setup(Layout::bare(&state), view, StatusCode::UNPROCESSABLE_ENTITY)
        }
    }
}

fn check_code(state: &AppState, inner: &mut WizardInner, ip: IpAddr, form: &SetupForm) -> Response {
    let keys = Key::client("setup-ip", ip);
    let fail_view = |msg: String| {
        let mut v = view_for(state, None, ip);
        v.error = Some(msg);
        v
    };
    let begun = match state.throttle.begin(&keys) {
        Ok(t) => t,
        Err(wait) => {
            let msg = format!(
                "Zu viele Fehlversuche. Bitte in {} erneut versuchen.",
                throttle::human(wait)
            );
            return pages::setup(
                Layout::bare(state),
                fail_view(msg),
                StatusCode::TOO_MANY_REQUESTS,
            );
        }
    };
    let given = normalize_code(&form.code);
    let expected = normalize_code(&inner.code);
    if expected.is_empty() || !token::ct_eq(given.as_bytes(), expected.as_bytes()) {
        tracing::warn!(client = %ip, "Falscher Einrichtungs-Code");
        return pages::setup(
            Layout::bare(state),
            fail_view("Der Code stimmt nicht. Er steht im Log des Containers.".into()),
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }
    state.throttle.succeeded(begun, &keys, &[]);
    let (Ok(raw), Ok(csrf)) = (token::random32(), token::random32()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if inner.run.is_some() {
        tracing::warn!(client = %ip, "Laufender Einrichtungs-Assistent wurde ersetzt");
    }
    inner.run = Some(Run {
        token_hash: token::sha256(&raw),
        csrf: token::hex(&csrf),
        started: Instant::now(),
        step: Step::Subtitle,
        subtitle: None,
        admin: None,
        vault: None,
        extras: None,
    });
    tracing::info!(client = %ip, "Einrichtungs-Code akzeptiert");
    let mut res = Redirect::to("/einrichtung").into_response();
    let ttl = i64::try_from(WIZARD_TTL.as_secs()).unwrap_or(3600);
    if let Some(v) = session::set_cookie(COOKIE, &token::hex(&raw), ttl) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res
}

fn step_subtitle(state: &AppState, run: &mut Run, form: &SetupForm) -> Result<(), String> {
    if state.config.subtitle.is_some() {
        return Ok(());
    }
    let s = form.subtitle.trim();
    if s.is_empty() {
        run.subtitle = None;
        return Ok(());
    }
    if s.chars().count() > crate::config::MAX_SUBTITLE_CHARS
        || s.chars().any(crate::text::is_hidden)
    {
        return Err("Der Untertitel darf höchstens 80 Zeichen ohne Steuerzeichen haben.".into());
    }
    run.subtitle = Some(s.to_owned());
    Ok(())
}

async fn step_admin(run: &mut Run, form: &SetupForm) -> Result<(), String> {
    let username = users::normalize_username(&form.username).ok_or(
        "Benutzername: 3 bis 32 Zeichen aus a–z, 0–9, Punkt, Unterstrich und Bindestrich.",
    )?;
    let display_name = if form.display_name.trim().is_empty() {
        username.clone()
    } else {
        users::normalize_display_name(&form.display_name)
            .ok_or("Anzeigename: 1 bis 64 Zeichen ohne Steuerzeichen.")?
    };
    password::check_new(&form.password, &form.password2, &username)
        .map_err(|w| w.message().to_owned())?;
    let hash = password::hash(form.password.clone())
        .await
        .map_err(|e| e.to_string())?;
    run.admin = Some(AdminDraft {
        username,
        display_name,
        hash,
    });
    Ok(())
}

async fn step_key(state: &AppState, run: &mut Run, form: &SetupForm) -> Result<(), String> {
    if state.config.key_mode != KeyMode::Passphrase {
        return Ok(());
    }
    // Schon vorhanden (z. B. Einrichtung nach Absturz fortgesetzt): nichts zu tun.
    if state.store.setup_db().is_some() {
        return Ok(());
    }
    if run.vault.is_some() && form.passphrase.is_empty() {
        return Ok(());
    }
    vault::check_new(&form.passphrase, &form.passphrase2).map_err(str::to_owned)?;
    if form.confirm != "yes" {
        return Err("Bitte bestätigen, dass die Passphrase sicher notiert ist.".into());
    }
    let v = Vault::generate().map_err(|e| e.to_string())?;
    let key = v
        .derive(form.passphrase.clone())
        .await
        .map_err(|e| e.to_string())?;
    run.vault = Some((v, key));
    Ok(())
}

/// Schreibt alles in einem Rutsch und meldet den Admin an.
async fn finish(
    state: &AppState,
    inner: &mut WizardInner,
    ip: IpAddr,
    headers: &HeaderMap,
) -> Response {
    let Some(run) = inner.run.take() else {
        return Redirect::to("/einrichtung").into_response();
    };
    let Some(admin) = run.admin.clone() else {
        inner.run = Some(Run {
            step: Step::Admin,
            ..run
        });
        return Redirect::to("/einrichtung").into_response();
    };
    let db = match open_for_finish(state, &run).await {
        Ok(db) => db,
        Err(msg) => {
            tracing::error!(error = %msg, "Einrichtung: Datenbank nicht verfügbar");
            inner.run = Some(Run {
                step: Step::Key,
                ..run
            });
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if let Some(extras) = &run.extras
        && let Err(e) = access::save(&state.config.data_dir, extras)
    {
        tracing::error!(error = %e, "Netze und Hostnamen nicht gespeichert");
        // Wie unten: im Tresor-Modus existiert die DB jetzt, offen halten.
        state.store.set_setup(db);
        inner.run = Some(run);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let subtitle = run.subtitle.clone();
    let ip_text = ip.to_string();
    let ua = session::clean_user_agent(headers);
    let result = db
        .call(move |c| {
            let tx = c.transaction()?;
            if users::count(&tx)? > 0 {
                return Ok(None);
            }
            let id = users::create(&tx, &admin.username, &admin.display_name, &admin.hash, true)?;
            db::meta_set(&tx, "subtitle", subtitle.as_deref())?;
            db::meta_set(&tx, "setup_completed_at", Some(&token::now().to_string()))?;
            users::record_attempt(&tx, id, &ip_text, true)?;
            let tok = session::create(&tx, id, &ip_text, &ua)?;
            let device = devices::remember(&tx, id, None)?;
            tx.commit()?;
            Ok(Some((tok, device)))
        })
        .await;
    let (tok, device) = match result {
        Ok(Some(new)) => new,
        Ok(None) => {
            // Jemand war schneller (sollte wegen der Sperre nie passieren).
            state.store.set_ready(db);
            return Redirect::to("/anmelden").into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, "Einrichtung konnte nicht gespeichert werden");
            // Im Tresor-Modus existiert die DB jetzt: offen halten, damit ein
            // zweiter Versuch sie nutzt statt an „existiert bereits“ zu scheitern.
            state.store.set_setup(db);
            inner.run = Some(run);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if let Some(extras) = run.extras.clone() {
        tracing::info!(networks = ?extras.networks, hosts = ?extras.hosts, "Netze und Hostnamen ergänzt");
        state.apply_extras(extras);
    }
    state.store.set_stored_subtitle(run.subtitle.clone());
    state.store.set_ready(db);
    tracing::info!(client = %ip, "Einrichtung abgeschlossen, Admin angemeldet");
    let res = auth::with_session_cookie(Redirect::to("/").into_response(), &tok, state);
    let mut res = auth::with_device_cookie(res, &device);
    if let Some(v) = session::clear_cookie(COOKIE) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res
}

async fn open_for_finish(state: &AppState, run: &Run) -> Result<Db, String> {
    if let Some(db) = state.store.setup_db() {
        return Ok(db);
    }
    let Some((v, key)) = &run.vault else {
        return Err("Tresor-Passphrase fehlt".into());
    };
    let data_dir = state.config.data_dir.clone();
    let v = v.clone();
    let key = key.clone();
    tokio::task::spawn_blocking(move || create_vault_db(&data_dir, &v, &key))
        .await
        .map_err(|e| e.to_string())?
        .map(|db| db.with_quota(state.config.quota))
}

/// Legt im Tresor-Modus Tresor-Datei und DB an. Gibt es die DB schon, wird
/// abgebrochen statt überschrieben.
fn create_vault_db(data_dir: &Path, v: &Vault, key: &MasterKey) -> Result<Db, String> {
    if db::db_path(data_dir).exists() {
        return Err("Datenbank existiert bereits".into());
    }
    db::create_private_dir(&data_dir.join("db")).map_err(|e| e.to_string())?;
    let vault_file = vault::path(data_dir);
    v.save_new(&vault_file).map_err(|e| e.to_string())?;
    Db::open(data_dir, key).map_err(|e| {
        // Ohne DB ist die Tresor-Datei wertlos; aufräumen, damit ein neuer Versuch geht.
        let _ = std::fs::remove_file(&vault_file);
        e.to_string()
    })
}

/// Formular zum Entsperren.
#[derive(Deserialize)]
pub struct UnlockForm {
    passphrase: Zeroizing<String>,
}

impl std::fmt::Debug for UnlockForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UnlockForm(***)")
    }
}

/// Seite „Entsperren“.
pub async fn unlock_page(State(state): State<Arc<AppState>>) -> Response {
    if state.store.phase() != Phase::Locked {
        return Redirect::to("/").into_response();
    }
    pages::unlock(Layout::bare(&state), None, StatusCode::OK)
}

/// Passphrase prüfen und DB öffnen.
pub async fn unlock_submit(
    State(state): State<Arc<AppState>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Form(form): Form<UnlockForm>,
) -> Response {
    if state.store.phase() != Phase::Locked {
        return Redirect::to("/").into_response();
    }
    // Die Passphrase gilt für alle, also zählen auch alle Fehlversuche zusammen.
    let mut keys = Key::client("unlock-ip", ip);
    keys.push(Key::shared("unlock".into()));
    let begun = match state.throttle.begin(&keys) {
        Ok(t) => t,
        Err(wait) => {
            let msg = format!(
                "Zu viele Fehlversuche. Bitte in {} erneut versuchen.",
                throttle::human(wait)
            );
            return pages::unlock(
                Layout::bare(&state),
                Some(&msg),
                StatusCode::TOO_MANY_REQUESTS,
            );
        }
    };
    if form.passphrase.len() > password::MAX_BYTES {
        return pages::unlock(
            Layout::bare(&state),
            Some("Passphrase ist falsch."),
            StatusCode::UNAUTHORIZED,
        );
    }
    // In einem eigenen Task: Nach einem Update kann das Öffnen länger dauern als
    // eine Anfrage darf. Es läuft dann trotzdem zu Ende.
    let unlock = tokio::spawn({
        let state = state.clone();
        async move {
            let res = try_unlock(&state, form.passphrase).await;
            match &res {
                Ok(()) => {
                    state.throttle.succeeded(begun, &keys, &[]);
                    tracing::info!(client = %ip, "Tresor entsperrt");
                }
                Err(UnlockError::Wrong) => {
                    tracing::warn!(client = %ip, "Falsche Tresor-Passphrase");
                }
                Err(UnlockError::Other(e)) => {
                    tracing::error!(error = %e, "Entsperren fehlgeschlagen");
                }
            }
            res
        }
    });
    match tokio::time::timeout(UNLOCK_WAIT, unlock).await {
        Ok(Ok(Ok(()))) => Redirect::to("/").into_response(),
        Ok(Ok(Err(UnlockError::Wrong))) => pages::unlock(
            Layout::bare(&state),
            Some("Passphrase ist falsch."),
            StatusCode::UNAUTHORIZED,
        ),
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(_) => pages::unlock(
            Layout::bare(&state),
            Some(
                "Das dauert länger als sonst, zum Beispiel nach einem Update. Es läuft im \
                 Hintergrund weiter. Bitte in ein paar Minuten die Startseite öffnen.",
            ),
            StatusCode::ACCEPTED,
        ),
    }
}

/// So lange wartet die Antwort auf das Entsperren; muss kürzer sein als das
/// Zeitlimit einer Anfrage.
const UNLOCK_WAIT: Duration = Duration::from_secs(20);

enum UnlockError {
    Wrong,
    Other(String),
}

async fn try_unlock(state: &AppState, passphrase: Zeroizing<String>) -> Result<(), UnlockError> {
    let data_dir = state.config.data_dir.clone();
    let v = Vault::load(&vault::path(&data_dir)).map_err(|e| UnlockError::Other(e.to_string()))?;
    let key = v
        .derive(passphrase)
        .await
        .map_err(|e| UnlockError::Other(e.to_string()))?;
    // Zwei gleichzeitige richtige Eingaben dürfen nicht zweimal öffnen.
    let mut wizard = state.wizard.inner.lock().await;
    if state.store.phase() != Phase::Locked {
        return Ok(());
    }
    let opened = tokio::task::spawn_blocking(move || Db::open(&data_dir, &key))
        .await
        .map_err(|e| UnlockError::Other(e.to_string()))?;
    let db = match opened {
        Ok(db) => db,
        Err(db::DbError::WrongKey) => return Err(UnlockError::Wrong),
        Err(e) => return Err(UnlockError::Other(e.to_string())),
    };
    let needs_setup = activate(&state.store, db.with_quota(state.config.quota))
        .await
        .map_err(|e| UnlockError::Other(e.to_string()))?;
    if needs_setup {
        // Einrichtung wurde nach dem Anlegen des Tresors unterbrochen: neuer Code.
        wizard.code = new_code();
        log_code(&wizard.code);
    }
    Ok(())
}

/// Lädt Einstellungen aus einer offenen DB und wählt „Einrichtung“ oder „bereit“.
/// Liefert `true`, wenn noch kein Konto existiert.
pub async fn activate(store: &Store, db: Db) -> Result<bool, db::DbError> {
    let (count, subtitle, logo) = db
        .call(|c| {
            Ok((
                users::count(c)?,
                db::meta_get(c, "subtitle")?,
                crate::images::logo_version(c)?,
            ))
        })
        .await?;
    store.set_stored_subtitle(subtitle);
    store.set_logo_version(logo);
    // Dateiablage mit der DB abgleichen (z. B. nach einem Absturz).
    match crate::entries::sweep(&db).await {
        Ok(done) => {
            if done.removed > 0 {
                tracing::info!(entfernt = done.removed, "Dateiablage aufgeräumt");
            }
            if done.waiting > 0 {
                tracing::warn!(
                    dateien = done.waiting,
                    "In der Ablage liegen Dateien, die die Datenbank nicht kennt. Sie bleiben 30 Tage, falls die Datenbank eine ältere Kopie ist"
                );
            }
        }
        Err(e) => tracing::error!(error = %e, "Dateiablage: Aufräumen fehlgeschlagen"),
    }
    if count == 0 {
        store.set_setup(db);
        Ok(true)
    } else {
        store.set_ready(db);
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_random_and_well_formed() {
        let a = new_code();
        let b = new_code();
        assert_ne!(*a, *b);
        assert_eq!(a.len(), 14);
        assert_eq!(a.matches('-').count(), 2);
        assert!(!a.contains('!'));
        assert!(
            a.chars()
                .filter(|c| *c != '-')
                .all(|c| CODE_ALPHABET.contains(&(c as u8)))
        );
    }

    #[test]
    fn code_input_is_forgiving() {
        assert_eq!(normalize_code(" abcd-efgh jkmn "), "ABCDEFGHJKMN");
    }

    #[test]
    fn steps_walk_forward_and_back() {
        let mut s = Step::Subtitle;
        let mut seen = vec![s.number()];
        while s != Step::Summary {
            s = s.next();
            seen.push(s.number());
        }
        assert_eq!(seen, vec![2, 3, 4, 5, 6]);
        assert_eq!(Step::Summary.back(), Step::Key);
        assert_eq!(Step::Subtitle.back(), Step::Subtitle);
    }

    #[test]
    fn vault_db_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::generate().unwrap();
        let k = MasterKey::from_derived(&[9u8; 32]);
        let db = create_vault_db(dir.path(), &v, &k).unwrap();
        drop(db);
        assert!(vault::path(dir.path()).exists());
        assert!(create_vault_db(dir.path(), &v, &k).is_err());
    }
}
