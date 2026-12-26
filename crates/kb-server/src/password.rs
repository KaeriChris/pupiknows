//! Passwort-Regeln und -Speicherung (ASVS 6.2, OWASP Password Storage).
//!
//! - Länge 15 bis 128 Zeichen, keine Zeichenklassen-Pflicht, Abgleich mit einer
//!   mitgelieferten Liste häufiger Passwörter.
//! - Argon2id mit m = 46 MiB, t = 1, p = 1 (OWASP-Empfehlung).
//! - Höchstens zwei Hash-Berechnungen gleichzeitig, damit viele Anmeldeversuche
//!   den Speicher nicht erschöpfen.

use std::{collections::HashSet, sync::LazyLock};

use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

/// Mindestlänge in Zeichen.
pub const MIN_CHARS: usize = 15;
/// Höchstlänge in Zeichen.
pub const MAX_CHARS: usize = 128;
/// Höchstlänge in Bytes, bevor überhaupt geprüft wird (Schutz vor Riesen-Eingaben).
pub const MAX_BYTES: usize = 512;

const M_COST_KIB: u32 = 46 * 1024;
const T_COST: u32 = 1;
const P_COST: u32 = 1;

/// Name der App, jetziger und früherer: in Passwörtern leicht zu erraten.
const APP_NAMES: [&str; 2] = ["katzalog", "knowledgebase"];

/// Gleichzeitige Hash-Berechnungen (je 46 MiB Speicher).
static HASH_SLOTS: Semaphore = Semaphore::const_new(2);

static COMMON: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    include_str!("../data/common-passwords.txt")
        .lines()
        .filter(|l| !l.is_empty())
        .collect()
});

/// Warum ein neues Passwort abgelehnt wurde. Texte für die Oberfläche.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weakness {
    /// Zu kurz.
    TooShort,
    /// Zu lang.
    TooLong,
    /// Steht in der Liste häufiger Passwörter.
    Common,
    /// Enthält den Benutzernamen oder den App-Namen.
    ContainsName,
    /// Besteht nur aus einem einzigen, wiederholten Zeichen.
    Repetitive,
    /// Wiederholung stimmt nicht überein.
    Mismatch,
}

impl Weakness {
    /// Meldung für das Formular.
    pub fn message(self) -> &'static str {
        match self {
            Self::TooShort => {
                "Das Passwort braucht mindestens 15 Zeichen. Tipp: mehrere Wörter als Satz."
            }
            Self::TooLong => "Das Passwort darf höchstens 128 Zeichen haben.",
            Self::Common => "Dieses Passwort ist zu bekannt. Bitte ein anderes wählen.",
            Self::ContainsName => {
                "Das Passwort darf den Benutzernamen oder „Katzalog“ (früher „Knowledgebase“) nicht enthalten."
            }
            Self::Repetitive => "Das Passwort darf nicht aus nur einem Zeichen bestehen.",
            Self::Mismatch => "Die beiden Passwörter stimmen nicht überein.",
        }
    }
}

/// Prüft ein neues Passwort gegen die Regeln.
pub fn check_new(password: &str, repeat: &str, username: &str) -> Result<(), Weakness> {
    if password.len() > MAX_BYTES {
        return Err(Weakness::TooLong);
    }
    let chars = password.chars().count();
    if chars < MIN_CHARS {
        return Err(Weakness::TooShort);
    }
    if chars > MAX_CHARS {
        return Err(Weakness::TooLong);
    }
    if password != repeat {
        return Err(Weakness::Mismatch);
    }
    let lower = Zeroizing::new(password.to_lowercase());
    if COMMON.contains(lower.as_str()) {
        return Err(Weakness::Common);
    }
    let name = username.to_lowercase();
    if (name.chars().count() >= 3 && lower.contains(&name))
        || APP_NAMES.iter().any(|app| lower.contains(app))
    {
        return Err(Weakness::ContainsName);
    }
    let mut it = password.chars();
    if let Some(first) = it.next()
        && it.all(|c| c == first)
    {
        return Err(Weakness::Repetitive);
    }
    Ok(())
}

fn hasher() -> Argon2<'static> {
    // Die Parameter sind konstant und gültig; Params::DEFAULT wäre nur der Notnagel.
    let params = Params::new(M_COST_KIB, T_COST, P_COST, None).unwrap_or(Params::DEFAULT);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Fehler beim Hashen.
#[derive(Debug)]
pub struct HashError;

impl std::fmt::Display for HashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Passwort-Hash konnte nicht berechnet werden")
    }
}

impl std::error::Error for HashError {}

async fn run_limited<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, HashError> {
    let _slot = HASH_SLOTS.acquire().await.map_err(|_| HashError)?;
    tokio::task::spawn_blocking(f).await.map_err(|_| HashError)
}

/// Erzeugt einen PHC-String (`$argon2id$v=19$m=47104,t=1,p=1$…`).
pub async fn hash(password: Zeroizing<String>) -> Result<String, HashError> {
    run_limited(move || {
        hasher()
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
            .map_err(|_| HashError)
    })
    .await?
}

