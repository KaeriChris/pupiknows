//! Schlüssel-Handling.
//!
//! Ein Hauptschlüssel (aus Datei oder später aus Passphrase) wird nie direkt
//! verwendet. Per HKDF-SHA256 werden daraus getrennte Schlüssel für jeden Zweck
//! abgeleitet, damit ein Zweck nie den Schlüssel eines anderen kennt.

use std::{fmt, fs, io::Read, os::unix::fs::PermissionsExt, path::Path};

use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

/// Mindestlänge des Inhalts der Schlüsseldatei in Bytes.
pub const MIN_KEY_FILE_LEN: usize = 32;
/// Höchstlänge, damit niemand versehentlich eine riesige Datei einliest.
const MAX_KEY_FILE_LEN: u64 = 4096;

/// Zweck eines abgeleiteten Schlüssels. Die Kennungen sind Teil des Formats
/// und dürfen sich nie ändern.
#[derive(Debug, Clone, Copy)]
pub enum Purpose {
    /// SQLCipher-Schlüssel der Datenbank.
    Database,
    /// Verschlüsselung der Dateiablage.
    Blobs,
    /// HMAC für Dateinamen in der Ablage.
    BlobNames,
    /// Prüfsumme (HMAC) über ganze Backup-Dateien.
    Backups,
}

impl Purpose {
    fn info(self) -> &'static [u8] {
        match self {
            Self::Database => b"knowledgebase/v1/database",
            Self::Blobs => b"knowledgebase/v1/blobs",
            Self::BlobNames => b"knowledgebase/v1/blob-names",
            Self::Backups => b"knowledgebase/v1/backups",
        }
    }
}

/// Hauptschlüssel, wird beim Verwerfen aus dem Speicher gelöscht.
#[derive(Clone)]
pub struct MasterKey(Zeroizing<Vec<u8>>);

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey(***)")
    }
}

/// Fehler beim Laden des Schlüssels.
#[derive(Debug)]
pub enum KeyError {
    /// Datei fehlt oder ist nicht lesbar.
    Io(std::io::Error),
    /// Datei ist für Gruppe oder andere lesbar.
    Permissions(u32),
    /// Inhalt zu kurz oder zu lang.
    Length(usize),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "Schlüsseldatei nicht lesbar: {e}"),
            Self::Permissions(mode) => write!(
                f,
                "Schlüsseldatei hat Rechte {mode:o}, erlaubt sind nur Rechte für den Besitzer \
                 (z. B. 400)"
            ),
            Self::Length(n) => write!(
                f,
                "Schlüsseldatei hat {n} Byte, nötig sind mindestens {MIN_KEY_FILE_LEN} \
                 (z. B. 'head -c 32 /dev/urandom | base64')"
            ),
        }
    }
}

impl std::error::Error for KeyError {}

impl MasterKey {
    /// Lädt den Schlüssel aus einer Datei (Docker-Secret). Die Datei darf nur
    /// für ihren Besitzer lesbar sein; umgebende Leerzeichen werden ignoriert.
    pub fn from_file(path: &Path) -> Result<Self, KeyError> {
        let file = fs::File::open(path).map_err(KeyError::Io)?;
        let meta = file.metadata().map_err(KeyError::Io)?;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(KeyError::Permissions(mode));
        }
        let mut buf = Zeroizing::new(Vec::new());
        file.take(MAX_KEY_FILE_LEN + 1)
            .read_to_end(&mut buf)
            .map_err(KeyError::Io)?;
        Self::from_bytes(&buf)
    }

    /// Schlüssel aus 32 binären Bytes (aus der Passphrase abgeleitet). Anders als
    /// beim Datei-Inhalt wird nichts gekürzt: jedes Byte zählt.
    pub fn from_derived(raw: &[u8; 32]) -> Self {
        Self(Zeroizing::new(raw.to_vec()))
    }

    /// Schlüssel aus dem Inhalt einer Schlüsseldatei (umgebende Leerzeichen zählen nicht).
    pub(crate) fn from_bytes(raw: &[u8]) -> Result<Self, KeyError> {
        let trimmed = raw.trim_ascii();
        if trimmed.len() < MIN_KEY_FILE_LEN || trimmed.len() as u64 > MAX_KEY_FILE_LEN {
            return Err(KeyError::Length(trimmed.len()));
        }
        Ok(Self(Zeroizing::new(trimmed.to_vec())))
    }

    /// Leitet einen 256-Bit-Schlüssel für einen Zweck ab.
    pub fn derive(&self, purpose: Purpose) -> Zeroizing<[u8; 32]> {
        let hk = Hkdf::<Sha256>::new(Some(b"knowledgebase-hkdf-salt-v1"), &self.0);
        let mut out = Zeroizing::new([0u8; 32]);
        // 32 Byte liegen weit unter der HKDF-Grenze (255 * 32), expand kann hier nicht
        // scheitern. Falls doch: beenden, statt mit einem bekannten Schlüssel zu arbeiten.
        if hk.expand(purpose.info(), out.as_mut_slice()).is_err() {
            tracing::error!("Schlüsselableitung fehlgeschlagen");
            std::process::abort();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn rejects_short_and_accepts_long_enough() {
        assert!(matches!(
            MasterKey::from_bytes(b"short"),
            Err(KeyError::Length(5))
        ));
        assert!(MasterKey::from_bytes(&[b'a'; 32]).is_ok());
        assert!(MasterKey::from_bytes(&[b'a'; 5000]).is_err());
    }

    #[test]
    fn derived_keys_differ_per_purpose_and_are_stable() {
        let k = MasterKey::from_bytes(b"  0123456789abcdef0123456789abcdef\n").unwrap();
        let k2 = MasterKey::from_bytes(b"0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(*k.derive(Purpose::Database), *k2.derive(Purpose::Database));
        assert_ne!(*k.derive(Purpose::Database), *k.derive(Purpose::Blobs));
        assert_ne!(*k.derive(Purpose::Database), [0u8; 32]);
    }

    #[test]
    fn file_permissions_checked() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("key");
        let mut f = fs::File::create(&p).unwrap();
        f.write_all(&[b'x'; 40]).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            MasterKey::from_file(&p),
            Err(KeyError::Permissions(0o644))
        ));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(MasterKey::from_file(&p).is_ok());
    }

    #[test]
    fn debug_does_not_leak() {
        let k = MasterKey::from_bytes(&[b'z'; 32]).unwrap();
        assert_eq!(format!("{k:?}"), "MasterKey(***)");
    }
}
