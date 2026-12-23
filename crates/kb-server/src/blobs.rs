//! Verschlüsselte Dateiablage.
//!
//! - **Inhalt:** XChaCha20-Poly1305 in Blöcken zu 64 KiB (STREAM-Aufbau): Nonce =
//!   19 zufällige Bytes pro Datei + Blockzähler (32 Bit) + Kennzeichen „letzter
//!   Block“. Abschneiden, Umsortieren oder Anhängen von Blöcken fällt beim Lesen auf.
//! - **Name:** HMAC-SHA-256 über die SHA-256 des Klartexts mit eigenem Schlüssel.
//!   Gleiche Dateien landen unter gleichem Namen (Doppel-Erkennung), aber am Namen
//!   lässt sich nicht prüfen, ob eine bekannte Datei vorliegt.
//! - **Klartext liegt nie auf der Platte.** Beim Schreiben wird direkt verschlüsselt
//!   in eine temporäre Datei geschrieben und erst danach umbenannt.
//! - Beim Lesen werden Größe und SHA-256 mit den Werten aus der DB verglichen.
//!
//! Aufbau: `blobs/tmp/` für laufende Uploads, `blobs/ab/cd/<64 hex>` für Dateien.
//! Schreiben (Abschluss) und Aufräumen laufen unter derselben Sperre
//! ([`BlobStore::lock`]), damit das Aufräumen keine Datei löscht, die ein
//! gleichzeitiger Upload gerade als vorhanden erkannt hat.

use std::{
    fmt,
    io::{Read, Seek as _},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::{Mutex, MutexGuard},
};

use crate::{
    keys::{MasterKey, Purpose},
    token,
};

/// Kennung und Formatversion am Dateianfang.
const MAGIC: &[u8; 4] = b"KBB\x01";
/// Länge des zufälligen Nonce-Präfixes.
const PREFIX_LEN: usize = 19;
/// Kopf: Kennung plus Präfix.
const HEADER_LEN: usize = MAGIC.len() + PREFIX_LEN;
/// Klartext pro Block.
const CHUNK: usize = 64 * 1024;
/// Länge des Authentifizierungs-Tags.
const TAG: usize = 16;

/// So viel Platz bleibt auf dem Datenträger für Datenbank und Betrieb frei.
pub const RESERVE: u64 = 256 * 1024 * 1024;
/// Nach so vielen Blöcken (16 MiB) prüft ein Upload den freien Platz erneut.
const SPACE_CHECK_EVERY: u32 = 256;

/// Freier Platz auf dem Datenträger von `dir` in Byte.
pub fn free_space(dir: &Path) -> std::io::Result<u64> {
    let s = rustix::fs::statvfs(dir)?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}

/// Meldung für die Seite, wenn nur noch die Reserve frei ist.
pub const NO_SPACE: &str =
    "Auf dem Server ist nicht mehr genug Speicherplatz frei. Bitte der Verwaltung Bescheid geben.";

/// Fehler der Dateiablage.
#[derive(Debug)]
pub enum BlobError {
    /// Dateisystem.
    Io(std::io::Error),
    /// Datei größer als erlaubt.
    TooLarge,
    /// Auf dem Datenträger ist nur noch die Reserve frei.
    NoSpace,
    /// Datei fehlt.
    Missing,
    /// Entschlüsselung oder Prüfsumme schlägt fehl (manipuliert oder beschädigt).
    Corrupt,
}

impl fmt::Display for BlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "Dateiablage: {e}"),
            Self::TooLarge => f.write_str("Datei zu groß"),
            Self::NoSpace => f.write_str("Zu wenig freier Speicherplatz auf dem Datenträger"),
            Self::Missing => f.write_str("Datei fehlt in der Ablage"),
            Self::Corrupt => f.write_str("Datei in der Ablage ist beschädigt oder manipuliert"),
        }
    }
}

impl std::error::Error for BlobError {}

impl From<std::io::Error> for BlobError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Ergebnis eines Uploads, noch nicht abgeschlossen.
#[derive(Debug)]
pub struct Pending {
    tmp: PathBuf,
    /// SHA-256 des Klartexts.
    pub sha256: [u8; 32],
    /// Größe des Klartexts.
    pub size: u64,
}

