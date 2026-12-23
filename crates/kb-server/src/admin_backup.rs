//! Verwaltung der Backups: erstellen, prüfen, herunterladen.
//!
//! Einspielen geht nur auf dem Server ([`crate::restore`]). Die Seite zeigt nur
//! Zeitpunkte, Größen und Anzahlen, nie Namen oder Inhalte.

use std::{
    fs::File,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use askama::Template;
use axum::{
    Extension, Form,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    backup::{self, BackupError, Condition, Info, Progress, Report},
    blobs::BlobError,
    config::KeyMode,
    db::{self, Db},
    download,
    eintrag::{self, human_size},
    entries,
    pages::{self, Layout},
    session::Current,
    vault,
};

/// So oft lädt die Seite neu, solange etwas läuft (Sekunden).
const REFRESH: &str = "3";

/// Laufender und letzter Auftrag. Es läuft höchstens einer.
#[derive(Debug, Default)]
pub struct Jobs(Mutex<Slot>);

#[derive(Debug, Default)]
struct Slot {
    running: Option<(Job, Arc<Progress>)>,
    last: Option<Outcome>,
}

/// Was zu tun ist.
#[derive(Debug, Clone)]
enum Job {
    Create,
    Verify { name: String, path: PathBuf },
}

/// Ausgang des letzten Auftrags seit dem Start.
#[derive(Debug, Clone)]
struct Outcome {
    /// Alles in Ordnung?
    ok: bool,
    text: String,
}

impl Jobs {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Belegt den Platz; `None`, wenn schon etwas läuft.
    fn begin(&self, job: &Job) -> Option<Arc<Progress>> {
        let mut s = self.lock();
        if s.running.is_some() {
            return None;
        }
        let progress = Arc::new(Progress::default());
        s.running = Some((job.clone(), progress.clone()));
        s.last = None;
        Some(progress)
    }

    fn end(&self, last: Outcome) {
        let mut s = self.lock();
        s.running = None;
        s.last = Some(last);
    }
}

/// Zeitpunkt aus dem Namen eines Backups, für die Anzeige.
fn when(name: &str) -> String {
    let d: Vec<char> = name.chars().filter(char::is_ascii_digit).collect();
    let part = |from: usize, len: usize| d.iter().skip(from).take(len).collect::<String>();
    format!(
        "{}.{}.{} {}:{} UTC",
        part(6, 2),
        part(4, 2),
        part(0, 4),
        part(8, 2),
        part(10, 2)
    )
}

fn outcome(name: &str, created: bool, r: Report) -> Outcome {
    let what = if created {
        "erstellt und geprüft"
    } else {
        "geprüft"
    };
    let text = format!("Backup vom {} {what}", when(name));
    match r.damaged {
        0 => Outcome {
            ok: true,
            text: format!("{text}: alles in Ordnung. Dateien: {}.", r.files),
        },
        n => Outcome {
            ok: false,
            text: format!(
                "{text}. Das Backup ist lesbar, aber {n} von {} Dateien fehlten schon beim \
                 Sichern oder waren beschädigt. Ältere Backups nicht löschen, sie enthalten \
                 vielleicht noch heile Fassungen.",
                r.files
            ),
        },
    }
}

fn failure(job: &Job, e: &BackupError) -> Outcome {
    let text = match (job, e) {
        (_, BackupError::NoSpace { .. }) => format!("{e}."),
        (Job::Create, _) => {
            "Das Backup ist fehlgeschlagen. Der Grund steht im Protokoll des Servers.".into()
        }
        (Job::Verify { name, .. }, BackupError::Io(_)) => format!(
            "Backup vom {}: Die Prüfung ist fehlgeschlagen. Der Grund steht im Protokoll des \
             Servers.",
            when(name)
        ),
        (Job::Verify { name, .. }, _) => {
            format!("Backup vom {} ist nicht brauchbar: {e}.", when(name))
        }
    };
    Outcome { ok: false, text }
}

/// Führt den Auftrag aus. Läuft unabhängig von der Anfrage weiter.
async fn run(state: Arc<AppState>, db: Db, job: Job, progress: Arc<Progress>) {
    let data_dir = state.config.data_dir.clone();
    let keys = db.backup_keys();
    let result = match job.clone() {
        Job::Create => {
            let hold = db.blobs().hold().await;
            let sealed = state.config.key_mode == KeyMode::Passphrase;
            let work = tokio::task::spawn_blocking(move || {
                let vault = if sealed {
                    std::fs::read(vault::path(&data_dir))?
                } else {
                    Vec::new()
                };
                backup::create(&data_dir, &keys, &vault, hold, &progress)
            })
            .await;
            // Was während des Kopierens gelöscht wurde, darf jetzt weg: aus dem
            // WAL und aus der Ablage.
            let _ = db
                .call(|c| {
                    db::flush_deleted(c);
                    Ok(())
                })
                .await;
            entries::collect_garbage_later(db);
            work.map(|r| r.map(|(name, report)| outcome(&name, true, report)))
        }
        Job::Verify { name, path } => {
            let file = name.clone();
            tokio::task::spawn_blocking(move || {
                let result = backup::verify(&data_dir, &path, &keys, &progress);
                if let Err(e) = backup::mark(&data_dir, &file, Condition::of(&result)) {
                    tracing::warn!(error = %e, "Backup: Zustand nicht im Namen vermerkt");
                }
                result
            })
            .await
            .map(|r| r.map(|report| outcome(&name, false, report)))
        }
    };
    let last = result
        .unwrap_or_else(|e| Err(std::io::Error::other(e).into()))
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "Backup: Auftrag fehlgeschlagen");
            failure(&job, &e)
        });
    tracing::info!(ok = last.ok, "Backup: {}", last.text);
    state.backups.end(last);
}

