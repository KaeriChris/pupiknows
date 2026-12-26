//! Katzalog – Hauptprozess.

mod ablage;
mod ablage_admin;
mod access;
mod account;
mod admin;
mod admin_backup;
mod aehnlich;
mod app;
mod assets;
mod auth;
mod backup;
mod bereiche;
mod bestaetigen;
mod blobs;
mod boards;
mod boardseite;
mod cards;
mod comments;
mod config;
mod conflicts;
mod db;
#[cfg(feature = "demo")]
mod demo;
mod devices;
mod diff;
mod download;
mod eintrag;
mod embedder;
mod entries;
mod extract;
mod fold;
mod folders;
#[cfg(test)]
mod fuzz;
mod headers;
mod health;
mod images;
mod karte;
mod keys;
mod links;
mod live;
mod lock;
mod markdown;
mod net;
mod notes;
mod notiz;
mod notiz_verlauf;
mod ordner;
mod pages;
mod parts;
mod password;
mod previews;
mod quota;
mod recent;
mod regel_konflikte;
mod regeln;
mod restore;
mod rules;
mod search;
mod server;
mod session;
mod setup;
mod similar;
mod slots;
mod spaces;
mod store;
mod suche;
mod tags;
mod tagseite;
mod text;
mod texts;
mod throttle;
mod tls;
mod token;
mod upload;
mod users;
mod vault;
mod verknuepfen;
mod views;

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use crate::{
    app::AppState,
    config::{APP_NAME, Config, Env, KeyMode, TlsMode},
    db::Db,
    keys::MasterKey,
    net::{AccessPolicy, SharedPolicy},
    store::{Phase, Store},
};

/// Abstand der Prüfungen des selbst signierten Zertifikats.
const CERT_CHECK: Duration = Duration::from_secs(24 * 60 * 60);
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    init_logging();
    let config = match Config::load(&Env) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("{e}");
            return ExitCode::FAILURE;
        }
    };

    match std::env::args().nth(1).as_deref() {
        None | Some("serve") => run(config, false),
        #[cfg(feature = "demo")]
        Some("demo") => run(config, true),
        Some("healthcheck") => health::probe(&config),
        Some("restore") => restore::run(
            &config,
            std::env::args_os().nth(2).as_deref().map(Path::new),
        ),
        Some(other) => {
            tracing::error!(arg = ?other, "Unbekannter Befehl (erlaubt: serve, healthcheck, restore)");
            ExitCode::FAILURE
        }
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_env("KB_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .init();
}

/// `demo`: leere DB mit Beispieldaten füllen (nur mit Feature `demo`).
fn run(config: Config, demo: bool) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "Laufzeitumgebung konnte nicht starten");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(serve(config, demo));
    // Ein laufendes Backup hält das Beenden nicht auf; Reste räumt der nächste Start weg.
    runtime.shutdown_timeout(Duration::from_secs(5));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "Server beendet mit Fehler");
            ExitCode::FAILURE
        }
    }
}

