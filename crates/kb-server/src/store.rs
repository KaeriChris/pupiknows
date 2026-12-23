//! Betriebszustand der App: gesperrt, Einrichtung oder bereit.
//!
//! - **Gesperrt** (nur Tresor-Modus): Die DB existiert, der Schlüssel fehlt noch.
//!   Erreichbar ist nur die Entsperr-Seite.
//! - **Einrichtung**: Es gibt noch kein Konto. Erreichbar ist nur der Assistent.
//!   Im Schlüsseldatei-Modus ist die DB schon offen, im Tresor-Modus entsteht sie
//!   erst am Ende des Assistenten.
//! - **Bereit**: normaler Betrieb mit Anmeldung.

use std::sync::RwLock;

use crate::db::Db;

/// Grober Zustand für Weiterleitungen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Tresor-Modus, wartet auf Passphrase.
    Locked,
    /// Ersteinrichtung läuft.
    Setup,
    /// Normaler Betrieb.
    Ready,
}

#[derive(Debug)]
enum Inner {
    Locked,
    Setup(Option<Db>),
    Ready(Db),
}

/// Zustand plus Einstellungen aus der DB.
#[derive(Debug)]
pub struct Store {
    inner: RwLock<Inner>,
    subtitle: RwLock<Option<String>>,
    logo_version: RwLock<Option<i64>>,
}

impl Store {
    /// Startzustand „gesperrt“.
    pub fn locked() -> Self {
        Self::with(Inner::Locked)
    }

    /// Startzustand „Einrichtung“.
    pub fn setup(db: Option<Db>) -> Self {
        Self::with(Inner::Setup(db))
    }

    fn with(inner: Inner) -> Self {
        Self {
            inner: RwLock::new(inner),
            subtitle: RwLock::new(None),
            logo_version: RwLock::new(None),
        }
    }

    /// Aktueller Zustand.
    pub fn phase(&self) -> Phase {
        match &*self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Inner::Locked => Phase::Locked,
            Inner::Setup(_) => Phase::Setup,
            Inner::Ready(_) => Phase::Ready,
        }
    }

    /// Datenbank im normalen Betrieb.
    pub fn db(&self) -> Option<Db> {
        match &*self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Inner::Ready(db) => Some(db.clone()),
            _ => None,
        }
    }

    /// Bereits geöffnete DB während der Einrichtung (nur Schlüsseldatei-Modus).
    pub fn setup_db(&self) -> Option<Db> {
        match &*self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Inner::Setup(db) => db.clone(),
            _ => None,
        }
    }

    /// Jede offene DB (für den Healthcheck).
    pub fn any_db(&self) -> Option<Db> {
        match &*self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Inner::Ready(db) | Inner::Setup(Some(db)) => Some(db.clone()),
            _ => None,
        }
    }

    /// Wechselt in den normalen Betrieb.
    pub fn set_ready(&self, db: Db) {
        *self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Inner::Ready(db);
    }

    /// Wechselt in die Einrichtung (nach Entsperren einer DB ohne Konten).
    pub fn set_setup(&self, db: Db) {
        *self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Inner::Setup(Some(db));
    }

    /// Untertitel aus der DB (der Wert aus `KB_SUBTITLE` hat Vorrang, siehe `AppState`).
    pub fn stored_subtitle(&self) -> Option<String> {
        self.subtitle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Setzt den Untertitel aus der DB.
    pub fn set_stored_subtitle(&self, s: Option<String>) {
        *self
            .subtitle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = s;
    }

    /// Version des eigenen Logos (`None` = Standard-Logo).
    pub fn logo_version(&self) -> Option<i64> {
        *self
            .logo_version
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Setzt die Version des Logos.
    pub fn set_logo_version(&self, v: Option<i64>) {
        *self
            .logo_version
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = v;
    }
}
