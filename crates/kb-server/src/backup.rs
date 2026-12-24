//! Backups der ganzen Ablage: eine Datei mit Datenbank und allen Dateien.
//!
//! **Aufbau** einer `.kbb`-Datei (Zahlen in Big Endian):
//!
//! | Teil | Inhalt |
//! | --- | --- |
//! | Kopf | Kennung, Zeitpunkt (`i64`), Länge (`u32`) und Inhalt der Tresor-Datei (leer bei Schlüsseldatei) |
//! | Kopf-Prüfsumme | HMAC-SHA-256 über den Kopf; erkennt einen falschen Schlüssel sofort |
//! | Datenbank | Länge (`u64`) und Kopie der SQLCipher-Datei |
//! | je Datei | `1`, Name (32 Byte), Länge (`u64`), verschlüsselter Inhalt |
//! | Ende | `0` und HMAC-SHA-256 über alles davor |
//!
//! Datenbank und Dateien stehen so darin, wie sie auf der Platte liegen, also
//! verschlüsselt. Ohne Hauptschlüssel verrät ein Backup nur Anzahl und Größe
//! der Dateien. Gelesen wird erst, wenn die Prüfsumme über alles stimmt.
//!
//! **Fester Stand:** Die Kopie der Datenbank kommt über eine zweite Verbindung
//! und hält niemanden auf. Bis die Dateien kopiert sind, löscht das Aufräumen
//! nichts ([`crate::blobs::Hold`]); vorhandene Dateien ändern sich nie.
//!
//! Alle Funktionen blockieren.

use std::{
    collections::HashMap,
    fmt,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use chacha20poly1305::{KeyInit, XChaCha20Poly1305};
use hmac::{Hmac, Mac};
use rusqlite::Connection;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{
    blobs::{self, BlobError, Hold, RESERVE, Stored, private_dir},
    db::{self, DbError},
    keys::{MasterKey, Purpose},
    token,
};

/// Kennung und Formatversion.
const MAGIC: &[u8; 9] = b"KBBACKUP\x01";
/// Länge einer Prüfsumme.
const MAC_LEN: u64 = 32;
/// Größte Tresor-Datei im Kopf.
const MAX_VAULT: u32 = 4096;
/// So viele Backups bleiben; ältere entfallen nach einem neuen.
pub const KEEP: usize = 5;
const BUFFER: usize = 256 * 1024;

/// Fehler bei Backup, Prüfung und Wiederherstellung.
#[derive(Debug)]
pub enum BackupError {
    /// Dateisystem.
    Io(io::Error),
    /// Datenbank.
    Db(DbError),
    /// Zu wenig Platz.
    NoSpace {
        /// Nötige Byte.
        need: u64,
        /// Freie Byte.
        free: u64,
    },
    /// Keine Backup-Datei oder ein unbekanntes Format.
    NotABackup,
    /// Gehört zu einem anderen Hauptschlüssel (oder der Kopf ist beschädigt).
    WrongKey,
    /// Unvollständig, beschädigt oder verändert.
    Damaged,
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "Dateifehler: {e}"),
            Self::Db(e) => write!(f, "Datenbank im Backup: {e}"),
            Self::NoSpace { need, free } => write!(
                f,
                "Zu wenig freier Speicherplatz: nötig sind etwa {}, frei sind {}",
                crate::eintrag::human_size(*need),
                crate::eintrag::human_size(*free)
            ),
            Self::NotABackup => f.write_str("Das ist keine Backup-Datei dieser App"),
            Self::WrongKey => f.write_str(
                "Der Schlüssel oder die Passphrase passt nicht zu diesem Backup, oder sein Anfang \
                 ist beschädigt",
            ),
            Self::Damaged => {
                f.write_str("Das Backup ist unvollständig, beschädigt oder verändert worden")
            }
        }
    }
}

impl std::error::Error for BackupError {}

impl From<io::Error> for BackupError {
    fn from(e: io::Error) -> Self {
        // Mitten in der Datei zu Ende: abgeschnitten.
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Self::Damaged
        } else {
            Self::Io(e)
        }
    }
}

impl From<DbError> for BackupError {
    fn from(e: DbError) -> Self {
        Self::Db(e)
    }
}

impl From<rusqlite::Error> for BackupError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.into())
    }
}

/// Abgeleitete Schlüssel, die Backups brauchen.
pub struct Keys {
    db: Zeroizing<[u8; 32]>,
    mac: Hmac<Sha256>,
    blobs: XChaCha20Poly1305,
}

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("backup::Keys(***)")
    }
}

impl Keys {
    /// Leitet die Schlüssel ab.
    pub fn new(master: &MasterKey) -> io::Result<Self> {
        Ok(Self {
            db: master.derive(Purpose::Database),
            mac: Hmac::new_from_slice(master.derive(Purpose::Backups).as_slice())
                .map_err(io::Error::other)?,
            blobs: blobs::cipher(master),
        })
    }

    fn header_mac(&self, header: &[u8]) -> [u8; 32] {
        // Eigener Anfang: verwechselt sich nie mit der Prüfsumme über alles.
        let mac = self.mac.clone().chain_update(b"header\0");
        mac.chain_update(header).finalize().into_bytes().into()
    }
}