// ------------------------------------------------------------ Seite

#[derive(Debug)]
struct Row {
    name: String,
    when: String,
    size: String,
    /// Bekannter Schaden, sonst leer.
    damage: &'static str,
}

/// Daten der Seite (Name `v` wie bei den anderen Verwaltungsseiten).
#[derive(Debug, Default)]
struct BackupView {
    rows: Vec<Row>,
    /// Laufender Auftrag und Fortschritt.
    running: Option<String>,
    notice: Option<String>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "admin_backup.html")]
struct AdminBackupPage {
    layout: Layout,
    v: BackupView,
    csrf: String,
    tab: &'static str,
    keep: usize,
    passphrase_mode: bool,
}

/// Meldung nach Weiterleitung.
#[derive(Debug, Deserialize)]
pub struct Notice {
    #[serde(default)]
    fehler: String,
}

/// Seite „Backup“ der Verwaltung.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(q): Query<Notice>,
) -> Response {
    let data_dir = state.config.data_dir.clone();
    let listed = tokio::task::spawn_blocking(move || backup::list(&data_dir))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    let rows = match listed {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "Backup: Ordner nicht lesbar");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let mut v = BackupView {
        rows: rows
            .into_iter()
            .map(|i: Info| Row {
                when: when(&i.name),
                size: human_size(i.size),
                damage: match i.state {
                    Condition::Healthy => "",
                    Condition::Gaps => "mit Lücken",
                    Condition::Unusable => "unbrauchbar",
                },
                name: i.name,
            })
            .collect(),
        ..BackupView::default()
    };
    {
        let s = state.backups.lock();
        v.running = s.running.as_ref().map(|(job, p)| {
            let what = match job {
                Job::Create if !p.checking() => "Backup wird erstellt".to_owned(),
                Job::Create => "Neues Backup wird geprüft".to_owned(),
                Job::Verify { name, .. } => format!("Backup vom {} wird geprüft", when(name)),
            };
            format!("{what}: {} %", p.percent())
        });
        if v.running.is_some() && q.fehler == "belegt" {
            v.error = Some("Es läuft schon ein Auftrag. Bitte warte, bis er fertig ist.".into());
        }
        // Gibt es nur, wenn nichts mehr läuft.
        if let Some(o) = &s.last {
            let place = if o.ok { &mut v.notice } else { &mut v.error };
            *place = Some(o.text.clone());
        }
    }
    let running = v.running.is_some();
    let mut res = pages::render_status(
        &AdminBackupPage {
            layout: Layout::new(&state, None, &current),
            v,
            csrf: current.csrf.clone(),
            tab: "backup",
            keep: backup::KEEP,
            passphrase_mode: state.config.key_mode == KeyMode::Passphrase,
        },
        StatusCode::OK,
    );
    if running {
        res.headers_mut()
            .insert(header::REFRESH, HeaderValue::from_static(REFRESH));
    }
    res
}

/// Formular ohne weitere Felder.
#[derive(Debug, Deserialize)]
pub struct StartForm {
    csrf: String,
}

fn start(state: &Arc<AppState>, current: &Current, job: Job) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(progress) = state.backups.begin(&job) else {
        return Redirect::to("/admin/backup?fehler=belegt").into_response();
    };
    tracing::info!(by = %current.user.username, ?job, "Backup: Auftrag gestartet");
    tokio::spawn(run(state.clone(), db, job, progress));
    Redirect::to("/admin/backup").into_response()
}

/// Startet ein Backup.
pub async fn create(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<StartForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    start(&state, &current, Job::Create)
}

/// Startet die Prüfung eines Backups.
pub async fn verify(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(name): Path<String>,
    Form(form): Form<StartForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    match backup::find(&state.config.data_dir, &name) {
        Some(path) => start(&state, &current, Job::Verify { name, path }),
        None => pages::not_found(State(state), Some(Extension(current))).await,
    }
}

/// Backup-Datei als Blöcke, so wie sie ist (sie ist schon verschlüsselt).
struct Raw(File);

impl download::Blocks for Raw {
    fn next_block(&mut self) -> Result<Option<Vec<u8>>, BlobError> {
        let mut buf = Vec::with_capacity(256 * 1024);
        (&mut self.0).take(256 * 1024).read_to_end(&mut buf)?;
        Ok((!buf.is_empty()).then_some(buf))
    }
}

/// Lädt ein Backup herunter.
pub async fn file(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(name): Path<String>,
) -> Response {
    let Some(path) = backup::find(&state.config.data_dir, &name) else {
        return pages::not_found(State(state), Some(Extension(current))).await;
    };
    let Some(slot) = download::slot(current.user.id).await else {
        return pages::error_page(
            &state,
            &current,
            StatusCode::SERVICE_UNAVAILABLE,
            "Zu viele Downloads",
            "Gerade laufen zu viele Downloads. Bitte warte, bis einer fertig ist, und versuche es noch einmal.",
        );
    };
    let opened = File::open(path).and_then(|f| Ok((f.metadata()?.len(), f)));
    let (size, f) = match opened {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "Backup: Datei nicht lesbar");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    tracing::info!(by = %current.user.username, name = %name, "Backup heruntergeladen");
    let mut res = Body::new(download::body(Raw(f), size, slot)).into_response();
    let h = res.headers_mut();
    for (key, value) in [
        (header::CONTENT_TYPE, "application/octet-stream"),
        (header::CONTENT_SECURITY_POLICY, eintrag::FILE_CSP),
        (header::CACHE_CONTROL, "private, no-store"),
    ] {
        h.insert(key, HeaderValue::from_static(value));
    }
    h.insert(header::CONTENT_DISPOSITION, eintrag::disposition(&name));
    res
}
