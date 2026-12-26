//! Verschlüsselte Datenbank (SQLCipher) mit Migrationen und Backup vor jeder Migration.

use std::{
    fmt, fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, backup::Backup};
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::{
    backup,
    blobs::{self, BlobStore},
    keys::{MasterKey, Purpose},
    parts::Waiting,
    quota::{Custom, Quota},
    similar,
};

/// Migrationen in fester Reihenfolge. Version = Position + 1.
/// Bestehende Einträge dürfen nie geändert werden, nur neue angehängt.
const MIGRATIONS: &[(&str, &str)] = &[
    ("init", include_str!("../migrations/0001_init.sql")),
    ("users", include_str!("../migrations/0002_users.sql")),
    ("images", include_str!("../migrations/0003_images.sql")),
    ("spaces", include_str!("../migrations/0004_spaces.sql")),
    ("entries", include_str!("../migrations/0005_entries.sql")),
    (
        "inbox_previews",
        include_str!("../migrations/0006_inbox_previews.sql"),
    ),
    ("texts", include_str!("../migrations/0007_texts.sql")),
    ("folders", include_str!("../migrations/0008_folders.sql")),
    ("manual", include_str!("../migrations/0009_manual.sql")),
    (
        "mail_text",
        include_str!("../migrations/0010_mail_text.sql"),
    ),
    (
        "mail_parts",
        include_str!("../migrations/0011_mail_parts.sql"),
    ),
    ("notes", include_str!("../migrations/0012_notes.sql")),
    (
        "read_modes_tags",
        include_str!("../migrations/0013_read_modes_tags.sql"),
    ),
    ("rules", include_str!("../migrations/0014_rules.sql")),
    (
        "slow_rules",
        include_str!("../migrations/0015_slow_rules.sql"),
    ),
    (
        "rule_conflicts",
        include_str!("../migrations/0016_rule_conflicts.sql"),
    ),
    ("search", include_str!("../migrations/0017_search.sql")),
    (
        "note_versions",
        include_str!("../migrations/0018_note_versions.sql"),
    ),
    (
        "search_views",
        include_str!("../migrations/0019_search_views.sql"),
    ),
    (
        "password_change",
        include_str!("../migrations/0020_password_change.sql"),
    ),
    (
        "quota_index",
        include_str!("../migrations/0021_quota_index.sql"),
    ),
    ("charsets", include_str!("../migrations/0022_charsets.sql")),
    ("boards", include_str!("../migrations/0023_boards.sql")),
    (
        "comments_live",
        include_str!("../migrations/0024_comments_live.sql"),
    ),
    (
        "unique_ids",
        include_str!("../migrations/0025_unique_ids.sql"),
    ),
    (
        "blob_removals",
        include_str!("../migrations/0026_blob_removals.sql"),
    ),
    (
        "devices_confirm",
        include_str!("../migrations/0027_devices_confirm.sql"),
    ),
    (
        "card_links",
        include_str!("../migrations/0028_card_links.sql"),
    ),
    ("similar", include_str!("../migrations/0029_similar.sql")),
];

/// Anzahl aufbewahrter Backups vor Migrationen.
const KEEP_BACKUPS: usize = 5;
/// So lange wartet eine Verbindung auf Sperren einer anderen.
const BUSY_TIMEOUT_MS: i64 = 5000;
const DB_FILE: &str = "knowledgebase.db";

