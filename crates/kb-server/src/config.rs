//! Konfiguration aus Umgebungsvariablen.
//!
//! Alle Werte werden beim Start einmal gelesen und geprüft. Ungültige Werte
//! führen zum Abbruch mit klarer Meldung (fail closed), nie zu stillen Standardwerten.

use std::{env, fmt, net::SocketAddr, path::PathBuf};

use ipnet::IpNet;

use crate::{quota::Quota, session::Lifetime};

/// Fester Name der Anwendung.
pub const APP_NAME: &str = "Knowledgebase";

/// Prüft, ob ein Netz vollständig in den privaten Standardbereichen oder im
/// CGNAT-Bereich (z. B. Tailscale) liegt. Alles andere wird beim Start gewarnt.
pub fn is_private_net(net: &IpNet) -> bool {
    DEFAULT_ALLOWED_NETWORKS
        .iter()
        .chain(["100.64.0.0/10"].iter())
        .filter_map(|s| s.parse::<IpNet>().ok())
        .any(|p| p.contains(net))
}

/// Netze, die immer erlaubt sind. Die Liste ist nur erweiterbar, nicht abschaltbar.
pub const DEFAULT_ALLOWED_NETWORKS: &[&str] = &[
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "::1/128",
    "fc00::/7",
];

/// Höchstlänge des Untertitels.
pub const MAX_SUBTITLE_CHARS: usize = 80;

/// Woher der Hauptschlüssel kommt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyMode {
    /// Schlüsseldatei, Standard: Docker-Secret.
    File(PathBuf),
    /// Tresor-Modus: Passphrase nach jedem Start (kommt mit dem Einrichtungs-Assistenten).
    Passphrase,
}

/// HTTPS-Betriebsart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsMode {
    /// Standard: selbst signiertes Zertifikat unter `data_dir/tls/`.
    SelfSigned,
    /// Eigenes Zertifikat und Schlüssel (PEM).
    Files {
        /// Zertifikatskette.
        cert: PathBuf,
        /// Privater Schlüssel.
        key: PathBuf,
    },
    /// Nur HTTP; erlaubt ausschließlich hinter eingetragenem Reverse Proxy.
    Off,
}

/// Geprüfte Laufzeit-Konfiguration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Adresse und Port, auf denen der Server lauscht.
    pub listen: SocketAddr,
    /// Datenverzeichnis (Volume).
    pub data_dir: PathBuf,
    /// Frei wählbarer Untertitel (später im Einrichtungs-Assistenten setzbar).
    pub subtitle: Option<String>,
    /// Erlaubte Client-Netze (Standard plus Erweiterungen).
    pub allowed_networks: Vec<IpNet>,
    /// Erlaubte Hostnamen (zusätzlich zu localhost und IP-Adressen).
    pub trusted_hosts: Vec<String>,
    /// Reverse Proxys, deren `X-Forwarded-For` ausgewertet wird.
    pub trusted_proxies: Vec<IpNet>,
    /// Standard-Gateway nicht sperren (nur wenn die Portweiterleitung die
    /// Quelladresse sicher erhält, siehe `net::default_gateways_v4`).
    pub trust_gateway: bool,
    /// Höchstzahl gleichzeitiger Verbindungen.
    pub max_connections: usize,
    /// Herkunft des Hauptschlüssels.
    pub key_mode: KeyMode,
    /// HTTPS-Betriebsart.
    pub tls: TlsMode,
    /// Laufzeiten der Sitzungen.
    pub session: Lifetime,
    /// Vorgabe für das Kontingent je Konto; die Verwaltung kann es ändern.
    pub quota: Quota,
}

/// Fehler beim Lesen der Konfiguration.
#[derive(Debug)]
pub struct ConfigError {
    var: &'static str,
    reason: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Ungültige Konfiguration in {}: {}",
            self.var, self.reason
        )
    }
}

impl std::error::Error for ConfigError {}

