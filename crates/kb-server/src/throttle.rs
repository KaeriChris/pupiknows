//! Bremse gegen Passwort-Raten (ASVS 6.3.1).
//!
//! Zählt Fehlversuche getrennt nach Schlüssel (z. B. Client-Adresse oder
//! Benutzername). Nach einigen freien Versuchen steigt die Wartezeit
//! exponentiell bis zu einer Obergrenze. Unbekannte Benutzernamen werden genauso
//! gezählt wie bekannte, damit die Bremse nichts über Konten verrät.
//! Die Tabelle ist in der Größe begrenzt und liegt nur im Speicher.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// Fehlversuche ohne Wartezeit.
const FREE_ATTEMPTS: u32 = 3;
/// Längste Wartezeit.
const MAX_DELAY: Duration = Duration::from_secs(15 * 60);
/// Einträge ohne neuen Fehlversuch werden danach vergessen.
const FORGET_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// Höchstzahl gemerkter Schlüssel.
const MAX_ENTRIES: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    last: Instant,
}

impl Entry {
    /// Lange kein neuer Versuch: zählt nicht mehr.
    fn is_stale(&self, now: Instant) -> bool {
        now.duration_since(self.last) >= FORGET_AFTER
    }

    fn blocked_until(&self) -> Option<Instant> {
        let over = self.failures.checked_sub(FREE_ATTEMPTS + 1)?;
        let secs = 1u64.checked_shl(over.min(20)).unwrap_or(u64::MAX);
        let delay = Duration::from_secs(secs).min(MAX_DELAY);
        Some(self.last + delay)
    }
}

/// Bremse mit begrenzter Tabelle.
#[derive(Debug, Default)]
pub struct Throttle {
    map: Mutex<HashMap<String, Entry>>,
}

impl Throttle {
    /// Prüft und zählt einen Versuch in einem Schritt. Der Versuch zählt sofort als
    /// Fehlversuch, damit parallele Anfragen die Bremse nicht umgehen (erst nach der
    /// langsamen Prüfung zu zählen, ließe ganze Salven durch). Bei Erfolg wird mit
    /// [`Throttle::succeeded`] zurückgenommen.
    pub fn begin(&self, keys: &[&str]) -> Result<(), Duration> {
        let now = Instant::now();
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wait = keys
            .iter()
            .filter_map(|k| map.get(*k))
            .filter_map(Entry::blocked_until)
            .filter(|t| *t > now)
            .map(|t| t - now)
            .max();
        if let Some(w) = wait {
            return Err(w);
        }
        if map.len() >= MAX_ENTRIES {
            map.retain(|_, e| !e.is_stale(now));
        }
        for k in keys {
            if map.len() >= MAX_ENTRIES && !map.contains_key(*k) {
                // Notfall: ältesten Eintrag verdrängen, statt unbegrenzt zu wachsen.
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, e)| e.last)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                }
            }
            let e = map.entry((*k).to_owned()).or_insert(Entry {
                failures: 0,
                last: now,
            });
            if e.is_stale(now) {
                e.failures = 0;
            }
            e.failures = e.failures.saturating_add(1);
            e.last = now;
        }
        Ok(())
    }

    /// Nach Erfolg: `reset`-Schlüssel ganz löschen, bei `undo`-Schlüsseln nur den
    /// eben gezählten Versuch zurücknehmen. So setzt eine erfolgreiche Anmeldung
    /// nicht die Bremse der ganzen Adresse zurück.
    pub fn succeeded(&self, reset: &[&str], undo: &[&str]) {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for k in reset {
            map.remove(*k);
        }
        for k in undo {
            if let Some(e) = map.get_mut(*k) {
                e.failures = e.failures.saturating_sub(1);
                if e.failures == 0 {
                    map.remove(*k);
                }
            }
        }
    }
}

/// Wartezeit als Text, z. B. „3 Minuten“.
pub fn human(d: Duration) -> String {
    let s = d.as_secs().max(1);
    if s < 120 {
        format!("{s} Sekunden")
    } else {
        format!("{} Minuten", s.div_ceil(60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_attempts_then_backoff() {
        let t = Throttle::default();
        for _ in 0..=FREE_ATTEMPTS {
            assert!(t.begin(&["ip:1", "user:anna"]).is_ok());
        }
        // Jetzt gesperrt, auch für parallele Anfragen ohne Ergebnis dazwischen.
        let w = t.begin(&["ip:1"]).unwrap_err();
        assert!(w <= Duration::from_secs(1) && w > Duration::ZERO);
        assert!(t.begin(&["ip:2"]).is_ok());
        assert!(t.begin(&["ip:2", "user:anna"]).is_err());
        t.succeeded(&["user:anna"], &["ip:1"]);
        assert!(t.begin(&["user:anna"]).is_ok());
        // ip:1 hat noch 3 von 4 Versuchen: nicht zurückgesetzt.
        assert_eq!(t.map.lock().unwrap().get("ip:1").unwrap().failures, 3);
    }

    #[test]
    fn success_does_not_accumulate() {
        let t = Throttle::default();
        for _ in 0..20 {
            assert!(t.begin(&["ip:9", "user:x"]).is_ok());
            t.succeeded(&["user:x"], &["ip:9"]);
        }
        assert!(t.map.lock().unwrap().is_empty());
    }

    #[test]
    fn old_failures_are_forgotten() {
        let old = Entry {
            failures: 50,
            last: Instant::now(),
        };
        assert!(!old.is_stale(old.last + FORGET_AFTER - Duration::from_secs(1)));
        assert!(old.is_stale(old.last + FORGET_AFTER));
        // Steht noch in der Tabelle, zählt aber wieder ab eins.
        let Some(last) = Instant::now().checked_sub(FORGET_AFTER) else {
            return; // Rechner läuft noch keinen Tag.
        };
        let t = Throttle::default();
        t.map
            .lock()
            .unwrap()
            .insert("ip:1".into(), Entry { last, ..old });
        t.begin(&["ip:1"]).unwrap();
        assert_eq!(t.map.lock().unwrap().get("ip:1").unwrap().failures, 1);
    }

    #[test]
    fn delay_is_capped() {
        let e = Entry {
            failures: 1000,
            last: Instant::now(),
        };
        let until = e.blocked_until().unwrap();
        assert!(until - e.last <= MAX_DELAY);
    }

    #[test]
    fn table_is_bounded() {
        let t = Throttle::default();
        for i in 0..(MAX_ENTRIES + 50) {
            t.begin(&[&format!("k{i}")]).unwrap();
        }
        assert!(t.map.lock().unwrap().len() <= MAX_ENTRIES);
    }

    #[test]
    fn human_text() {
        assert_eq!(human(Duration::from_secs(5)), "5 Sekunden");
        assert_eq!(human(Duration::from_secs(600)), "10 Minuten");
    }
}