/// Fehler der Datenbankschicht.
#[derive(Debug)]
pub enum DbError {
    /// Fehler von SQLite/SQLCipher.
    Sql(rusqlite::Error),
    /// Dateisystem-Fehler.
    Io(std::io::Error),
    /// Schlüssel passt nicht oder Datei ist keine Datenbank.
    WrongKey,
    /// DB ist neuer als dieses Programm.
    TooNew { db: u32, known: u32 },
    /// Leere oder neue DB, obwohl schon Dateien abgelegt sind.
    Missing,
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(e) => write!(f, "Datenbankfehler: {e}"),
            Self::Io(e) => write!(f, "Dateifehler: {e}"),
            Self::WrongKey => f.write_str(
                "Datenbank lässt sich nicht öffnen: falscher Schlüssel oder beschädigte Datei",
            ),
            Self::TooNew { db, known } => write!(
                f,
                "Datenbank hat Version {db}, dieses Programm kennt nur bis {known}; \
                 bitte neueres Image verwenden (kein Downgrade)"
            ),
            Self::Missing => f.write_str(
                "Die Datenbank fehlt oder ist leer, unter blobs/ liegen aber Dateien. Damit sie \
                 nicht als überflüssig gelöscht werden, startet die App nicht; bitte die \
                 Datenbank zurücklegen oder ein Backup einspielen",
            ),
        }
    }
}

impl std::error::Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Geteilte Datenbankverbindung samt verschlüsselter Dateiablage.
/// DB-Zugriffe laufen über `spawn_blocking`.
#[derive(Debug, Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    blobs: Arc<BlobStore>,
    backup_keys: Arc<backup::Keys>,
    base_quota: Quota,
    custom_quota: Arc<RwLock<Custom>>,
    waiting_parts: Arc<Waiting>,
    /// „Ähnliche Inhalte“ eingeschaltet?
    similar: Arc<AtomicBool>,
    /// Zählt Aufrufe, die etwas geändert haben.
    changes: watch::Sender<u64>,
}

impl Db {
    /// Öffnet (oder erstellt) die Datenbank unter `data_dir/db/`, prüft den
    /// Schlüssel und spielt ausstehende Migrationen ein. Öffnet danach die
    /// Dateiablage unter `data_dir/blobs/` mit Schlüsseln aus demselben Hauptschlüssel.
    pub fn open(data_dir: &Path, master: &MasterKey) -> Result<Self, DbError> {
        let dir = data_dir.join("db");
        create_private_dir(&dir)?;
        let path = dir.join(DB_FILE);
        let key = master.derive(Purpose::Database);
        let mut conn = open_keyed(&path, &key)?;
        // Eine leere DB kennt keine Datei; das Aufräumen würde alle löschen.
        if schema_version(&conn)? == 0 && blobs::any_stored(data_dir)? {
            return Err(DbError::Missing);
        }
        migrate(&mut conn, &key, &dir.join("backups"))?;
        let blobs = BlobStore::open(data_dir, master)?;
        let custom_quota = Custom::load(&conn)?;
        let similar = similar::prepare(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            blobs: Arc::new(blobs),
            backup_keys: Arc::new(backup::Keys::new(master)?),
            base_quota: Quota::default(),
            custom_quota: Arc::new(RwLock::new(custom_quota)),
            waiting_parts: Arc::default(),
            similar: Arc::new(AtomicBool::new(similar)),
            changes: watch::Sender::new(0),
        })
    }

    /// Setzt die Vorgabe für das Kontingent je Konto (sonst gilt der Standard).
    pub fn with_quota(mut self, quota: Quota) -> Self {
        self.base_quota = quota;
        self
    }

    /// Kontingent je Konto: aus der Verwaltung, sonst die Vorgabe.
    pub fn quota(&self) -> Quota {
        self.custom_quota().over(self.base_quota)
    }

    /// In der Verwaltung gesetzte Grenzen.
    pub fn custom_quota(&self) -> Custom {
        *self
            .custom_quota
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Speichert die Grenzen aus der Verwaltung; sie gelten sofort.
    pub async fn set_custom_quota(&self, custom: Custom) -> Result<(), DbError> {
        let live = self.custom_quota.clone();
        // Noch unter der DB-Sperre übernehmen: Speichern zwei Admins zugleich,
        // gilt danach auch wirklich, was in der DB steht.
        self.call(move |c| {
            custom.store(c)?;
            *live
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = custom;
            Ok(())
        })
        .await
    }

    /// Ist „Ähnliche Inhalte“ eingeschaltet?
    pub fn similar(&self) -> bool {
        self.similar.load(Ordering::Relaxed)
    }

    /// Schaltet „Ähnliche Inhalte“ um; Ausschalten löscht alle Vektoren.
    pub async fn set_similar(&self, on: bool) -> Result<(), DbError> {
        let live = self.similar.clone();
        // Unter der DB-Sperre: Danach speichert der Hintergrundlauf nichts mehr.
        self.call(move |c| {
            similar::switch(c, on)?;
            live.store(on, Ordering::Relaxed);
            Ok(())
        })
        .await
    }

    /// Nachrichten, deren Anhänge noch nicht abgelegt werden konnten.
    pub fn waiting_parts(&self) -> &Waiting {
        &self.waiting_parts
    }

    /// Schlüssel für Backups der ganzen Ablage.
    pub fn backup_keys(&self) -> Arc<backup::Keys> {
        self.backup_keys.clone()
    }

    /// Die verschlüsselte Dateiablage.
    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// Meldet sich nach jedem Aufruf, der irgendetwas geändert hat. Was es war,
    /// muss der Empfänger selbst nachsehen.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Führt eine Funktion mit der Verbindung in einem Blocking-Thread aus.
    pub async fn call<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
    {
        let conn = self.conn.clone();
        let changes = self.changes.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = guard.total_changes();
            let res = f(&mut guard);
            if guard.total_changes() != before {
                changes.send_modify(|n| *n = n.wrapping_add(1));
            }
            res
        })
        .await
        .map_err(|e| DbError::Io(std::io::Error::other(e)))?
    }

    /// Schneller Lebenszeichen-Test für den Healthcheck.
    pub async fn ping(&self) -> bool {
        self.call(|c| Ok(c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?))
            .await
            .is_ok()
    }
}