impl ConfigError {
    /// Nur der Grund, ohne Variablenname (für Formulare).
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

fn err(var: &'static str, reason: impl Into<String>) -> ConfigError {
    ConfigError {
        var,
        reason: reason.into(),
    }
}

/// Quelle für Konfigurationswerte (in Tests ersetzbar).
pub trait Source {
    /// Liest einen Wert; leere Werte zählen als nicht gesetzt.
    fn get(&self, key: &str) -> Option<String>;
}

/// Liest aus den Umgebungsvariablen des Prozesses.
#[derive(Debug)]
pub struct Env;

impl Source for Env {
    fn get(&self, key: &str) -> Option<String> {
        env::var(key).ok().filter(|v| !v.trim().is_empty())
    }
}

impl Config {
    /// Liest und prüft die Konfiguration.
    pub fn load(src: &impl Source) -> Result<Self, ConfigError> {
        let listen = match src.get("KB_LISTEN") {
            Some(v) => v
                .trim()
                .parse()
                .map_err(|_| err("KB_LISTEN", "erwartet Adresse:Port, z. B. 0.0.0.0:8080"))?,
            None => SocketAddr::from(([0, 0, 0, 0], 8080)),
        };

        let data_dir = PathBuf::from(src.get("KB_DATA_DIR").unwrap_or_else(|| "/data".into()));
        if !data_dir.is_absolute() {
            return Err(err("KB_DATA_DIR", "muss ein absoluter Pfad sein"));
        }

        let subtitle = src.get("KB_SUBTITLE").map(|s| s.trim().to_owned());
        if let Some(s) = &subtitle {
            if s.chars().count() > MAX_SUBTITLE_CHARS {
                return Err(err(
                    "KB_SUBTITLE",
                    format!("höchstens {MAX_SUBTITLE_CHARS} Zeichen"),
                ));
            }
            if s.chars().any(crate::text::is_hidden) {
                return Err(err(
                    "KB_SUBTITLE",
                    "keine Steuer- oder Richtungszeichen erlaubt",
                ));
            }
        }

        let mut allowed_networks =
            parse_nets("KB_ALLOWED_NETWORKS", DEFAULT_ALLOWED_NETWORKS.join(","))?;
        if let Some(extra) = src.get("KB_ALLOWED_NETWORKS") {
            allowed_networks.extend(parse_extra_networks("KB_ALLOWED_NETWORKS", &extra)?);
        }

        let trusted_proxies = match src.get("KB_TRUSTED_PROXIES") {
            Some(v) => parse_nets("KB_TRUSTED_PROXIES", v)?,
            None => Vec::new(),
        };

        let trusted_hosts = match src.get("KB_TRUSTED_HOSTS") {
            Some(v) => parse_hosts("KB_TRUSTED_HOSTS", &v)?,
            None => Vec::new(),
        };

        let max_connections = match src.get("KB_MAX_CONNECTIONS") {
            Some(v) => v
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=10_000).contains(n))
                .ok_or_else(|| err("KB_MAX_CONNECTIONS", "Zahl zwischen 1 und 10000"))?,
            None => 256,
        };

        let trust_gateway = match src.get("KB_TRUST_GATEWAY").as_deref().map(str::trim) {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => return Err(err("KB_TRUST_GATEWAY", "erlaubt: true, false")),
        };

        let key_mode = match src.get("KB_KEY_MODE").as_deref().map(str::trim) {
            None | Some("file") => {
                let p = PathBuf::from(
                    src.get("KB_MASTER_KEY_FILE")
                        .unwrap_or_else(|| "/run/secrets/kb_master_key".into()),
                );
                if !p.is_absolute() {
                    return Err(err("KB_MASTER_KEY_FILE", "muss ein absoluter Pfad sein"));
                }
                KeyMode::File(p)
            }
            Some("passphrase") => KeyMode::Passphrase,
            Some(_) => return Err(err("KB_KEY_MODE", "erlaubt: file, passphrase")),
        };

        let tls = match src.get("KB_TLS").as_deref().map(str::trim) {
            None | Some("self-signed") => TlsMode::SelfSigned,
            Some("files") => {
                let cert = src.get("KB_TLS_CERT_FILE").map(PathBuf::from);
                let key = src.get("KB_TLS_KEY_FILE").map(PathBuf::from);
                match (cert, key) {
                    (Some(cert), Some(key)) if cert.is_absolute() && key.is_absolute() => {
                        TlsMode::Files { cert, key }
                    }
                    _ => {
                        return Err(err(
                            "KB_TLS_CERT_FILE/KB_TLS_KEY_FILE",
                            "bei KB_TLS=files beide als absolute Pfade setzen",
                        ));
                    }
                }
            }
            Some("off") => {
                if trusted_proxies.is_empty() {
                    return Err(err(
                        "KB_TLS",
                        "'off' nur mit KB_TRUSTED_PROXIES (HTTP nur hinter Reverse Proxy)",
                    ));
                }
                TlsMode::Off
            }
            Some(_) => return Err(err("KB_TLS", "erlaubt: self-signed, files, off")),
        };