/// Fortschritt für die Anzeige.
#[derive(Debug, Default)]
pub struct Progress {
    checking: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    fn begin(&self, checking: bool, total: u64) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        self.checking.store(checking, Ordering::Relaxed);
    }

    fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }

    /// Wird schon geprüft (statt kopiert)?
    pub fn checking(&self) -> bool {
        self.checking.load(Ordering::Relaxed)
    }

    /// Fortschritt des Abschnitts in Prozent.
    pub fn percent(&self) -> u64 {
        let total = self.total.load(Ordering::Relaxed).max(1);
        (self.done.load(Ordering::Relaxed).saturating_mul(100) / total).min(100)
    }
}

/// Ergebnis einer Prüfung.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// Dateien, die laut Datenbank dazugehören.
    pub files: usize,
    /// Davon fehlend oder nicht lesbar. Sie waren es schon beim Sichern, denn
    /// das Backup selbst ist unverändert.
    pub damaged: usize,
}

/// Bekannter Zustand eines Backups, vom besten zum schlechtesten.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Condition {
    /// Kein Schaden bekannt.
    Healthy,
    /// Brauchbar, aber einzelne Dateien fehlen oder waren schon beschädigt.
    Gaps,
    /// Die Backup-Datei selbst ist beschädigt und lässt sich nicht einspielen.
    Unusable,
}

impl Condition {
    /// Zusatz im Dateinamen.
    fn mark(self) -> &'static str {
        match self {
            Self::Healthy => "",
            Self::Gaps => "-mit-luecken",
            Self::Unusable => "-unbrauchbar",
        }
    }

    /// Was das Ergebnis einer Prüfung über das Backup sagt. Ein falscher
    /// Schlüssel zählt nicht als Schaden: Nach dem Einspielen eines Backups mit
    /// anderer Passphrase wären sonst gute Backups zuerst an der Reihe.
    pub fn of(result: &Result<Report, BackupError>) -> Self {
        match result {
            Ok(r) if r.damaged > 0 => Self::Gaps,
            Err(BackupError::Damaged | BackupError::NotABackup) => Self::Unusable,
            _ => Self::Healthy,
        }
    }
}

/// Ein Backup im Ordner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    /// Dateiname.
    pub name: String,
    /// Größe in Byte.
    pub size: u64,
    /// Zustand laut Name.
    pub state: Condition,
}

/// Ordner der Backups.
pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

/// Arbeitsordner eines Laufs; es gibt immer nur einen.
fn work_dir(data_dir: &Path) -> PathBuf {
    dir(data_dir).join("tmp")
}

