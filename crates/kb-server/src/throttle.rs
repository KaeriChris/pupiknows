//! Bremse gegen Passwort-Raten (ASVS 6.3.1).
//!
//! Zählt Fehlversuche getrennt nach Schlüssel (z. B. Client-Adresse oder
//! Benutzername). Nach einigen freien Versuchen steigt die Wartezeit
//! exponentiell bis zu einer Obergrenze. Unbekannte Benutzernamen werden genauso
//! gezählt wie bekannte, damit die Bremse nichts über Konten verrät.
//! Die Tabelle ist in der Größe begrenzt und liegt nur im Speicher.
//!
//! Was nur eine Gegenstelle betrifft, bremst streng ([`STRICT`]). Was mehrere
//! gemeinsam haben, bremst mild ([`SHARED`], [`NETWORK`]): Sonst könnte jeder
//! Einzelne alle anderen aussperren.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use ipnet::IpNet;

/// Wie stark ein Schlüssel bremst.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limit {
    /// Fehlversuche ohne Wartezeit.
    free: u32,
    /// Längste Wartezeit.
    max_delay: Duration,
}

/// Für eine einzelne Adresse, Sitzung oder ein bekanntes Gerät.
const STRICT: Limit = Limit {
    free: 3,
    max_delay: Duration::from_secs(15 * 60),
};
/// Für Konten und die Passphrase. Eine Adresse allein ist durch [`STRICT`] längst
/// gebremst und kommt höchstens alle 15 Minuten dran, ein Netz durch [`NETWORK`]
/// alle 5; sie können also nie dauerhaft sperren.
const SHARED: Limit = Limit {
    free: 100,
    max_delay: Duration::from_secs(60),
};
/// Für ein IPv6-Netz.
const NETWORK: Limit = Limit {
    free: 100,
    max_delay: Duration::from_secs(5 * 60),
};

/// Wofür gezählt wird.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    name: String,
    limit: Limit,
}

impl Key {
    /// Betrifft nur eine Gegenstelle.
    pub fn own(name: String) -> Self {
        Self {
            name,
            limit: STRICT,
        }
    }

    /// Haben mehrere gemeinsam.
    pub fn shared(name: String) -> Self {
        Self {
            name,
            limit: SHARED,
        }
    }

    /// Client-Adresse, bei IPv6 dazu ihr /64: Dort hat ein Rechner beliebig viele
    /// Adressen. Das Netz bremst nur mild, denn oft teilen es sich alle im Haus.
    pub fn client(purpose: &str, ip: IpAddr) -> Vec<Self> {
        let ip = ip.to_canonical();
        let mut keys = vec![Self::own(format!("{purpose}:{ip}"))];
        if ip.is_ipv6()
            && let Ok(net) = IpNet::new(ip, 64)
        {
            keys.push(Self {
                name: format!("{purpose}:{}", net.trunc()),
                limit: NETWORK,
            });
        }
        keys
    }
}

/// Einträge ohne neuen Fehlversuch werden danach vergessen.
const FORGET_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// Höchstzahl gemerkter Schlüssel.
const MAX_ENTRIES: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    last: Instant,
    /// `last` vor dem jüngsten Versuch.
    before: Instant,
}

impl Entry {
    /// Lange kein neuer Versuch: zählt nicht mehr.
    fn is_stale(&self, now: Instant) -> bool {
        now.duration_since(self.last) >= FORGET_AFTER
    }