/// Liest einen Wert aus der Tabelle `meta`.
pub fn meta_get(c: &Connection, key: &str) -> Result<Option<String>, DbError> {
    Ok(
        c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?,
    )
}

/// Schreibt einen Wert in die Tabelle `meta`; `None` löscht ihn.
pub fn meta_set(c: &Connection, key: &str, value: Option<&str>) -> Result<(), DbError> {
    match value {
        Some(v) => c.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, v],
        )?,
        None => c.execute("DELETE FROM meta WHERE key = ?1", [key])?,
    };
    Ok(())
}

/// Pfad der Datenbankdatei unter dem Datenverzeichnis.
pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("db").join(DB_FILE)
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn key_pragma(key: &[u8; 32]) -> Zeroizing<String> {
    let mut s = Zeroizing::new(String::with_capacity(70));
    s.push_str("x'");
    for b in key {
        for nibble in [b >> 4, b & 0x0f] {
            s.push(char::from_digit(u32::from(nibble), 16).unwrap_or('0'));
        }
    }
    s.push('\'');
    s
}

/// Öffnet eine Datei mit Schlüssel und setzt sichere Pragmas.
pub(crate) fn open_keyed(path: &Path, key: &[u8; 32]) -> Result<Connection, DbError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_EXRESCODE;
    let conn = Connection::open_with_flags(path, flags)?;
    // Muss die erste Anweisung sein. Roher Schlüssel, daher keine zusätzliche KDF nötig.
    conn.pragma_update(None, "key", &*key_pragma(key))?;
    // Prüft den Schlüssel: liest die erste Seite.
    conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    })
    .map_err(|_| DbError::WrongKey)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA secure_delete = ON;
         PRAGMA trusted_schema = OFF;
         PRAGMA cell_size_check = ON;",
    )?;
    conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS)?;
    crate::search::register(&conn)?;
    // Datei-Rechte nur für den Besitzer (auch WAL/SHM entstehen im 0700-Verzeichnis).
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(conn)
}