async fn serve(config: Config, demo: bool) -> std::io::Result<()> {
    let _lock = lock::take(&config.data_dir)?;
    if let Some(old) = backup::finish_restore(&config.data_dir)? {
        tracing::warn!(alt = %old.display(), "Unterbrochenes Einspielen eines Backups abgeschlossen");
    }
    if let Err(e) = backup::clean(&config.data_dir) {
        tracing::warn!(error = %e, "Reste eines abgebrochenen Backups nicht entfernt");
    }
    let blocked = if config.trust_gateway {
        Vec::new()
    } else {
        // Ohne Routing-Tabelle wüssten wir nicht, was zu sperren ist: nicht starten.
        let v4 = std::fs::read_to_string("/proc/net/route").map_err(|e| {
            std::io::Error::other(format!(
                "/proc/net/route nicht lesbar ({e}); Gateway-Sperre unmöglich"
            ))
        })?;
        let mut gws = net::default_gateways_v4(&v4);
        // IPv6 kann abgeschaltet sein, dann fehlt die Datei.
        if let Ok(v6) = std::fs::read_to_string("/proc/net/ipv6_route") {
            gws.extend(net::default_gateways_v6(&v6));
        }
        let clash = net::gateways_in_proxy_nets(&gws, &config.trusted_proxies);
        if !clash.is_empty() {
            return Err(std::io::Error::other(format!(
                "KB_TRUSTED_PROXIES enthält das Standard-Gateway {clash:?}. Darüber kann jeder \
                 Client als Proxy auftreten. Nur die Proxy-Adresse selbst eintragen"
            )));
        }
        gws
    };
    if !blocked.is_empty() {
        tracing::info!(
            gateways = ?blocked,
            "Standard-Gateway gesperrt (Portweiterleitung ohne echte Quelladresse wäre sonst \
             ein Umweg an der Erlaubnisliste vorbei; freigeben mit KB_TRUST_GATEWAY=true)"
        );
    }
    for n in config
        .allowed_networks
        .iter()
        .filter(|n| !config::is_private_net(n))
    {
        tracing::warn!(network = %n, "Öffentliches Netz in KB_ALLOWED_NETWORKS erlaubt");
    }
    let extras = access::load(&config.data_dir, &config).map_err(std::io::Error::other)?;
    for n in extras
        .networks
        .iter()
        .filter(|n| !config::is_private_net(n))
    {
        tracing::warn!(network = %n, "Öffentliches Netz aus der Einrichtung erlaubt");
    }
    let base_policy = AccessPolicy::new(
        config.allowed_networks.clone(),
        config.trusted_proxies.clone(),
        config.trusted_hosts.clone(),
        blocked,
    )
    .proxy_only(config.tls == TlsMode::Off);
    let policy = SharedPolicy::new(base_policy.with_extras(&extras.networks, &extras.hosts));
    tracing::info!(
        version = VERSION,
        listen = %config.listen,
        data_dir = %config.data_dir.display(),
        allowed_networks = ?config.allowed_networks,
        trusted_proxies = ?config.trusted_proxies,
        trusted_hosts = ?config.trusted_hosts,
        extra_networks = ?extras.networks,
        extra_hosts = ?extras.hosts,
        "{APP_NAME} startet"
    );
    let extractor = check_sandbox().await?;
    let tls = setup_tls(&config, &extras.hosts).await?;
    let store = open_store(&config, demo).await?;
    password::warm_up();
    let listener = TcpListener::bind(config.listen).await?;
    let max = config.max_connections;
    let needs_wizard = store.phase() == Phase::Setup;
    let live = Arc::new(live::Live::new(max));
    let state = Arc::new(AppState {
        recent: recent::Recent::default(),
        live: live.clone(),
        config,
        policy: policy.clone(),
        base_policy,
        extras: std::sync::RwLock::new(extras),
        store,
        throttle: throttle::Throttle::default(),
        extractor,
        embedder: embedder::Embedder::locate()?,
        backups: admin_backup::Jobs::default(),
        wizard: if needs_wizard {
            setup::Wizard::new()
        } else {
            setup::Wizard::idle()
        },
    });
    tokio::spawn(recent::expire(state.clone()));
    tokio::spawn(similar::keep_filled(state.clone()));
    server::serve(listener, app::router(state), policy, tls, max, async move {
        server::shutdown_signal().await;
        live.stop();
    })
    .await
}

/// Öffnet die DB (Schlüsseldatei) oder bereitet den Tresor-Modus vor.
async fn open_store(config: &Config, demo: bool) -> std::io::Result<Store> {
    let data_dir = config.data_dir.clone();
    let path = match &config.key_mode {
        KeyMode::File(p) => p.clone(),
        KeyMode::Passphrase if demo => {
            return Err(std::io::Error::other(
                "Demo-Modus braucht KB_MASTER_KEY_FILE (wird angelegt, falls es fehlt)",
            ));
        }
        KeyMode::Passphrase => {
            let has_db = db::db_path(&data_dir).exists();
            let has_vault = vault::path(&data_dir).exists();
            return match (has_db, has_vault) {
                (true, true) => {
                    tracing::warn!(
                        "Tresor-Modus: gesperrt, bitte im Browser unter /entsperren die Passphrase eingeben"
                    );
                    Ok(Store::locked())
                }
                (false, false) => Ok(Store::setup(None)),
                (true, false) => Err(std::io::Error::other(
                    "Tresor-Modus: Datenbank vorhanden, aber /data/db/vault fehlt. Ohne diese \
                     Datei lässt sich die DB nicht öffnen; aus dem Backup zurückholen",
                )),
                (false, true) => Err(std::io::Error::other(
                    "Tresor-Modus: /data/db/vault vorhanden, aber keine Datenbank. Datei prüfen \
                     und entfernen, falls die Einrichtung neu beginnen soll",
                )),
            };
        }
    };
    let db = tokio::task::spawn_blocking(move || {
        #[cfg(feature = "demo")]
        if demo {
            demo::ensure_key(&path)?;
        }
        let key = MasterKey::from_file(&path).map_err(std::io::Error::other)?;
        Db::open(&data_dir, &key).map_err(std::io::Error::other)
    })
    .await
    .map_err(std::io::Error::other)??;
    #[cfg(feature = "demo")]
    if demo {
        tracing::warn!("DEMO-MODUS: bekannte Passwörter, nie mit echten Daten benutzen");
        if !demo::seed(&db).await.map_err(std::io::Error::other)? {
            return Err(std::io::Error::other(
                "Demo-Modus: Datenbank hat eigene Konten, kein Demo-Bestand",
            ));
        }
        {
            for (user, _, pw, _) in demo::ACCOUNTS {
                tracing::warn!("Demo-Konto: {user} / {pw}");
            }
        }
    }
    let store = Store::setup(None);
    setup::activate(&store, db.with_quota(config.quota))
        .await
        .map_err(std::io::Error::other)?;
    Ok(store)
}