/// `JJJJMMTT-HHMMSS` in UTC.
fn stamp(ts: i64) -> String {
    let t =
        time::OffsetDateTime::from_unix_timestamp(ts).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

fn file_name(ts: i64, state: Condition) -> String {
    format!("knowledgebase-{}{}.kbb", stamp(ts), state.mark())
}

/// Name ohne Zusatz und Endung, dazu der vermerkte Zustand.
fn split_name(name: &str) -> Option<(&str, Condition)> {
    let base = name.strip_suffix(".kbb")?;
    let marked = [Condition::Gaps, Condition::Unusable]
        .into_iter()
        .find_map(|s| Some((base.strip_suffix(s.mark())?, s)));
    Some(marked.unwrap_or((base, Condition::Healthy)))
}

/// Pfad zu einem Namen aus einer Anfrage. Nur genau die Form, die die App
/// selbst vergibt; Pfadteile sind so ausgeschlossen.
pub fn find(data_dir: &Path, name: &str) -> Option<PathBuf> {
    let (base, _) = split_name(name)?;
    let (date, time) = base.strip_prefix("knowledgebase-")?.split_once('-')?;
    let digits = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let path = dir(data_dir).join(name);
    (digits(date, 8) && digits(time, 6) && path.is_file()).then_some(path)
}

/// Vorhandene Backups, neueste zuerst.
pub fn list(data_dir: &Path) -> io::Result<Vec<Info>> {
    let entries = match fs::read_dir(dir(data_dir)) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for e in entries {
        let name = e?.file_name();
        if let Some((name, path)) = name
            .to_str()
            .and_then(|n| Some((n.to_owned(), find(data_dir, n)?)))
        {
            let size = fs::metadata(path)?.len();
            let state = split_name(&name).map_or(Condition::Healthy, |(_, s)| s);
            out.push(Info { name, size, state });
        }
    }
    // Der Zeitpunkt steht sortierbar im Namen.
    out.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(out)
}

fn remove_dir(p: &Path) -> io::Result<()> {
    match fs::remove_dir_all(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Räumt Reste abgebrochener Läufe weg (beim Start des Servers).
pub fn clean(data_dir: &Path) -> io::Result<()> {
    remove_dir(&work_dir(data_dir))?;
    remove_dir(&part_dir(data_dir))
}

/// Hierhin wird ausgepackt, bis das Backup geprüft ist.
fn part_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("restore.part")
}

/// Legt den Arbeitsordner leer an, ruft `f` und räumt danach auf.
fn with_work_dir<T>(
    data_dir: &Path,
    f: impl FnOnce(&Path) -> Result<T, BackupError>,
) -> Result<T, BackupError> {
    let tmp = work_dir(data_dir);
    remove_dir(&tmp)?;
    private_dir(&tmp)?;
    let result = f(&tmp);
    if let Err(e) = remove_dir(&tmp) {
        tracing::warn!(error = %e, "Backup: Arbeitsordner nicht entfernt");
    }
    result
}

/// Neue Datei, nur für den Besitzer lesbar.
fn create_file(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn sync_dir(p: &Path) -> io::Result<()> {
    File::open(p)?.sync_all()
}

/// Bricht ab, wenn nach `need` Byte weniger als [`RESERVE`] frei wäre.
fn require_space(dir: &Path, need: u64) -> Result<(), BackupError> {
    let free = blobs::free_space(dir)?;
    let need = need.saturating_add(RESERVE);
    if free < need {
        return Err(BackupError::NoSpace { need, free });
    }
    Ok(())
}

/// Alle Dateien laut Datenbank.
fn stored_blobs(c: &Connection) -> Result<Vec<Stored>, DbError> {
    let mut stmt = c.prepare("SELECT name, sha256, size FROM blobs ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        Ok(Stored {
            name: r.get(0)?,
            sha256: r.get(1)?,
            size: r.get::<_, i64>(2)?.unsigned_abs(),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Größe der Datenbank samt WAL.
fn db_size(data_dir: &Path) -> io::Result<u64> {
    let path = db::db_path(data_dir);
    let wal = fs::metadata(path.with_extension("db-wal")).map_or(0, |m| m.len());
    Ok(fs::metadata(path)?.len().saturating_add(wal))
}

// ------------------------------------------------------------ Erstellen

/// Schreibt und rechnet dabei die Prüfsumme mit.
struct MacWriter<'a> {
    out: BufWriter<File>,
    mac: Hmac<Sha256>,
    progress: &'a Progress,
}

impl Write for MacWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.out.write_all(buf)?;
        self.mac.update(buf);
        self.progress.add(buf.len() as u64);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Erstellt ein Backup, prüft es und legt es dann erst in die Liste.
/// `vault` ist der Inhalt der Tresor-Datei (leer bei Schlüsseldatei).
/// `hold` schützt die Dateien und muss **vor** dem Aufruf entstanden sein.
pub fn create(
    data_dir: &Path,
    keys: &Keys,
    vault: &[u8],
    hold: Hold,
    progress: &Progress,
) -> Result<(String, Report), BackupError> {
    private_dir(&dir(data_dir))?;
    with_work_dir(data_dir, |tmp| {
        let snapshot = tmp.join("snapshot.db");
        let stored = {
            let live = db::open_keyed(&db::db_path(data_dir), &keys.db)?;
            let files: i64 =
                live.query_row("SELECT coalesce(sum(size), 0) FROM blobs", [], |r| r.get(0))?;
            let files = files.unsigned_abs();
            let db_size = db_size(data_dir)?;
            // Verschlüsselte Dateien sind minimal größer; die Datenbank liegt
            // kurz zweimal da.
            let need = (files + files / 1000).saturating_add(db_size.saturating_mul(2));
            require_space(tmp, need)?;
            progress.begin(false, files.saturating_add(db_size));
            db::copy_to(&live, &keys.db, &snapshot)?;
            stored_blobs(&db::open_keyed(&snapshot, &keys.db)?)?
        };
        let now = token::now();
        let part = tmp.join("backup.kbb");
        write_file(
            &part,
            data_dir,
            keys,
            (now, vault),
            &snapshot,
            &stored,
            progress,
        )?;
        drop(hold);
        fs::remove_file(&snapshot)?;
        let report = extract(&part, keys, &tmp.join("check.db"), None, progress)?;
        // Zwei Backups in derselben Sekunde überschreiben sich nicht.
        let state = if report.damaged > 0 {
            Condition::Gaps
        } else {
            Condition::Healthy
        };
        let taken = |t, state| dir(data_dir).join(file_name(t, state)).exists();
        let name = (now..)
            .find(|t| {
                ![Condition::Healthy, Condition::Gaps, Condition::Unusable]
                    .into_iter()
                    .any(|s| taken(*t, s))
            })
            .map(|t| file_name(t, state))
            .ok_or(BackupError::NotABackup)?;
        fs::rename(&part, dir(data_dir).join(&name))?;
        sync_dir(&dir(data_dir))?;
        if report.damaged == 0 {
            prune(data_dir, &name)?;
        }
        Ok((name, report))
    })
}

/// Merkt sich im Namen, was eine Prüfung gefunden hat; besser wird ein Zustand nie.
pub fn mark(data_dir: &Path, name: &str, state: Condition) -> io::Result<()> {
    let Some((base, before)) = split_name(name) else {
        return Ok(());
    };
    if state <= before {
        return Ok(());
    }
    let dir = dir(data_dir);
    fs::rename(
        dir.join(name),
        dir.join(format!("{base}{}.kbb", state.mark())),
    )?;
    sync_dir(&dir)
}

/// Behält [`KEEP`] Backups: Zuerst fallen die unbrauchbaren weg, dann die mit
/// Lücken, dann die ältesten. `new` bleibt immer, auch wenn die Uhr falsch
/// geht. Nur nach einem heilen Backup aufrufen: Sonst verschwänden nach und
/// nach die Backups mit den letzten heilen Fassungen beschädigter Dateien.
fn prune(data_dir: &Path, new: &str) -> io::Result<()> {
    let mut old = list(data_dir)?;
    old.retain(|i| i.name != new);
    // Bleibt innerhalb jeder Gruppe nach Alter sortiert.
    old.sort_by_key(|i| i.state);
    for i in old.iter().skip(KEEP - 1) {
        fs::remove_file(dir(data_dir).join(&i.name))?;
        tracing::info!(name = %i.name, "Altes Backup entfernt");
    }
    Ok(())
}

fn write_file(
    target: &Path,
    data_dir: &Path,
    keys: &Keys,
    (created, vault): (i64, &[u8]),
    snapshot: &Path,
    stored: &[Stored],
    progress: &Progress,
) -> Result<(), BackupError> {
    let mut w = MacWriter {
        out: BufWriter::with_capacity(BUFFER, create_file(target)?),
        mac: keys.mac.clone(),
        progress,
    };
    let vault_len = u32::try_from(vault.len())
        .ok()
        .filter(|n| *n <= MAX_VAULT)
        .ok_or_else(|| io::Error::other("Tresor-Datei zu groß"))?;
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(&created.to_be_bytes());
    header.extend_from_slice(&vault_len.to_be_bytes());
    header.extend_from_slice(vault);
    w.write_all(&header)?;
    w.write_all(&keys.header_mac(&header))?;

    let mut db = File::open(snapshot)?;
    let len = db.metadata()?.len();
    w.write_all(&len.to_be_bytes())?;
    if io::copy(&mut db, &mut w)? != len {
        return Err(io::Error::other("Kopie der Datenbank änderte sich").into());
    }
    let blob_dir = data_dir.join("blobs");
    for s in stored {
        let open = File::open(blobs::file_in(&blob_dir, &s.name))
            .and_then(|f| Ok((f.metadata()?.len(), f)));
        let (len, file) = match open {
            Ok(v) => v,
            // Ein Backup mit Lücke ist besser als keines; die Prüfung zählt sie.
            Err(e) => {
                tracing::error!(error = %e, "Backup: Datei der Ablage fehlt oder ist nicht lesbar");
                continue;
            }
        };
        w.write_all(&[1])?;
        w.write_all(&s.name)?;
        w.write_all(&len.to_be_bytes())?;
        copy_padded(file, len, &mut w)?;
    }
    w.write_all(&[0])?;
    let MacWriter { mut out, mac, .. } = w;
    out.write_all(&mac.finalize().into_bytes())?;
    out.into_inner()
        .map_err(io::IntoInnerError::into_error)?
        .sync_all()?;
    Ok(())
}

/// Kopiert genau `len` Byte. Lässt sich die Quelle nicht zu Ende lesen
/// (defekte Platte), folgen Nullen; die Prüfung zählt die Datei als beschädigt.
fn copy_padded(mut from: impl Read, len: u64, to: &mut impl Write) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut left = len;
    while left > 0 {
        let want = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        let Some(room) = buf.get_mut(..want) else {
            break;
        };
        let n = match from.read(room) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                tracing::error!(error = %e, "Backup: Datei der Ablage nicht zu Ende lesbar");
                break;
            }
        };
        to.write_all(room.get(..n).unwrap_or_default())?;
        left -= n as u64;
    }
    io::copy(&mut io::repeat(0).take(left), to)?;
    Ok(())
}

// ------------------------------------------------------------ Lesen

/// Prüft ein vorhandenes Backup vollständig, ohne etwas zu ändern.
pub fn verify(
    data_dir: &Path,
    file: &Path,
    keys: &Keys,
    progress: &Progress,
) -> Result<Report, BackupError> {
    with_work_dir(data_dir, |tmp| {
        extract(file, keys, &tmp.join("check.db"), None, progress)
    })
}

/// Anfang eines Backups.
struct Header {
    raw: Vec<u8>,
    vault: Vec<u8>,
}

fn array<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn read_header(r: &mut impl Read) -> Result<Header, BackupError> {
    let magic: [u8; MAGIC.len()] = array(r).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => BackupError::NotABackup,
        _ => e.into(),
    })?;
    if magic != *MAGIC {
        return Err(BackupError::NotABackup);
    }
    let created: [u8; 8] = array(r)?;
    let len: [u8; 4] = array(r)?;
    if u32::from_be_bytes(len) > MAX_VAULT {
        return Err(BackupError::NotABackup);
    }
    let mut vault = vec![0; u32::from_be_bytes(len) as usize];
    r.read_exact(&mut vault)?;
    let raw = [&magic[..], &created, &len, &vault].concat();
    Ok(Header { raw, vault })
}