fn schema_version(conn: &Connection) -> Result<u32, DbError> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?)
}

fn known_version() -> u32 {
    u32::try_from(MIGRATIONS.len()).unwrap_or(u32::MAX)
}

/// Leert das WAL, damit endgültig Gelöschtes auch dort nicht (verschlüsselt)
/// stehen bleibt. Klappt es gerade nicht, ist die Löschung trotzdem gültig und
/// SQLite überschreibt die Stellen später. Im Weg ist nur ein laufendes Backup;
/// darauf wartet hier niemand, es ruft diese Funktion am Ende selbst auf.
pub fn flush_deleted(c: &Connection) {
    let wait = |ms: i64| c.pragma_update(None, "busy_timeout", ms);
    let busy = wait(0).and_then(|()| {
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            r.get::<_, i64>(0)
        })
    });
    if let Err(e) = wait(BUSY_TIMEOUT_MS) {
        tracing::warn!(error = %e, "Wartezeit der Datenbank nicht zurückgesetzt");
    }
    if !matches!(busy, Ok(0)) {
        tracing::warn!(?busy, "WAL nach dem Löschen nicht geleert");
    }
}

fn migrate(conn: &mut Connection, key: &[u8; 32], backup_dir: &Path) -> Result<(), DbError> {
    let current = schema_version(conn)?;
    let known = known_version();
    if current > known {
        return Err(DbError::TooNew { db: current, known });
    }
    if current == known {
        return Ok(());
    }
    if current > 0 {
        let file = backup(conn, key, backup_dir, current)?;
        tracing::info!(backup = %file.display(), "Backup vor Migration erstellt");
    }
    for (idx, (name, sql)) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let version = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        if *name == "rule_conflicts" {
            // Ab hier gelten Tags in NFC; das kann SQL nicht umrechnen.
            crate::tags::normalize_stored(&tx)?;
        }
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        tracing::info!(version, name, "Migration eingespielt");
    }
    Ok(())
}

/// Verschlüsselte Kopie vor einer Migration.
fn backup(conn: &Connection, key: &[u8; 32], dir: &Path, version: u32) -> Result<PathBuf, DbError> {
    create_private_dir(dir)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file = dir.join(format!("pre-migration-v{version}-{ts}.db"));
    copy_to(conn, key, &file)?;
    prune_backups(dir)?;
    Ok(file)
}

/// Kopiert die Datenbank (gleicher Schlüssel) per Online-Backup-API in eine
/// neue Datei. Alles in einem Schritt, die Kopie ist also ein fester Stand.
pub(crate) fn copy_to(conn: &Connection, key: &[u8; 32], file: &Path) -> Result<(), DbError> {
    let mut dst = open_keyed(file, key)?;
    // WAL im Backup nicht nötig: zurück auf DELETE, damit es eine einzelne Datei bleibt.
    dst.pragma_update(None, "journal_mode", "DELETE")?;
    let b = Backup::new(conn, &mut dst)?;
    b.run_to_completion(i32::MAX, std::time::Duration::ZERO, None)?;
    Ok(())
}