async fn setup_tls(
    config: &Config,
    extra_hosts: &[String],
) -> std::io::Result<Option<tls::SharedAcceptor>> {
    let mut own = None;
    let tls = match &config.tls {
        TlsMode::Off => {
            tracing::warn!("HTTPS aus: nur HTTP hinter eingetragenem Reverse Proxy");
            return Ok(None);
        }
        TlsMode::SelfSigned => {
            let dir = config.data_dir.join("tls");
            let mut hosts = config.trusted_hosts.clone();
            hosts.extend(extra_hosts.iter().cloned());
            own = Some((dir.clone(), hosts.clone()));
            tokio::task::spawn_blocking(move || tls::self_signed(&dir, &hosts))
                .await
                .map_err(std::io::Error::other)?
        }
        TlsMode::Files { cert, key } => tls::load(&tls::CertFiles {
            cert: cert.clone(),
            key: key.clone(),
        }),
    }
    .map_err(std::io::Error::other)?;
    tracing::info!(
        sha256 = %tls.fingerprint,
        "HTTPS aktiv (TLS 1.3). Fingerabdruck beim ersten Aufruf im Browser vergleichen"
    );
    let acceptor = tls::SharedAcceptor::new(&tls);
    if let Some((dir, hosts)) = own {
        tokio::spawn(renew_daily(acceptor.clone(), tls.fingerprint, dir, hosts));
    }
    Ok(Some(acceptor))
}

/// Prüft das selbst signierte Zertifikat täglich, damit es auch bei langer
/// Laufzeit ohne Neustart nicht abläuft.
async fn renew_daily(
    acceptor: tls::SharedAcceptor,
    mut fingerprint: String,
    dir: PathBuf,
    hosts: Vec<String>,
) {
    loop {
        tokio::time::sleep(CERT_CHECK).await;
        let (a, f, d, h) = (
            acceptor.clone(),
            fingerprint.clone(),
            dir.clone(),
            hosts.clone(),
        );
        match tokio::task::spawn_blocking(move || tls::renew(&a, &f, &d, &h)).await {
            Ok(Ok(None)) => {}
            Ok(Ok(Some(new))) => {
                tracing::warn!(
                    sha256 = %new,
                    "Zertifikat erneuert. Der Browser warnt einmal, dabei den Fingerabdruck vergleichen"
                );
                fingerprint = new;
            }
            Ok(Err(e)) => tracing::error!(error = %e, "Zertifikat nicht erneuert, morgen erneut"),
            Err(e) => tracing::error!(error = %e, "Zertifikat nicht geprüft"),
        }
    }
}

/// Startet nur, wenn der Hilfsprozess für Dateien wirklich eingesperrt ist.
async fn check_sandbox() -> std::io::Result<extract::Extractor> {
    let extractor = extract::Extractor::locate()?;
    match extractor.self_check().await {
        Ok(status) => {
            tracing::info!(%status, "Hilfsprozess-Sandbox geprüft");
            if status.contains("landlock=unavailable") {
                tracing::warn!("Kernel ohne Landlock: Dateizugriff nur per Seccomp gesperrt");
            }
            Ok(extractor)
        }
        Err(e) => Err(std::io::Error::other(e)),
    }
}