/// Tresor-Datei aus dem Kopf (noch ungeprüft, der Schlüssel kommt erst aus
/// ihr); leer, wenn das Backup zu einer Schlüsseldatei gehört.
pub fn vault_of(file: &Path) -> Result<Vec<u8>, BackupError> {
    Ok(read_header(&mut File::open(file)?)?.vault)
}

/// Prüft das ganze Backup und schreibt die Datenbank nach `db_file`, mit
/// `blob_dir` auch alle Dateien dorthin.
fn extract(
    file: &Path,
    keys: &Keys,
    db_file: &Path,
    blob_dir: Option<&Path>,
    progress: &Progress,
) -> Result<Report, BackupError> {
    let mut f = File::open(file)?;
    let total = f.metadata()?.len();
    progress.begin(true, total.saturating_mul(2));

    // Erst Schlüssel und Prüfsumme, dann der Inhalt.
    let header = read_header(&mut f)?;
    let header_mac: [u8; 32] = array(&mut f)?;
    if !token::ct_eq(&header_mac, &keys.header_mac(&header.raw)) {
        return Err(BackupError::WrongKey);
    }
    let body = f.stream_position()?;
    let end = total.checked_sub(MAC_LEN).ok_or(BackupError::Damaged)?;
    f.seek(SeekFrom::Start(0))?;
    let mut mac = keys.mac.clone();
    let mut left = end;
    let mut buf = vec![0u8; BUFFER];
    while left > 0 {
        let want = usize::try_from(left).unwrap_or(usize::MAX).min(BUFFER);
        let part = buf.get_mut(..want).ok_or(BackupError::Damaged)?;
        f.read_exact(part)?;
        mac.update(part);
        progress.add(want as u64);
        left -= want as u64;
    }
    let sum: [u8; 32] = array(&mut f)?;
    if !token::ct_eq(&sum, &mac.finalize().into_bytes()) {
        return Err(BackupError::Damaged);
    }

    f.seek(SeekFrom::Start(body))?;
    let mut r = BufReader::with_capacity(BUFFER, f);
    let len = u64::from_be_bytes(array(&mut r)?);
    require_space(db_file.parent().ok_or(BackupError::Damaged)?, len)?;
    let mut out = create_file(db_file)?;
    if io::copy(&mut (&mut r).take(len), &mut out)? != len {
        return Err(BackupError::Damaged);
    }
    out.sync_all()?;
    progress.add(len);
    let stored = {
        let c = db::open_keyed(db_file, &keys.db)?;
        db::check_copy(&c)?;
        stored_blobs(&c)?
    };
    let files = stored.len();
    let mut open: HashMap<[u8; 32], Stored> = stored.into_iter().map(|s| (s.name, s)).collect();
    loop {
        match array(&mut r)? {
            [0] => break,
            [1] => {}
            _ => return Err(BackupError::Damaged),
        }
        let name: [u8; 32] = array(&mut r)?;
        let len = u64::from_be_bytes(array(&mut r)?);
        let mut part = (&mut r).take(len);
        let intact = match (open.get(&name), blob_dir) {
            (None, _) => false,
            (Some(s), None) => is_intact(&mut part, s, keys)?,
            (Some(s), Some(dir)) => {
                let target = blobs::file_in(dir, &name);
                private_dir(target.parent().ok_or(BackupError::Damaged)?)?;
                let mut out = create_file(&target)?;
                io::copy(&mut part, &mut out)?;
                out.sync_all()?;
                is_intact(File::open(&target)?, s, keys)?
            }
        };
        if intact {
            open.remove(&name);
        }
        io::copy(&mut part, &mut io::sink())?;
        if part.limit() > 0 {
            return Err(BackupError::Damaged);
        }
        progress.add(len);
    }
    if r.stream_position()? != end {
        return Err(BackupError::Damaged);
    }
    Ok(Report {
        files,
        damaged: open.len(),
    })
}