/// Abgeschlossen gespeicherte Datei.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored {
    /// HMAC-Name in der Ablage.
    pub name: [u8; 32],
    /// SHA-256 des Klartexts.
    pub sha256: [u8; 32],
    /// Größe des Klartexts.
    pub size: u64,
}

/// Verschlüsselte Ablage unter `data_dir/blobs`.
pub struct BlobStore {
    dir: PathBuf,
    cipher: XChaCha20Poly1305,
    /// HMAC mit dem Namens-Schlüssel, einmal vorbereitet und pro Name geklont.
    name_mac: Hmac<Sha256>,
    lock: Mutex<()>,
    /// Laufende Backups; solange löscht das Aufräumen nichts.
    holds: Arc<AtomicUsize>,
}

impl fmt::Debug for BlobStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobStore")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// Nachweis, dass die Ablage-Sperre gehalten wird.
pub struct Guard<'a> {
    _held: MutexGuard<'a, ()>,
}

/// Solange es lebt, löscht das Aufräumen keine Dateien (siehe [`BlobStore::hold`]).
#[derive(Debug)]
pub struct Hold(Arc<AtomicUsize>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Verschlüsselung der Dateien in der Ablage.
pub fn cipher(master: &MasterKey) -> XChaCha20Poly1305 {
    let key = master.derive(Purpose::Blobs);
    XChaCha20Poly1305::new(&(*key).into())
}

/// Ort einer Datei unter dem Ordner der Ablage.
pub fn file_in(dir: &Path, name: &[u8; 32]) -> PathBuf {
    let hex = token::hex(name);
    dir.join(&hex[..2]).join(&hex[2..4]).join(hex)
}

fn nonce(prefix: &[u8; PREFIX_LEN], index: u32, last: bool) -> XNonce {
    let mut n = [0u8; 24];
    n[..PREFIX_LEN].copy_from_slice(prefix);
    n[PREFIX_LEN..PREFIX_LEN + 4].copy_from_slice(&index.to_be_bytes());
    n[23] = u8::from(last);
    XNonce::from(n)
}

pub(crate) fn private_dir(p: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}

impl BlobStore {
    /// Öffnet die Ablage, legt Ordner an und räumt abgebrochene Uploads weg.
    pub fn open(data_dir: &Path, master: &MasterKey) -> std::io::Result<Self> {
        let dir = data_dir.join("blobs");
        private_dir(&dir.join("tmp"))?;
        for e in std::fs::read_dir(dir.join("tmp"))? {
            let _ = std::fs::remove_file(e?.path());
        }
        Ok(Self {
            dir,
            cipher: cipher(master),
            name_mac: Hmac::<Sha256>::new_from_slice(master.derive(Purpose::BlobNames).as_slice())
                .map_err(std::io::Error::other)?,
            lock: Mutex::new(()),
            holds: Arc::default(),
        })
    }

    /// Schützt alle vorhandenen Dateien vor dem Aufräumen, bis das Ergebnis
    /// verworfen wird. Wartet auf ein schon laufendes Aufräumen. Hochladen und
    /// Löschen von Einträgen gehen derweil weiter.
    pub async fn hold(&self) -> Hold {
        let _guard = self.lock().await;
        self.holds.fetch_add(1, Ordering::AcqRel);
        Hold(self.holds.clone())
    }

    /// Läuft gerade ein Backup? Unter der Sperre gefragt, gilt die Antwort,
    /// solange sie gehalten wird.
    pub fn held(&self, _guard: &Guard<'_>) -> bool {
        self.holds.load(Ordering::Acquire) > 0
    }

    /// Sperre für Abschluss und Aufräumen.
    pub async fn lock(&self) -> Guard<'_> {
        Guard {
            _held: self.lock.lock().await,
        }
    }

    /// Name in der Ablage zu einer Prüfsumme.
    pub fn name_for(&self, sha256: &[u8; 32]) -> [u8; 32] {
        let mut mac = self.name_mac.clone();
        mac.update(sha256);
        mac.finalize().into_bytes().into()
    }

    fn path(&self, name: &[u8; 32]) -> PathBuf {
        file_in(&self.dir, name)
    }

    /// Scheitert, wenn auf dem Datenträger nur noch [`RESERVE`] frei ist. Ein
    /// voller Datenträger hielte sonst auch Datenbank und Backups an.
    pub fn require_room(&self) -> Result<(), BlobError> {
        if free_space(&self.dir)? < RESERVE {
            return Err(BlobError::NoSpace);
        }
        Ok(())
    }

    /// Liest `input` bis höchstens `max` Byte, verschlüsselt blockweise in eine
    /// temporäre Datei und berechnet dabei die SHA-256.
    pub async fn write(
        &self,
        mut input: impl AsyncRead + Unpin,
        max: u64,
    ) -> Result<Pending, BlobError> {
        let id = token::random32().map_err(|e| BlobError::Io(std::io::Error::other(e)))?;
        let tmp = self.dir.join("tmp").join(token::hex(&id));
        let result = self.write_inner(&mut input, max, &tmp).await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        result
    }

    async fn write_inner(
        &self,
        input: &mut (impl AsyncRead + Unpin),
        max: u64,
        tmp: &Path,
    ) -> Result<Pending, BlobError> {
        let mut prefix = [0u8; PREFIX_LEN];
        getrandom::fill(&mut prefix).map_err(|e| BlobError::Io(std::io::Error::other(e)))?;
        let mut header = Vec::with_capacity(HEADER_LEN);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&prefix);

        let mut out = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp)
            .await?;
        out.write_all(&header).await?;

        let mut hasher = Sha256::new();
        let mut size: u64 = 0;
        let mut index: u32 = 0;
        // Ein Block Vorlauf: erst wenn der nächste gelesen ist, steht fest,
        // ob der aktuelle der letzte ist.
        let mut current = read_chunk(input).await?;
        loop {
            if index.is_multiple_of(SPACE_CHECK_EVERY) {
                self.require_room()?;
            }
            size += current.len() as u64;
            if size > max {
                return Err(BlobError::TooLarge);
            }
            hasher.update(&current);
            let next = if current.len() == CHUNK {
                read_chunk(input).await?
            } else {
                Vec::new()
            };
            let last = next.is_empty();
            let ct = self
                .cipher
                .encrypt(
                    &nonce(&prefix, index, last),
                    Payload {
                        msg: &current,
                        aad: &header,
                    },
                )
                .map_err(|_| BlobError::Corrupt)?;
            out.write_all(&ct).await?;
            if last {
                break;
            }
            index = index.checked_add(1).ok_or(BlobError::TooLarge)?;
            current = next;
        }
        persist(out).await?;
        Ok(Pending {
            tmp: tmp.to_owned(),
            sha256: hasher.finalize().into(),
            size,
        })
    }

    /// Schließt einen Upload ab: legt die Datei unter ihrem Namen ab oder verwirft
    /// sie, wenn dieselbe Datei schon unversehrt vorliegt (eine beschädigte wird
    /// durch die neue ersetzt). Danach muss der Aufrufer **unter derselben Sperre**
    /// den DB-Eintrag schreiben. `true` = die Datei wurde neu abgelegt.
    pub async fn finish(
        &self,
        _guard: &Guard<'_>,
        p: Pending,
    ) -> Result<(Stored, bool), BlobError> {
        let name = self.name_for(&p.sha256);
        let target = self.path(&name);
        let cipher = self.cipher.clone();
        let root = self.dir.clone();
        let Pending { tmp, sha256, size } = p;
        let stored = Stored { name, sha256, size };
        let created = blocking(move || {
            if verify_file(&cipher, &target, &stored) {
                std::fs::remove_file(&tmp)?;
                return Ok(false);
            }
            let parent = target.parent().ok_or(BlobError::Missing)?;
            private_dir(parent)?;
            std::fs::rename(&tmp, &target)?;
            // Umbenennen und neu angelegte Ordner dauerhaft machen.
            let mut dir = Some(parent);
            while let Some(d) = dir {
                std::fs::File::open(d)?.sync_all()?;
                if d == root {
                    break;
                }
                dir = d.parent();
            }
            Ok(true)
        })
        .await?;
        Ok((stored, created))
    }

    /// Entfernt eine Datei (nur unter der Sperre, nach dem Löschen in der DB).
    pub async fn remove(&self, _guard: &Guard<'_>, name: &[u8; 32]) -> Result<(), BlobError> {
        match tokio::fs::remove_file(self.path(name)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Liest und entschlüsselt eine ganze Datei und prüft Größe und SHA-256.
    pub async fn read_all(&self, s: &Stored) -> Result<Vec<u8>, BlobError> {
        let (path, cipher, s) = (self.path(&s.name), self.cipher.clone(), *s);
        blocking(move || {
            let mut r = Reader::open(&path, cipher)?;
            let mut plain = Vec::with_capacity(usize::try_from(s.size).unwrap_or(0));
            r.check(&s, |block| plain.extend_from_slice(block))?;
            Ok(plain)
        })
        .await
    }

    /// Prüft eine Datei vollständig und öffnet sie dann zum blockweisen Lesen.
    /// Im Speicher liegt immer nur ein Block. `hold` bleibt belegt, bis die
    /// Prüfung wirklich endet, auch wenn der Aufrufer vorher aufgibt.
    pub async fn open_checked<T: Send + 'static>(
        &self,
        s: &Stored,
        hold: T,
    ) -> Result<(Reader, T), BlobError> {
        let (path, cipher, s) = (self.path(&s.name), self.cipher.clone(), *s);
        blocking(move || {
            let mut r = Reader::open(&path, cipher)?;
            r.check(&s, |_| {})?;
            r.rewind()?;
            Ok((r, hold))
        })
        .await
    }

    /// Alle Namen auf der Platte (für das Aufräumen beim Start).
    pub async fn names_on_disk(&self) -> std::io::Result<Vec<[u8; 32]>> {
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || list_names(&dir))
            .await
            .map_err(std::io::Error::other)?
    }
}