        let idle_hours = bounded(src, "KB_SESSION_IDLE_HOURS", 1..=168, 12)?;
        let max_days = bounded(src, "KB_SESSION_MAX_DAYS", 1..=90, 14)?;
        let session = Lifetime {
            idle: idle_hours * 3600,
            absolute: max_days * 86_400,
        };

        let quota = Quota::new(
            bounded(src, "KB_QUOTA_GB", Quota::GB_RANGE, Quota::DEFAULT_GB)?,
            bounded(
                src,
                "KB_QUOTA_ENTRIES",
                Quota::ENTRIES_RANGE,
                Quota::DEFAULT_ENTRIES,
            )?,
        );

        Ok(Self {
            session,
            quota,
            listen,
            key_mode,
            tls,
            trust_gateway,
            data_dir,
            subtitle,
            allowed_networks,
            trusted_hosts,
            trusted_proxies,
            max_connections,
        })
    }
}

fn bounded(
    src: &impl Source,
    var: &'static str,
    range: std::ops::RangeInclusive<i64>,
    default: i64,
) -> Result<i64, ConfigError> {
    match src.get(var) {
        Some(v) => v
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|n| range.contains(n))
            .ok_or_else(|| {
                err(
                    var,
                    format!("Zahl zwischen {} und {}", range.start(), range.end()),
                )
            }),
        None => Ok(default),
    }
}

/// Zusätzliche erlaubte Netze (Komma oder Zeilenumbruch getrennt). Zu große Netze
/// würden die Erlaubnisliste praktisch abschalten und werden abgelehnt.
pub fn parse_extra_networks(var: &'static str, list: &str) -> Result<Vec<IpNet>, ConfigError> {
    let nets = parse_nets(var, list)?;
    if let Some(n) = nets.iter().find(|n| match n {
        IpNet::V4(v4) => v4.prefix_len() < 8,
        IpNet::V6(v6) => v6.prefix_len() < 32,
    }) {
        return Err(err(
            var,
            format!("{n} ist zu groß (mindestens /8 bei IPv4, /32 bei IPv6)"),
        ));
    }
    Ok(nets)
}

fn parse_nets(var: &'static str, list: impl AsRef<str>) -> Result<Vec<IpNet>, ConfigError> {
    list.as_ref()
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            // Einzelne Adressen ohne Präfix sind erlaubt.
            s.parse::<IpNet>()
                .or_else(|_| s.parse::<std::net::IpAddr>().map(IpNet::from))
                .map(|n| n.trunc())
                .map_err(|_| err(var, format!("kein gültiges Netz: {s:?}")))
        })
        .collect()
}

