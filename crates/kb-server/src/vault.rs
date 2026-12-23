//! Tresor-Modus: Hauptschlüssel aus einer Passphrase.
//!
//! Die Passphrase wird nie gespeichert. In `data_dir/db/vault` liegen nur Salz und
//! Argon2id-Parameter. Der abgeleitete Schlüssel lebt ausschließlich im Speicher;
//! nach jedem Neustart muss die Passphrase erneut eingegeben werden. Ob sie stimmt,
//! zeigt SQLCipher beim Öffnen der Datenbank.

use std::{
    fmt, fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use argon2::{Algorithm, Argon2, Params, Version};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use crate::{keys::MasterKey, password, token};

const HEADER: &str = "knowledgebase-vault v1";
/// 256 MiB, 2 Durchläufe: deutlich über dem OWASP-Minimum, weil ein gestohlenes
/// Volume offline angegriffen werden kann.
const M_COST_KIB: u32 = 256 * 1024;
const T_COST: u32 = 2;
const P_COST: u32 = 1;

/// Mindestlänge der Passphrase.
pub const MIN_CHARS: usize = 20;

/// Nur eine Ableitung gleichzeitig (256 MiB Speicher).
static SLOT: Semaphore = Semaphore::const_new(1);

/// Salz und Parameter des Tresors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vault {
    salt: [u8; 32],
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
}

/// Fehler im Tresor-Modus.
#[derive(Debug)]
pub enum VaultError {
    /// Datei nicht lesbar oder nicht schreibbar.
    Io(std::io::Error),
    /// Datei hat ein unbekanntes Format.
    Format,
    /// Ableitung fehlgeschlagen.
    Kdf,
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "Tresor-Datei: {e}"),
            Self::Format => f.write_str("Tresor-Datei hat ein unbekanntes Format"),
            Self::Kdf => f.write_str("Schlüssel konnte nicht abgeleitet werden"),
        }
    }
}

impl std::error::Error for VaultError {}

/// Pfad der Tresor-Datei.
pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("db").join("vault")
}

/// Prüft eine neue Passphrase: 20 bis 128 Zeichen, nicht in der Liste häufiger
/// Passwörter, Wiederholung gleich.
pub fn check_new(passphrase: &str, repeat: &str) -> Result<(), &'static str> {
    if passphrase.len() > password::MAX_BYTES || passphrase.chars().count() > password::MAX_CHARS {
        return Err("Die Passphrase darf höchstens 128 Zeichen haben.");
    }
    if passphrase.chars().count() < MIN_CHARS {
        return Err("Die Passphrase braucht mindestens 20 Zeichen, am besten mehrere Wörter.");
    }
    if passphrase != repeat {
        return Err("Die beiden Passphrasen stimmen nicht überein.");
    }
    match password::check_new(passphrase, repeat, "") {
        Ok(()) => Ok(()),
        Err(password::Weakness::Common | password::Weakness::Repetitive) => {
            Err("Diese Passphrase ist zu leicht zu erraten. Bitte eine andere wählen.")
        }
        Err(_) => Err("Diese Passphrase ist nicht erlaubt. Bitte eine andere wählen."),
    }
}

impl Vault {
    /// Neuer Tresor mit frischem Salz.
    pub fn generate() -> Result<Self, VaultError> {
        Ok(Self {
            salt: token::random32().map_err(|e| VaultError::Io(std::io::Error::other(e)))?,
            m_cost: M_COST_KIB,
            t_cost: T_COST,
            p_cost: P_COST,
        })
    }

    /// Liest die Tresor-Datei.
    pub fn load(file: &Path) -> Result<Self, VaultError> {
        let raw = fs::read_to_string(file).map_err(VaultError::Io)?;
        Self::parse(&raw).ok_or(VaultError::Format)
    }

    /// Liest den Inhalt einer Tresor-Datei.
    pub fn parse(raw: &str) -> Option<Self> {
        let mut lines = raw.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let params = lines.next()?.strip_prefix("argon2id ")?;
        let mut m = None;
        let mut t = None;
        let mut p = None;
        for part in params.split(' ') {
            let (k, v) = part.split_once('=')?;
            let v: u32 = v.parse().ok()?;
            match k {
                "m" => m = Some(v),
                "t" => t = Some(v),
                "p" => p = Some(v),
                _ => return None,
            }
        }
        let salt = token::unhex32(lines.next()?.strip_prefix("salt ")?)?;
        let (m_cost, t_cost, p_cost) = (m?, t?, p?);
        // Grenzen gegen manipulierte Dateien: kein Speicher-Überlauf, kein Trivial-KDF.
        let sane = (19 * 1024..=1024 * 1024).contains(&m_cost)
            && (1..=10).contains(&t_cost)
            && (1..=4).contains(&p_cost);
        if !sane || lines.next().is_some_and(|l| !l.is_empty()) {
            return None;
        }
        Some(Self {
            salt,
            m_cost,
            t_cost,
            p_cost,
        })
    }