/// Lässt sich die Datei entschlüsseln, und stimmt sie mit der Datenbank überein?
fn is_intact(from: impl Read, s: &Stored, keys: &Keys) -> Result<bool, BackupError> {
    let checked = blobs::Reader::new(from, keys.blobs.clone()).and_then(|mut r| r.check(s, |_| {}));
    match checked {
        Ok(()) => Ok(true),
        Err(BlobError::Io(e)) => Err(e.into()),
        Err(_) => Ok(false),
    }
}

// ------------------------------------------------------------ Einspielen

/// Fertig ausgepackt, aber noch nicht an seinem Platz.
fn ready_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("restore")
}

/// Hier sammeln sich beim Tausch die alten Daten. Der feste Name sorgt dafür,
/// dass sie auch nach einem Abbruch zusammenbleiben.
fn aside_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("restore.old")
}

/// Packt ein Backup aus, prüft es und tauscht es gegen die vorhandenen Daten.
/// Bis zum Tausch bleibt alles, wie es war. Liefert den Ordner mit den alten
/// Daten, falls es welche gab. Der Server darf dabei nicht laufen.
pub fn restore(
    data_dir: &Path,
    file: &Path,
    keys: &Keys,
) -> Result<(Report, Option<PathBuf>), BackupError> {
    // Ein früheres Einspielen zuerst zu Ende bringen.
    if let Some(old) = finish_restore(data_dir)? {
        tracing::warn!(alt = %old.display(), "Früheres Einspielen abgeschlossen");
    }
    let part = part_dir(data_dir);
    remove_dir(&part)?;
    private_dir(&part.join("db"))?;
    private_dir(&part.join("blobs"))?;
    let result = unpack(&part, file, keys);
    let report = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = remove_dir(&part);
            return Err(e);
        }
    };
    // Ab hier gilt das Backup; was folgt, holt sonst der nächste Start nach.
    fs::rename(&part, ready_dir(data_dir))?;
    sync_dir(data_dir)?;
    Ok((report, finish_restore(data_dir)?))
}

fn unpack(part: &Path, file: &Path, keys: &Keys) -> Result<Report, BackupError> {
    require_space(part, fs::metadata(file)?.len())?;
    let vault = vault_of(file)?;
    let db_file = db::db_path(part);
    let blob_dir = part.join("blobs");
    let report = extract(file, keys, &db_file, Some(&blob_dir), &Progress::default())?;
    // Alte Anmeldungen und bekannte Geräte leben nicht wieder auf, auch später
    // widerrufene nicht.
    let c = db::open_keyed(&db_file, &keys.db)?;
    c.execute("DELETE FROM sessions", [])?;
    // Backups älterer Versionen haben diese Tabelle noch nicht.
    if c.table_exists(None, "login_devices")? {
        c.execute("DELETE FROM login_devices", [])?;
    }
    drop(c);
    if !vault.is_empty() {
        let mut f = create_file(&crate::vault::path(part))?;
        f.write_all(&vault)?;
        f.sync_all()?;
    }
    sync_tree(part)?;
    Ok(report)
}