/// Ergebnis einer Prüfung.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verified {
    /// Passwort stimmt.
    Ok {
        /// Gespeicherter Hash nutzt alte Parameter und sollte erneuert werden.
        needs_rehash: bool,
    },
    /// Passwort stimmt nicht (oder Benutzer unbekannt).
    Wrong,
}

/// Hash für unbekannte Benutzer, damit die Antwortzeit gleich bleibt.
static DUMMY_HASH: LazyLock<Option<String>> = LazyLock::new(|| {
    hasher()
        .hash_password(b"knowledgebase-dummy-password")
        .ok()
        .map(|h| h.to_string())
});

/// Prüft ein Passwort. Ohne gespeicherten Hash wird gegen einen Dummy-Hash
/// gerechnet und immer `Wrong` geliefert.
pub async fn verify(password: Zeroizing<String>, stored: Option<String>) -> Verified {
    let result = run_limited(move || {
        if password.len() > MAX_BYTES {
            return Verified::Wrong;
        }
        let (phc, real) = match &stored {
            Some(s) => (s.as_str(), true),
            None => match DUMMY_HASH.as_deref() {
                Some(d) => (d, false),
                None => return Verified::Wrong,
            },
        };
        let Ok(parsed) = PasswordHash::new(phc) else {
            return Verified::Wrong;
        };
        let ok = hasher()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok();
        if !(ok && real) {
            return Verified::Wrong;
        }
        let current = parsed.algorithm.as_str() == "argon2id"
            && Params::try_from(&parsed).is_ok_and(|p| {
                p.m_cost() == M_COST_KIB && p.t_cost() == T_COST && p.p_cost() == P_COST
            });
        Verified::Ok {
            needs_rehash: !current,
        }
    })
    .await;
    result.unwrap_or(Verified::Wrong)
}

/// Lädt die Liste und den Dummy-Hash vorab, damit die erste Anmeldung nicht auffällt.
pub fn warm_up() {
    LazyLock::force(&COMMON);
    LazyLock::force(&DUMMY_HASH);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Zeroizing<String> {
        Zeroizing::new(v.to_owned())
    }

    #[test]
    fn rules() {
        let good = "grüne Tasse auf dem Tisch";
        assert_eq!(check_new(good, good, "anna"), Ok(()));
        assert_eq!(check_new("kurz", "kurz", "anna"), Err(Weakness::TooShort));
        let long = "a".repeat(129) + "b";
        assert_eq!(check_new(&long, &long, "anna"), Err(Weakness::TooLong));
        let big = "ä".repeat(300);
        assert_eq!(check_new(&big, &big, "anna"), Err(Weakness::TooLong));
        assert_eq!(check_new(good, "anders", "anna"), Err(Weakness::Mismatch));
        assert_eq!(
            check_new("123456789123456", "123456789123456", "anna"),
            Err(Weakness::Common)
        );
        assert_eq!(
            check_new("ZXCVBNMQWERTYUIOP", "ZXCVBNMQWERTYUIOP", "anna"),
            Err(Weakness::Common)
        );
        let named = "meine Anna ist die Beste";
        assert_eq!(check_new(named, named, "anna"), Err(Weakness::ContainsName));
        for app in ["Mein Katzalog Passwort", "Mein Knowledgebase Passwort"] {
            assert_eq!(check_new(app, app, "bob"), Err(Weakness::ContainsName));
        }
        let rep = "ü".repeat(16);
        assert_eq!(check_new(&rep, &rep, "anna"), Err(Weakness::Repetitive));
    }

    #[test]
    fn list_is_sorted_lowercase_and_long() {
        let raw = include_str!("../data/common-passwords.txt");
        let lines: Vec<&str> = raw.lines().collect();
        assert!(lines.len() > 10_000);
        assert!(lines.windows(2).all(|w| w[0] < w[1]));
        assert!(
            lines
                .iter()
                .all(|l| l.chars().count() >= MIN_CHARS && l.to_lowercase() == *l)
        );
    }

    #[tokio::test]
    async fn hash_and_verify() {
        let h = hash(s("grüne Tasse auf dem Tisch")).await.unwrap();
        assert!(h.starts_with("$argon2id$v=19$m=47104,t=1,p=1$"));
        assert_eq!(
            verify(s("grüne Tasse auf dem Tisch"), Some(h.clone())).await,
            Verified::Ok {
                needs_rehash: false
            }
        );
        assert_eq!(verify(s("falsch"), Some(h)).await, Verified::Wrong);
        assert_eq!(verify(s("egal"), None).await, Verified::Wrong);
        assert_eq!(
            verify(s("knowledgebase-dummy-password"), None).await,
            Verified::Wrong
        );
        assert_eq!(verify(s("x"), Some("kaputt".into())).await, Verified::Wrong);
    }

    #[tokio::test]
    async fn old_params_need_rehash() {
        let old = Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(19 * 1024, 2, 1, None).unwrap(),
        )
        .hash_password(b"ein ausreichend langes Passwort")
        .unwrap()
        .to_string();
        assert_eq!(
            verify(s("ein ausreichend langes Passwort"), Some(old)).await,
            Verified::Ok { needs_rehash: true }
        );
    }
}