/// Liegen unter `data_dir` schon fertige Dateien? Blockierend.
pub fn any_stored(data_dir: &Path) -> std::io::Result<bool> {
    match list_names(&data_dir.join("blobs")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        names => names.map(|n| !n.is_empty()),
    }
}

fn list_names(dir: &Path) -> std::io::Result<Vec<[u8; 32]>> {
    {
        let mut out = Vec::new();
        for a in std::fs::read_dir(dir)? {
            let a = a?;
            if a.file_name() == "tmp" || !a.file_type()?.is_dir() {
                continue;
            }
            for b in std::fs::read_dir(a.path())? {
                let b = b?;
                if !b.file_type()?.is_dir() {
                    continue;
                }
                for f in std::fs::read_dir(b.path())? {
                    let f = f?;
                    if let Some(n) = f.file_name().to_str().and_then(token::unhex32) {
                        out.push(n);
                    }
                }
            }
        }
        Ok(out)
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, BlobError> + Send + 'static,
) -> Result<T, BlobError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| BlobError::Io(std::io::Error::other(e)))?
}

/// Liest eine Datei der Ablage blockweise und entschlüsselt dabei. Blockierend.
pub struct Reader<R = std::fs::File> {
    file: R,
    cipher: XChaCha20Poly1305,
    header: [u8; HEADER_LEN],
    prefix: [u8; PREFIX_LEN],
    index: u32,
    /// Nächster verschlüsselter Block; `None` nach dem letzten.
    current: Option<Vec<u8>>,
}