/// Prüft eine Kopie: bekannte Version, jede Seite echt und lesbar.
pub(crate) fn check_copy(conn: &Connection) -> Result<(), DbError> {
    let (db, known) = (schema_version(conn)?, known_version());
    if db > known {
        return Err(DbError::TooNew { db, known });
    }
    // Liefert je Fehler eine Zeile, sonst keine.
    let bad_page = conn
        .query_row("PRAGMA cipher_integrity_check", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?;
    let quick: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    match bad_page.or((quick != "ok").then_some(quick)) {
        Some(e) => Err(DbError::Io(std::io::Error::other(e))),
        None => Ok(()),
    }
}

fn prune_backups(dir: &Path) -> std::io::Result<()> {
    let mut files: Vec<(SystemTime, PathBuf)> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("pre-migration-")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort();
    let excess = files.len().saturating_sub(KEEP_BACKUPS);
    for (_, p) in files.into_iter().take(excess) {
        fs::remove_file(p)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> MasterKey {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k");
        fs::write(&p, [b; 32]).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o400)).unwrap();
        MasterKey::from_file(&p).unwrap()
    }

    #[test]
    fn creates_encrypted_db_and_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &key(1)).unwrap();
        let v = db
            .conn
            .lock()
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
            .unwrap();
        assert_eq!(v, known_version());
        drop(db);
        // Datei ist verschlüsselt: kein SQLite-Header im Klartext.
        let raw = fs::read(dir.path().join("db").join(DB_FILE)).unwrap();
        assert!(!raw.starts_with(b"SQLite format 3"));
        // Wiederöffnen mit gleichem Schlüssel klappt, mit anderem nicht.
        assert!(Db::open(dir.path(), &key(1)).is_ok());
        assert!(matches!(
            Db::open(dir.path(), &key(2)),
            Err(DbError::WrongKey)
        ));
    }

    #[test]
    fn search_index_takes_existing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(1).derive(Purpose::Database);
        let mut c = open_keyed(&dir.path().join("alt.db"), &k).unwrap();
        for (_, sql) in &MIGRATIONS[..16] {
            c.execute_batch(sql).unwrap();
        }
        c.pragma_update(None, "user_version", 16).unwrap();
        c.execute_batch(
            "INSERT INTO spaces (id, kind, name, created_at) VALUES (1, 'shared', 'T', 0);
             INSERT INTO blobs (id, name, sha256, size, created_at)
             VALUES (7, zeroblob(32), zeroblob(32), 0, 0);
             INSERT INTO entries (id, space_id, kind, title, created_at, updated_at)
             VALUES (3, 1, 'note', 'Bücher', 0, 0);
             INSERT INTO entries (id, space_id, kind, title, blob_id, created_at, updated_at,
             content_search) VALUES (4, 1, 'file', 'Brief', 7, 0, 0, 1);
             INSERT INTO entry_tags VALUES (3, 'süß', 'Süß');
             INSERT INTO notes VALUES (3, 'Größe');
             INSERT INTO texts VALUES (7, 'text', 'Maß', 0);",
        )
        .unwrap();
        migrate(&mut c, &k, &dir.path().join("b")).unwrap();
        let row: (String, String, String, String) = c
            .query_row(
                "SELECT title, tags, (SELECT body FROM search_notes WHERE rowid = 3), \
                 (SELECT body FROM search_texts WHERE rowid = 7) \
                 FROM search_entries WHERE rowid = 3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let want = ("buecher", "suess", "groesse", "mass");
        assert_eq!(
            (&*row.0, &*row.1, &*row.2, &*row.3),
            want,
            "Bestand steht gefaltet im Index"
        );
    }

    #[test]
    fn a_lost_database_does_not_cost_the_files() {
        let dir = tempfile::tempdir().unwrap();
        drop(Db::open(dir.path(), &key(1)).unwrap());
        let stored = dir.path().join("blobs/ab/cd");
        fs::create_dir_all(&stored).unwrap();
        fs::write(stored.join("ab".repeat(32)), b"x").unwrap();
        drop(Db::open(dir.path(), &key(1)).unwrap());

        let backup = fs::read(db_path(dir.path())).unwrap();
        fs::remove_file(db_path(dir.path())).unwrap();
        // Auch beim zweiten Mal, wenn die leere Datei schon da ist.
        for _ in 0..2 {
            assert!(matches!(
                Db::open(dir.path(), &key(1)),
                Err(DbError::Missing)
            ));
        }
        fs::write(db_path(dir.path()), backup).unwrap();
        drop(Db::open(dir.path(), &key(1)).unwrap());
    }

    #[test]
    fn existing_notes_become_version_one() {
        let dir = tempfile::tempdir().unwrap();
        let k = key(1).derive(Purpose::Database);
        let mut c = open_keyed(&dir.path().join("alt.db"), &k).unwrap();
        for (_, sql) in &MIGRATIONS[..17] {
            c.execute_batch(sql).unwrap();
        }
        c.pragma_update(None, "user_version", 17).unwrap();
        c.execute_batch(
            "INSERT INTO users (id, username, display_name, password_hash, created_at, password_changed_at)
             VALUES (5, 'anna', 'Anna', '$argon2id$dummy-hash-xx', 0, 0);
             INSERT INTO spaces (id, kind, name, created_at) VALUES (9, 'shared', 'T', 0);
             INSERT INTO entries (id, space_id, kind, title, created_by, created_at, updated_at)
             VALUES (3, 9, 'note', 'Neu', 5, 10, 10), (4, 9, 'note', 'Geändert', 5, 10, 20);
             INSERT INTO notes VALUES (3, 'a'), (4, 'b');",
        )
        .unwrap();
        migrate(&mut c, &k, &dir.path().join("b")).unwrap();
        let rows = c
            .prepare(
                "SELECT entry_id, number, saved_by, saved_at, title, body \
                 FROM note_versions ORDER BY entry_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (3, 1, Some(5), 10, "Neu".into(), "a".into()),
                // Wer zuletzt geändert hat, wusste die alte Fassung nicht.
                (4, 1, None, 20, "Geändert".into(), "b".into()),
            ]
        );
    }

    #[test]
    fn deleted_data_leaves_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &key(1)).unwrap();
        let wal = dir.path().join("db").join(format!("{DB_FILE}-wal"));
        let c = db.conn.lock().unwrap();
        c.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1); DELETE FROM t;")
            .unwrap();
        assert!(fs::metadata(&wal).unwrap().len() > 0);
        // Ein Backup liest gerade: nicht warten, danach noch einmal.
        let k = key(1).derive(Purpose::Database);
        let reader = open_keyed(&dir.path().join("db").join(DB_FILE), &k).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM meta;")
            .unwrap();
        c.execute_batch("INSERT INTO t VALUES (2)").unwrap();
        let start = std::time::Instant::now();
        flush_deleted(&c);
        assert!(start.elapsed() < std::time::Duration::from_secs(4));
        assert!(fs::metadata(&wal).unwrap().len() > 0);
        drop(reader);
        flush_deleted(&c);
        assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
    }

    #[test]
    fn refuses_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        drop(Db::open(dir.path(), &key(1)).unwrap());
        let k = key(1).derive(Purpose::Database);
        let c = open_keyed(&dir.path().join("db").join(DB_FILE), &k).unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();
        drop(c);
        assert!(matches!(
            Db::open(dir.path(), &key(1)),
            Err(DbError::TooNew { db: 99, .. })
        ));
    }

    #[test]
    fn backup_is_encrypted_and_readable_with_key() {
        let dir = tempfile::tempdir().unwrap();
        drop(Db::open(dir.path(), &key(1)).unwrap());
        let k = key(1).derive(Purpose::Database);
        let c = open_keyed(&dir.path().join("db").join(DB_FILE), &k).unwrap();
        let bdir = dir.path().join("b");
        let file = backup(&c, &k, &bdir, 1).unwrap();
        let raw = fs::read(&file).unwrap();
        assert!(!raw.starts_with(b"SQLite format 3"));
        let b = open_keyed(&file, &k).unwrap();
        let count = |c: &Connection| -> i64 {
            c.query_row("SELECT count(*) FROM meta", [], |r| r.get(0))
                .unwrap()
        };
        assert!(count(&b) > 0);
        assert_eq!(count(&b), count(&c));
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn prunes_old_backups() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..8 {
            fs::write(dir.path().join(format!("pre-migration-v1-{i}.db")), b"x").unwrap();
        }
        prune_backups(dir.path()).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), KEEP_BACKUPS);
    }
}