    fn render(&self) -> String {
        format!(
            "{HEADER}\nargon2id m={} t={} p={}\nsalt {}\n",
            self.m_cost,
            self.t_cost,
            self.p_cost,
            token::hex(&self.salt)
        )
    }

    /// Schreibt die Datei neu (nur für den Besitzer lesbar). Scheitert, wenn
    /// schon eine existiert.
    pub fn save_new(&self, file: &Path) -> Result<(), VaultError> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file)
            .map_err(VaultError::Io)?;
        f.write_all(self.render().as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(VaultError::Io)?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).map_err(VaultError::Io)
    }

    /// Leitet den Hauptschlüssel aus der Passphrase ab (blockiert nicht den Server).
    pub async fn derive(&self, passphrase: Zeroizing<String>) -> Result<MasterKey, VaultError> {
        let _slot = SLOT.acquire().await.map_err(|_| VaultError::Kdf)?;
        let v = self.clone();
        tokio::task::spawn_blocking(move || v.derive_blocking(passphrase.as_bytes()))
            .await
            .map_err(|_| VaultError::Kdf)?
    }

    /// Wie [`Self::derive`], ohne Laufzeitumgebung.
    pub fn derive_blocking(&self, passphrase: &[u8]) -> Result<MasterKey, VaultError> {
        let params = Params::new(self.m_cost, self.t_cost, self.p_cost, Some(32))
            .map_err(|_| VaultError::Kdf)?;
        let mut out = Zeroizing::new([0u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase, &self.salt, out.as_mut_slice())
            .map_err(|_| VaultError::Kdf)?;
        Ok(MasterKey::from_derived(&out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Purpose;

    fn small() -> Vault {
        Vault {
            salt: [3; 32],
            m_cost: 19 * 1024,
            t_cost: 1,
            p_cost: 1,
        }
    }

    #[test]
    fn roundtrip_and_strict_parse() {
        let v = Vault::generate().unwrap();
        assert_eq!(Vault::parse(&v.render()), Some(v.clone()));
        assert!(Vault::parse("quatsch").is_none());
        let weak = v.render().replace("m=262144", "m=8");
        assert!(Vault::parse(&weak).is_none());
        let extra = v.render() + "mehr\n";
        assert!(Vault::parse(&extra).is_none());
    }

    #[test]
    fn save_is_private_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("vault");
        let v = small();
        v.save_new(&f).unwrap();
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(v.save_new(&f).is_err());
        assert_eq!(Vault::load(&f).unwrap(), v);
    }

    #[tokio::test]
    async fn derive_is_deterministic_per_passphrase() {
        let v = small();
        let a = v
            .derive(Zeroizing::new("eins zwei drei vier fünf".into()))
            .await
            .unwrap();
        let b = v
            .derive(Zeroizing::new("eins zwei drei vier fünf".into()))
            .await
            .unwrap();
        let c = v
            .derive(Zeroizing::new("eins zwei drei vier sechs".into()))
            .await
            .unwrap();
        assert_eq!(*a.derive(Purpose::Database), *b.derive(Purpose::Database));
        assert_ne!(*a.derive(Purpose::Database), *c.derive(Purpose::Database));
    }

    #[test]
    fn derived_key_keeps_whitespace_bytes() {
        // Bytes wie Tab oder Leerzeichen am Rand dürfen nicht abgeschnitten werden.
        let a = MasterKey::from_derived(&[b' '; 32]);
        let b = MasterKey::from_derived(&[b'\t'; 32]);
        assert_ne!(*a.derive(Purpose::Database), *b.derive(Purpose::Database));
    }

    #[test]
    fn passphrase_rules() {
        let p = "Regen auf dem grünen Dach";
        assert!(check_new(p, p).is_ok());
        assert!(check_new("zu kurz", "zu kurz").is_err());
        assert!(check_new(p, "anders").is_err());
        let rep = "ö".repeat(25);
        assert!(check_new(&rep, &rep).is_err());
    }
}