impl Reader {
    fn open(path: &Path, cipher: XChaCha20Poly1305) -> Result<Self, BlobError> {
        let file = std::fs::File::open(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => BlobError::Missing,
            _ => e.into(),
        })?;
        Self::new(file, cipher)
    }

    /// Zurück an den Anfang.
    fn rewind(&mut self) -> Result<(), BlobError> {
        self.file.seek(std::io::SeekFrom::Start(0))?;
        self.start()
    }
}

impl<R: Read> Reader<R> {
    /// Liest ab der aktuellen Stelle von `file`.
    pub fn new(file: R, cipher: XChaCha20Poly1305) -> Result<Self, BlobError> {
        let mut r = Self {
            file,
            cipher,
            header: [0; HEADER_LEN],
            prefix: [0; PREFIX_LEN],
            index: 0,
            current: None,
        };
        r.start()?;
        Ok(r)
    }

    /// Liest den Kopf und den ersten Block.
    fn start(&mut self) -> Result<(), BlobError> {
        self.file
            .read_exact(&mut self.header)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => BlobError::Corrupt,
                _ => e.into(),
            })?;
        self.prefix = self
            .header
            .strip_prefix(MAGIC)
            .and_then(|p| p.try_into().ok())
            .ok_or(BlobError::Corrupt)?;
        self.index = 0;
        self.current = Some(read_block(&mut self.file)?);
        Ok(())
    }

    /// Nächster Block im Klartext; `None` am Ende. Jeder Block ist
    /// authentifiziert, auch seine Stelle und das Ende der Datei.
    pub fn next_block(&mut self) -> Result<Option<Vec<u8>>, BlobError> {
        let Some(current) = self.current.take() else {
            return Ok(None);
        };
        let next = if current.len() == CHUNK + TAG {
            read_block(&mut self.file)?
        } else {
            Vec::new()
        };
        let last = next.is_empty();
        let plain = self
            .cipher
            .decrypt(
                &nonce(&self.prefix, self.index, last),
                Payload {
                    msg: &current,
                    aad: &self.header,
                },
            )
            .map_err(|_| BlobError::Corrupt)?;
        if !last {
            self.index = self.index.checked_add(1).ok_or(BlobError::Corrupt)?;
            self.current = Some(next);
        }
        Ok(Some(plain))
    }

    /// Liest bis zum Ende, gibt jeden Block an `each` und vergleicht Größe
    /// und SHA-256 mit den Werten aus der DB.
    pub fn check(&mut self, s: &Stored, mut each: impl FnMut(&[u8])) -> Result<(), BlobError> {
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        while let Some(block) = self.next_block()? {
            total += block.len() as u64;
            if total > s.size {
                return Err(BlobError::Corrupt);
            }
            hasher.update(&block);
            each(&block);
        }
        let sha: [u8; 32] = hasher.finalize().into();
        if total != s.size || !token::ct_eq(&sha, &s.sha256) {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

/// Schreibt alles bis auf den Datenträger. tokio schreibt im Hintergrund, und
/// `sync_all` verschweigt einen Fehler des letzten Blocks; erst `flush` meldet ihn.
async fn persist(mut out: tokio::fs::File) -> std::io::Result<()> {
    out.flush().await?;
    out.sync_all().await
}

/// Liegt die Datei vollständig und unversehrt vor?
fn verify_file(cipher: &XChaCha20Poly1305, path: &Path, s: &Stored) -> bool {
    Reader::open(path, cipher.clone())
        .and_then(|mut r| r.check(s, |_| {}))
        .is_ok()
}

/// Liest bis zu einem verschlüsselten Block aus einer Datei.
fn read_block(f: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; CHUNK + TAG];
    let mut filled = 0;
    while let Some(rest) = buf.get_mut(filled..).filter(|r| !r.is_empty()) {
        let n = f.read(rest)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Liest bis zu einem vollen Block (kürzer nur am Ende).
async fn read_chunk(input: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; CHUNK];
    let mut filled = 0;
    while filled < CHUNK {
        let Some(rest) = buf.get_mut(filled..) else {
            break;
        };
        let n = input.read(rest).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, BlobStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = BlobStore::open(dir.path(), &MasterKey::from_derived(&[6; 32])).unwrap();
        (dir, s)
    }

    async fn put(s: &BlobStore, data: &[u8]) -> Stored {
        let p = s.write(data, u64::MAX).await.unwrap();
        let g = s.lock().await;
        s.finish(&g, p).await.unwrap().0
    }

    #[tokio::test]
    async fn roundtrip_sizes() {
        let (_d, s) = store();
        for len in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK, 3 * CHUNK + 7] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let st = put(&s, &data).await;
            assert_eq!(st.size, len as u64);
            assert_eq!(s.read_all(&st).await.unwrap(), data, "len {len}");
            let (mut r, ()) = s.open_checked(&st, ()).await.unwrap();
            let mut blocks = Vec::new();
            while let Some(b) = r.next_block().unwrap() {
                assert!(b.len() <= CHUNK);
                blocks.extend_from_slice(&b);
            }
            assert_eq!(blocks, data, "blockweise, len {len}");
            // Kein Klartext in der Datei.
            let raw = std::fs::read(s.path(&st.name)).unwrap();
            if len >= 32 {
                assert!(!raw.windows(32).any(|w| w == &data[..32]));
            }
        }
    }

    #[tokio::test]
    async fn dedupe_and_names() {
        let (_d, s) = store();
        let a = put(&s, b"gleich").await;
        let b = put(&s, b"gleich").await;
        assert_eq!(a.name, b.name);
        assert_ne!(a.name, a.sha256, "Name ist nicht die nackte Prüfsumme");
        assert_eq!(s.names_on_disk().await.unwrap(), vec![a.name]);
        // Anderer Schlüssel ergibt andere Namen.
        let d2 = tempfile::tempdir().unwrap();
        let other = BlobStore::open(d2.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        assert_ne!(other.name_for(&a.sha256), a.name);
        // Temporärer Ordner ist leer.
        assert_eq!(std::fs::read_dir(s.dir.join("tmp")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_failed_last_write_is_noticed() {
        // Nimmt jedes Schreiben an und meldet dann „kein Platz“.
        let mut out = tokio::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .await
            .unwrap();
        out.write_all(b"letzter Block").await.unwrap();
        let e = persist(out).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::StorageFull);
    }

    #[tokio::test]
    async fn too_large_leaves_nothing() {
        let (_d, s) = store();
        let data = vec![1u8; CHUNK * 2];
        assert!(matches!(
            s.write(&data[..], CHUNK as u64).await,
            Err(BlobError::TooLarge)
        ));
        assert_eq!(std::fs::read_dir(s.dir.join("tmp")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn tampering_is_detected() {
        let (_d, s) = store();
        let data: Vec<u8> = (0..(2 * CHUNK + 100)).map(|i| i as u8).collect();
        let st = put(&s, &data).await;
        let path = s.path(&st.name);
        let good = std::fs::read(&path).unwrap();
        let block = CHUNK + TAG;
        let cases: Vec<Vec<u8>> = vec![
            // Ein Bit gekippt.
            {
                let mut v = good.clone();
                v[HEADER_LEN + 10] ^= 1;
                v
            },
            // Letzter Block abgeschnitten (Datei endet nach zwei vollen Blöcken).
            good[..HEADER_LEN + 2 * block].to_vec(),
            // Blöcke vertauscht.
            {
                let mut v = good[..HEADER_LEN].to_vec();
                v.extend_from_slice(&good[HEADER_LEN + block..HEADER_LEN + 2 * block]);
                v.extend_from_slice(&good[HEADER_LEN..HEADER_LEN + block]);
                v.extend_from_slice(&good[HEADER_LEN + 2 * block..]);
                v
            },
            // Etwas angehängt.
            {
                let mut v = good.clone();
                v.extend_from_slice(&[0; 40]);
                v
            },
            // Kopf geändert.
            {
                let mut v = good.clone();
                v[5] ^= 1;
                v
            },
            // Nur Kopf.
            good[..HEADER_LEN].to_vec(),
        ];
        for (i, bad) in cases.into_iter().enumerate() {
            std::fs::write(&path, bad).unwrap();
            assert!(
                matches!(s.read_all(&st).await, Err(BlobError::Corrupt)),
                "Fall {i}"
            );
            assert!(
                matches!(s.open_checked(&st, ()).await, Err(BlobError::Corrupt)),
                "Fall {i}, blockweise"
            );
        }
        // Erneuter Upload derselben Datei ersetzt die kaputte.
        std::fs::write(&path, b"kaputt").unwrap();
        let p = s.write(&data[..], u64::MAX).await.unwrap();
        let g = s.lock().await;
        assert!(s.finish(&g, p).await.unwrap().1);
        drop(g);
        assert_eq!(s.read_all(&st).await.unwrap(), data);
        // Unversehrte Datei bleibt, die neue wird verworfen.
        let p = s.write(&data[..], u64::MAX).await.unwrap();
        let g = s.lock().await;
        assert!(!s.finish(&g, p).await.unwrap().1);
        drop(g);
        // Andere gültige Datei unter diesem Namen: Prüfsumme passt nicht.
        let other = put(&s, b"etwas anderes").await;
        std::fs::copy(s.path(&other.name), &path).unwrap();
        assert!(matches!(s.read_all(&st).await, Err(BlobError::Corrupt)));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(s.read_all(&st).await, Err(BlobError::Missing)));
    }

    #[tokio::test]
    async fn open_clears_tmp_and_files_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let k = MasterKey::from_derived(&[6; 32]);
        let s = BlobStore::open(dir.path(), &k).unwrap();
        let st = put(&s, b"x").await;
        std::fs::write(dir.path().join("blobs/tmp/abgebrochen"), b"..").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(s.path(&st.name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
        drop(s);
        let s = BlobStore::open(dir.path(), &k).unwrap();
        assert_eq!(
            std::fs::read_dir(dir.path().join("blobs/tmp"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(s.read_all(&st).await.unwrap(), b"x");
    }
}