    fn blocked_until(&self, limit: Limit) -> Option<Instant> {
        let over = self.failures.checked_sub(limit.free + 1)?;
        let secs = 1u64.checked_shl(over.min(20)).unwrap_or(u64::MAX);
        let delay = Duration::from_secs(secs).min(limit.max_delay);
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
    /// [`Throttle::succeeded`] zurückgenommen, dafür ist der Zeitpunkt.
    pub fn begin(&self, keys: &[Key]) -> Result<Instant, Duration> {
        let now = Instant::now();
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wait = keys
            .iter()
            .filter_map(|k| map.get(&k.name)?.blocked_until(k.limit))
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
            if map.len() >= MAX_ENTRIES && !map.contains_key(&k.name) {
                // Notfall: ältesten Eintrag verdrängen, statt unbegrenzt zu wachsen.
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, e)| e.last)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                }
            }
            let e = map.entry(k.name.clone()).or_insert(Entry {
                failures: 0,
                last: now,
                before: now,
            });
            e.before = e.last;
            if e.is_stale(now) {
                e.failures = 0;
                e.before = now;
            }
            e.failures = e.failures.saturating_add(1);
            e.last = now;
        }
        Ok(now)
    }

    /// Nach Erfolg: `reset`-Schlüssel ganz löschen, bei `undo`-Schlüsseln nur den
    /// eben gezählten Versuch zurücknehmen. So setzt eine erfolgreiche Anmeldung
    /// nicht die Bremse der ganzen Adresse zurück, lässt andere dort aber auch nicht
    /// noch einmal warten.
    pub fn succeeded(&self, begun: Instant, reset: &[Key], undo: &[Key]) {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for k in reset {
            map.remove(&k.name);
        }
        for k in undo {
            if let Some(e) = map.get_mut(&k.name) {
                e.failures = e.failures.saturating_sub(1);
                // Kam inzwischen ein anderer Versuch dazu, zählt dessen Zeit.
                if e.last == begun {
                    e.last = e.before;
                }
                if e.failures == 0 {
                    map.remove(&k.name);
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

    fn own(name: &str) -> Key {
        Key::own(name.into())
    }

    #[test]
    fn free_attempts_then_backoff() {
        let t = Throttle::default();
        let (ip1, ip2, session) = (own("ip:1"), own("ip:2"), own("session:a"));
        let mut begun = Instant::now();
        for _ in 0..=STRICT.free {
            begun = t.begin(&[ip1.clone(), session.clone()]).unwrap();
        }
        // Jetzt gesperrt, auch für parallele Anfragen ohne Ergebnis dazwischen.
        let w = t.begin(std::slice::from_ref(&ip1)).unwrap_err();
        assert!(w <= Duration::from_secs(1) && w > Duration::ZERO);
        assert!(t.begin(std::slice::from_ref(&ip2)).is_ok());
        assert!(t.begin(&[ip2, session.clone()]).is_err());
        t.succeeded(begun, std::slice::from_ref(&session), &[ip1]);
        assert!(t.begin(&[session]).is_ok());
        // ip:1 hat noch 3 von 4 Versuchen: nicht zurückgesetzt.
        assert_eq!(t.map.lock().unwrap().get("ip:1").unwrap().failures, 3);
    }

    #[test]
    fn success_does_not_accumulate() {
        let t = Throttle::default();
        for _ in 0..20 {
            let begun = t.begin(&[own("ip:9"), own("user:x")]).unwrap();
            t.succeeded(begun, &[own("user:x")], &[own("ip:9")]);
        }
        assert!(t.map.lock().unwrap().is_empty());
    }

    #[test]
    fn success_does_not_make_others_wait() {
        let t = Throttle::default();
        let ip = [own("ip:1")];
        for _ in 0..=STRICT.free {
            t.begin(&ip).unwrap();
        }
        std::thread::sleep(t.begin(&ip).unwrap_err());
        let begun = t.begin(&ip).unwrap();
        assert!(t.begin(&ip).is_err());
        t.succeeded(begun, &[], &ip);
        // Der nächste scheitert. Ein Erfolg, der länger dauerte, ändert daran nichts.
        t.begin(&ip).unwrap();
        t.succeeded(begun, &[], &ip);
        assert!(t.begin(&ip).is_err());
    }

    #[test]
    fn one_client_does_not_lock_out_others() {
        let t = Throttle::default();
        let keys = |ip: &str| {
            let mut k = Key::client("ip", ip.parse().unwrap());
            k.push(Key::shared("user:anna".into()));
            k
        };
        let tries = (0..500).filter(|_| t.begin(&keys("10.0.0.2")).is_ok());
        assert_eq!(tries.count(), 4);
        assert!(t.begin(&keys("10.0.0.3")).is_ok());
        // Viele Adressen zusammen bremst das Konto, aber nur kurz.
        for i in 0..200 {
            let _ = t.begin(&keys(&format!("10.0.1.{i}")));
        }
        let wait = t.begin(&keys("10.0.0.4")).unwrap_err();
        assert!(wait <= SHARED.max_delay);
    }

    #[test]
    fn changing_ipv6_addresses_does_not_help() {
        let t = Throttle::default();
        let client = |ip: &str| Key::client("ip", ip.parse().unwrap());
        let tries = (0..500).filter(|i| t.begin(&client(&format!("fd00::{i:x}"))).is_ok());
        assert_eq!(tries.count(), 101);
        assert!(t.begin(&client("fd00:0:0:1::1")).is_ok());
        // Dieselbe IPv4-Adresse in anderer Schreibweise.
        assert_eq!(client("::ffff:10.0.0.1"), client("10.0.0.1"));
        assert_eq!(client("10.0.0.1").len(), 1);
    }

    #[test]
    fn old_failures_are_forgotten() {
        let now = Instant::now();
        let old = Entry {
            failures: 50,
            last: now,
            before: now,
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
        t.begin(&[own("ip:1")]).unwrap();
        assert_eq!(t.map.lock().unwrap().get("ip:1").unwrap().failures, 1);
    }

    #[test]
    fn delay_is_capped() {
        let now = Instant::now();
        let e = Entry {
            failures: 1000,
            last: now,
            before: now,
        };
        for limit in [STRICT, SHARED, NETWORK] {
            let until = e.blocked_until(limit).unwrap();
            assert_eq!(until - e.last, limit.max_delay);
        }
    }

    #[test]
    fn table_is_bounded() {
        let t = Throttle::default();
        for i in 0..(MAX_ENTRIES + 50) {
            t.begin(&[own(&format!("k{i}"))]).unwrap();
        }
        assert!(t.map.lock().unwrap().len() <= MAX_ENTRIES);
    }

    #[test]
    fn human_text() {
        assert_eq!(human(Duration::from_secs(5)), "5 Sekunden");
        assert_eq!(human(Duration::from_secs(600)), "10 Minuten");
    }
}