/// Hostnamen (Komma oder Zeilenumbruch getrennt), klein geschrieben.
pub fn parse_hosts(var: &'static str, list: &str) -> Result<Vec<String>, ConfigError> {
    list.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|h| {
            let h = h.to_ascii_lowercase();
            let valid = h.len() <= 253
                && h.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                });
            if valid {
                Ok(h)
            } else {
                Err(err(var, format!("kein gültiger Hostname: {h:?}")))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use super::*;

    struct Map(HashMap<&'static str, &'static str>);
    impl Source for Map {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).map(|v| (*v).to_owned())
        }
    }
    fn load(pairs: &[(&'static str, &'static str)]) -> Result<Config, ConfigError> {
        Config::load(&Map(pairs.iter().copied().collect()))
    }

    #[test]
    fn defaults() {
        let c = load(&[]).unwrap();
        assert_eq!(c.listen.port(), 8080);
        assert_eq!(c.data_dir, PathBuf::from("/data"));
        assert_eq!(c.session.idle, 12 * 3600);
        assert_eq!(c.session.absolute, 14 * 86_400);
        assert_eq!(c.allowed_networks.len(), DEFAULT_ALLOWED_NETWORKS.len());
        assert!(c.trusted_proxies.is_empty());
        assert_eq!(
            c.key_mode,
            KeyMode::File("/run/secrets/kb_master_key".into())
        );
    }

    #[test]
    fn networks_extend_defaults() {
        let c = load(&[("KB_ALLOWED_NETWORKS", "100.64.0.0/10, 203.0.113.7")]).unwrap();
        assert_eq!(c.allowed_networks.len(), DEFAULT_ALLOWED_NETWORKS.len() + 2);
    }

    #[test]
    fn rejects_invalid_values() {
        assert!(load(&[("KB_ALLOWED_NETWORKS", "nope")]).is_err());
        assert!(load(&[("KB_ALLOWED_NETWORKS", "0.0.0.0/0")]).is_err());
        assert!(load(&[("KB_ALLOWED_NETWORKS", "::/0")]).is_err());
        assert!(load(&[("KB_ALLOWED_NETWORKS", "100.64.0.0/7")]).is_err());
        assert!(load(&[("KB_DATA_DIR", "relative")]).is_err());
        assert!(load(&[("KB_TRUSTED_HOSTS", "bad_host")]).is_err());
        assert!(load(&[("KB_SUBTITLE", "a\nb")]).is_err());
        assert!(load(&[("KB_LISTEN", "8080")]).is_err());
        assert!(load(&[("KB_MAX_CONNECTIONS", "0")]).is_err());
        assert!(load(&[("KB_TRUST_GATEWAY", "yes")]).is_err());
        assert!(load(&[("KB_KEY_MODE", "env")]).is_err());
        assert!(load(&[("KB_TLS", "off")]).is_err());
        assert!(load(&[("KB_TLS", "files")]).is_err());
        assert!(load(&[("KB_TLS", "plain")]).is_err());
        assert!(load(&[("KB_MASTER_KEY_FILE", "key")]).is_err());
        assert_eq!(load(&[]).unwrap().quota, Quota::default());
        let q = load(&[("KB_QUOTA_GB", "50"), ("KB_QUOTA_ENTRIES", "7")]).unwrap();
        assert_eq!(q.quota, Quota::new(50, 7));
        assert!(load(&[("KB_QUOTA_GB", "0")]).is_err());
        assert!(load(&[("KB_QUOTA_ENTRIES", "viele")]).is_err());
        assert!(load(&[("KB_SESSION_IDLE_HOURS", "0")]).is_err());
        assert!(load(&[("KB_SESSION_MAX_DAYS", "365")]).is_err());
    }

    #[test]
    fn plain_http_only_behind_proxy() {
        let c = load(&[("KB_TLS", "off"), ("KB_TRUSTED_PROXIES", "172.20.0.2")]).unwrap();
        assert_eq!(c.tls, TlsMode::Off);
    }

    /// Was in der Anleitung steht, muss es geben und über `.env` ankommen.
    #[test]
    fn documented_settings_reach_the_container() {
        const FIXED: [&str; 3] = ["KB_LISTEN", "KB_DATA_DIR", "KB_MASTER_KEY_FILE"];
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let read = |p: &str| std::fs::read_to_string(format!("{root}/{p}")).unwrap();
        let docs = read("docs/betrieb.md");
        let documented: BTreeSet<&str> = docs
            .lines()
            .filter(|l| l.starts_with("| `KB_"))
            .filter_map(|l| l.split('|').nth(1))
            .flat_map(|cell| cell.split('`').filter(|s| s.starts_with("KB_")))
            .collect();
        let source = include_str!("config.rs");
        let mut used: BTreeSet<&str> = source
            .split("mod tests")
            .next()
            .unwrap()
            .split('"')
            .filter(|s| s.starts_with("KB_") && !s.contains('/'))
            .collect();
        used.insert("KB_LOG");
        assert_eq!(documented, used);

        let compose = read("compose.yaml");
        let passed: BTreeSet<&str> = compose
            .lines()
            .filter_map(|l| l.trim().split_once(": "))
            .filter(|(k, v)| v.starts_with(&format!("${{{k}:-")))
            .map(|(k, _)| k)
            .collect();
        let expected = documented.into_iter().filter(|k| !FIXED.contains(k));
        assert_eq!(passed, expected.collect());
    }

    #[test]
    fn hosts_lowercased() {
        let c = load(&[("KB_TRUSTED_HOSTS", "KB.Home.Arpa")]).unwrap();
        assert_eq!(c.trusted_hosts, vec!["kb.home.arpa".to_owned()]);
    }
}