/// Macht alle Ordner unter `dir` dauerhaft (die Dateien sind es schon).
fn sync_tree(dir: &Path) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            sync_tree(&e.path())?;
        }
    }
    sync_dir(dir)
}

/// Bringt ausgepackte Daten an ihren Platz und hebt die alten auf. Nach einem
/// Abbruch an jeder Stelle einfach noch einmal aufrufen; ohne ausgepackte
/// Daten passiert nichts.
pub fn finish_restore(data_dir: &Path) -> io::Result<Option<PathBuf>> {
    let (ready, aside) = (ready_dir(data_dir), aside_dir(data_dir));
    if ready.exists() {
        for sub in ["db", "blobs"] {
            let (from, to) = (ready.join(sub), data_dir.join(sub));
            if !from.exists() {
                continue;
            }
            if to.exists() {
                private_dir(&aside)?;
                fs::rename(&to, aside.join(sub))?;
                sync_dir(&aside)?;
            }
            fs::rename(&from, &to)?;
            sync_dir(data_dir)?;
        }
        fs::remove_dir(&ready)?;
        sync_dir(data_dir)?;
    }
    if !aside.exists() {
        return Ok(None);
    }
    let old = (token::now()..)
        .map(|t| data_dir.join(format!("before-restore-{}", stamp(t))))
        .find(|p| !p.exists())
        .ok_or_else(|| io::Error::other("kein freier Name"))?;
    fs::rename(&aside, &old)?;
    sync_dir(data_dir)?;
    Ok(Some(old))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::Db,
        entries::{self, Details, NewFile},
        users,
    };

    fn master(b: u8) -> MasterKey {
        MasterKey::from_derived(&[b; 32])
    }

    struct World {
        dir: tempfile::TempDir,
        db: Db,
        anna: i64,
        space: i64,
    }

    impl World {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = Db::open(dir.path(), &master(3)).unwrap();
            let (anna, space) = db
                .call(|c| {
                    let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", true)?;
                    c.execute(
                        "INSERT INTO sessions VALUES (zeroblob(32), ?1, zeroblob(32), 0, 0, '', '', 0)",
                        [anna],
                    )?;
                    crate::devices::remember(c, anna, None)?;
                    Ok((anna, c.query_row("SELECT id FROM spaces", [], |r| r.get(0))?))
                })
                .await
                .unwrap();
            Self {
                dir,
                db,
                anna,
                space,
            }
        }

        fn data(&self) -> &Path {
            self.dir.path()
        }

        async fn put(&self, title: &str, data: &[u8]) -> Stored {
            let f = NewFile {
                space_id: self.space,
                title: title.into(),
                file_name: Some(title.into()),
                media_type: None,
                place: Some(Details::default()),
                parent: None,
            };
            let id = entries::store_file(&self.db, self.anna, f, data, 10_000_000)
                .await
                .unwrap()
                .unwrap()
                .id;
            let anna = self.anna;
            self.db
                .call(move |c| entries::get(c, anna, id, crate::spaces::Role::Read))
                .await
                .unwrap()
                .unwrap()
                .blob
                .unwrap()
        }

        async fn backup(&self, vault: &[u8]) -> (PathBuf, Report) {
            let hold = self.db.blobs().hold().await;
            let keys = self.db.backup_keys();
            let (name, report) =
                create(self.data(), &keys, vault, hold, &Progress::default()).unwrap();
            (find(self.data(), &name).unwrap(), report)
        }
    }

    fn big() -> Vec<u8> {
        (0..200_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn check(w: &World, file: &Path, key: u8) -> Result<Report, BackupError> {
        let keys = Keys::new(&master(key)).unwrap();
        verify(w.data(), file, &keys, &Progress::default())
    }

    #[tokio::test]
    async fn roundtrip_into_an_empty_directory() {
        let w = World::new().await;
        let a = w.put("Bankauszug.txt", b"Geheimer Kontostand").await;
        let b = w.put("gross.bin", &big()).await;
        let (file, report) = w.backup(b"").await;
        assert_eq!((report.files, report.damaged), (2, 0));
        // Nichts davon steht im Klartext darin.
        let raw = fs::read(&file).unwrap();
        for word in ["Kontostand", "Bankauszug", "SQLite format 3", "anna"] {
            assert!(!raw.windows(word.len()).any(|x| x == word.as_bytes()));
        }
        assert!(!work_dir(w.data()).exists());

        let target = tempfile::tempdir().unwrap();
        let keys = Keys::new(&master(3)).unwrap();
        let (report, old) = restore(target.path(), &file, &keys).unwrap();
        assert_eq!((report.files, report.damaged, old), (2, 0, None));
        let db = Db::open(target.path(), &master(3)).unwrap();
        assert_eq!(
            db.blobs().read_all(&a).await.unwrap(),
            b"Geheimer Kontostand"
        );
        assert_eq!(db.blobs().read_all(&b).await.unwrap(), big());
        let counts: (i64, i64) = db
            .call(|c| {
                Ok(c.query_row(
                    "SELECT (SELECT count(*) FROM users), (SELECT count(*) FROM sessions) \
                     + (SELECT count(*) FROM login_devices)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(counts, (1, 0), "Konten ja, Anmeldungen nein");
    }

    #[tokio::test]
    async fn restore_keeps_the_old_data_aside() {
        let w = World::new().await;
        let a = w.put("a", b"alt").await;
        let vault = b"knowledgebase-vault v1\n";
        let (file, _) = w.backup(vault).await;
        assert_eq!(vault_of(&file).unwrap(), vault);
        let later = w.put("b", b"spaeter").await;
        let keys = w.db.backup_keys();
        drop(w.db);
        let (_, old) = restore(w.dir.path(), &file, &keys).unwrap();
        let old = old.unwrap();
        assert!(db::db_path(&old).exists());
        assert!(blobs::file_in(&old.join("blobs"), &later.name).exists());
        assert_eq!(
            fs::read(crate::vault::path(w.dir.path())).unwrap(),
            vault,
            "Tresor-Datei kommt aus dem Backup"
        );
        assert!(file.exists(), "Backups bleiben");
        let db = Db::open(w.dir.path(), &master(3)).unwrap();
        assert!(db.blobs().read_all(&a).await.is_ok());
        assert!(db.blobs().read_all(&later).await.is_err());
    }

    #[tokio::test]
    async fn interrupted_restore_is_finished() {
        // So viele Schritte des Tauschs sind vor dem Abbruch noch gelungen.
        for steps in 0..=6 {
            let w = World::new().await;
            let a = w.put("a", b"x").await;
            let (file, _) = w.backup(b"").await;
            let keys = w.db.backup_keys();
            drop(w.db);
            let data = w.dir.path();
            fs::write(data.join("db/alt"), b"").unwrap();
            fs::write(data.join("blobs/alt"), b"").unwrap();
            let (ready, aside) = (ready_dir(data), aside_dir(data));
            private_dir(&ready.join("db")).unwrap();
            private_dir(&ready.join("blobs")).unwrap();
            unpack(&ready, &file, &keys).unwrap();
            private_dir(&aside).unwrap();
            let moves = [
                (data.join("db"), aside.join("db")),
                (ready.join("db"), data.join("db")),
                (data.join("blobs"), aside.join("blobs")),
                (ready.join("blobs"), data.join("blobs")),
            ];
            for (from, to) in moves.iter().take(steps) {
                fs::rename(from, to).unwrap();
            }
            if steps >= 5 {
                fs::remove_dir(&ready).unwrap();
            }
            if steps == 6 {
                // Alles fertig: Es gibt nichts mehr zu tun.
                fs::rename(&aside, data.join("before-restore-x")).unwrap();
            }
            let old = finish_restore(data).unwrap();
            let old = old.unwrap_or_else(|| data.join("before-restore-x"));
            assert!(old.join("db/alt").exists(), "Schritt {steps}");
            assert!(old.join("blobs/alt").exists(), "Schritt {steps}");
            assert!(!ready.exists() && !aside.exists());
            assert_eq!(finish_restore(data).unwrap(), None);
            let db = Db::open(data, &master(3)).unwrap();
            assert!(db.blobs().read_all(&a).await.is_ok());
        }
    }

    #[tokio::test]
    async fn every_change_is_noticed() {
        let w = World::new().await;
        w.put("a", &big()).await;
        let (file, _) = w.backup(b"").await;
        assert!(check(&w, &file, 3).is_ok());
        assert!(matches!(check(&w, &file, 4), Err(BackupError::WrongKey)));
        let good = fs::read(&file).unwrap();
        let bad = w.data().join("bad.kbb");
        let n = good.len();
        for at in [0, 8, 12, 20, 40, 60, 5000, n / 2, n - 40, n - 33, n - 1] {
            let mut b = good.clone();
            b[at] ^= 1;
            fs::write(&bad, &b).unwrap();
            assert!(check(&w, &bad, 3).is_err(), "Byte {at}");
        }
        for len in [0, 5, 9, 30, 53, 60, 100, n / 2, n - 32, n - 1] {
            fs::write(&bad, &good[..len]).unwrap();
            assert!(check(&w, &bad, 3).is_err(), "Länge {len}");
        }
        fs::write(&bad, [&good[..], b"x"].concat()).unwrap();
        assert!(check(&w, &bad, 3).is_err(), "angehängt");
        // Ein beschädigtes Backup ändert beim Einspielen nichts.
        let keys = w.db.backup_keys();
        assert!(restore(w.data(), &bad, &keys).is_err());
        assert!(!w.data().join("restore.part").exists());
        assert!(!ready_dir(w.data()).exists());
        assert!(w.db.ping().await);
    }

    #[tokio::test]
    async fn damaged_originals_are_counted() {
        let w = World::new().await;
        let a = w.put("a", &big()).await;
        let b = w.put("b", b"fehlt").await;
        w.put("c", b"heil").await;
        let at = |s: &Stored| blobs::file_in(&w.data().join("blobs"), &s.name);
        fs::remove_file(at(&b)).unwrap();
        let mut raw = fs::read(at(&a)).unwrap();
        raw[70_000] ^= 1;
        fs::write(at(&a), raw).unwrap();
        let (file, report) = w.backup(b"").await;
        assert_eq!((report.files, report.damaged), (3, 2));
        assert_eq!(list(w.data()).unwrap()[0].state, Condition::Gaps);
        assert_eq!(check(&w, &file, 3).unwrap(), report);
    }

    #[test]
    fn unreadable_rest_becomes_zeros() {
        let mut out = Vec::new();
        copy_padded(&b"abc"[..], 5, &mut out).unwrap();
        assert_eq!(out, b"abc\0\0");
    }

    #[tokio::test]
    async fn nothing_is_removed_while_held() {
        let w = World::new().await;
        let a = w.put("a", b"x").await;
        let hold = w.db.blobs().hold().await;
        w.db.call(|c| Ok(c.execute("DELETE FROM entries", [])?))
            .await
            .unwrap();
        assert_eq!(entries::collect_garbage(&w.db).await.unwrap(), 0);
        assert!(w.db.blobs().read_all(&a).await.is_ok());
        drop(hold);
        assert_eq!(entries::collect_garbage(&w.db).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn keeps_the_newest() {
        let w = World::new().await;
        for day in 1..=KEEP {
            private_dir(&dir(w.data())).unwrap();
            let name = format!("knowledgebase-2025010{day}-120000.kbb");
            fs::write(dir(w.data()).join(name), b"x").unwrap();
        }
        fs::write(dir(w.data()).join("fremd.kbb"), b"x").unwrap();
        let (file, _) = w.backup(b"").await;
        let names: Vec<_> = list(w.data())
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names.len(), KEEP);
        assert!(file.ends_with(&names[0]));
        assert!(!names.contains(&"knowledgebase-20250101-120000.kbb".to_owned()));
        assert!(dir(w.data()).join("fremd.kbb").exists());
        // Geht die Uhr nach, verschwindet trotzdem nicht das neue Backup.
        fs::remove_dir_all(dir(w.data())).unwrap();
        private_dir(&dir(w.data())).unwrap();
        for day in 1..=KEEP {
            let name = format!("knowledgebase-2999010{day}-120000.kbb");
            fs::write(dir(w.data()).join(name), b"x").unwrap();
        }
        let (file, _) = w.backup(b"").await;
        assert!(file.exists());
        assert_eq!(list(w.data()).unwrap().len(), KEEP);
        // Ein Backup mit Lücken verdrängt kein altes.
        let gone = w.put("weg", b"weg").await;
        fs::remove_file(blobs::file_in(&w.data().join("blobs"), &gone.name)).unwrap();
        assert_eq!(w.backup(b"").await.1.damaged, 1);
        assert_eq!(list(w.data()).unwrap().len(), KEEP + 1);
    }

    #[tokio::test]
    async fn damaged_backups_go_first() {
        let w = World::new().await;
        private_dir(&dir(w.data())).unwrap();
        let path = |n: &str| dir(w.data()).join(n);
        let healthy = |day| format!("knowledgebase-2025010{day}-120000.kbb");
        // Die beiden ältesten sind heil, die beiden neuesten unbrauchbar.
        for day in 1..=8 {
            fs::write(path(&healthy(day)), b"x").unwrap();
            let state = match day {
                1 | 2 => Condition::Healthy,
                3..=6 => Condition::Gaps,
                _ => Condition::Unusable,
            };
            mark(w.data(), &healthy(day), state).unwrap();
        }
        let (new, _) = w.backup(b"").await;
        let all = list(w.data()).unwrap();
        let left: Vec<_> = all.iter().map(|i| (i.name.as_str(), i.state)).collect();
        let new = new.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            left,
            [
                (new, Condition::Healthy),
                (
                    "knowledgebase-20250106-120000-mit-luecken.kbb",
                    Condition::Gaps
                ),
                (
                    "knowledgebase-20250105-120000-mit-luecken.kbb",
                    Condition::Gaps
                ),
                ("knowledgebase-20250102-120000.kbb", Condition::Healthy),
                ("knowledgebase-20250101-120000.kbb", Condition::Healthy),
            ]
        );
        // Ein Zustand wird nie besser, nur schlechter.
        mark(w.data(), left[1].0, Condition::Healthy).unwrap();
        assert!(find(w.data(), left[1].0).is_some());
        mark(w.data(), left[1].0, Condition::Unusable).unwrap();
        let worse = "knowledgebase-20250106-120000-unbrauchbar.kbb";
        assert!(find(w.data(), worse).is_some());
        // Was eine Prüfung über das Backup sagt.
        assert_eq!(
            Condition::of(&Err(BackupError::Damaged)),
            Condition::Unusable
        );
        assert_eq!(
            Condition::of(&Err(BackupError::NotABackup)),
            Condition::Unusable
        );
        assert_eq!(
            Condition::of(&Err(BackupError::WrongKey)),
            Condition::Healthy
        );
    }

    #[test]
    fn only_own_names() {
        let d = tempfile::tempdir().unwrap();
        private_dir(&dir(d.path())).unwrap();
        let good = "knowledgebase-20261223-031500.kbb";
        assert_eq!(find(d.path(), good), None, "gibt es nicht");
        fs::write(dir(d.path()).join(good), b"").unwrap();
        fs::write(d.path().join(good), b"").unwrap();
        assert!(find(d.path(), good).is_some());
        for bad in [
            "../knowledgebase-20261223-031500.kbb",
            "knowledgebase-../../x-031500.kbb",
            "knowledgebase-20261223-031500.kbb/",
            "knowledgebase-2026122-0315000.kbb",
            "knowledgebase-20261223-031500-x.kbb",
            "knowledgebase-20261223-031500-mit-luecken-unbrauchbar.kbb",
            "",
        ] {
            assert_eq!(find(d.path(), bad), None, "{bad}");
        }
    }
}
