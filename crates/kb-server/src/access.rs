//! Zusätzliche Netze und Hostnamen aus der Einrichtung.
//!
//! Die Werte ergänzen `KB_ALLOWED_NETWORKS` und `KB_TRUSTED_HOSTS`, ersetzen sie aber
//! nie: Was in der `.env` steht, bleibt die feste Untergrenze. Sie liegen bewusst nicht
//! in der verschlüsselten DB, sondern in `data_dir/settings/access`, damit sie schon
//! vor dem Entsperren (Tresor-Modus) und für das Zertifikat beim Start gelten. Sie sind
//! nicht geheim; wer die Datei ändern kann, hat ohnehin Zugriff auf das Volume.

use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use ipnet::IpNet;

use crate::{config, db};

/// Höchstzahl zusätzlicher Einträge je Liste.
pub const MAX_ENTRIES: usize = 32;
const HEADER: &str = "# Knowledgebase: zusätzliche Netze und Hostnamen (aus der Einrichtung)";

/// Zusätzliche Netze und Hostnamen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extras {
    /// Zusätzliche erlaubte Netze.
    pub networks: Vec<IpNet>,
    /// Zusätzliche erlaubte Hostnamen.
    pub hosts: Vec<String>,
}

impl Extras {
    /// Netze als Text, eine Zeile pro Eintrag (für das Formular).
    pub fn networks_text(&self) -> String {
        self.networks
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Hostnamen als Text, eine Zeile pro Eintrag.
    pub fn hosts_text(&self) -> String {
        self.hosts.join("\n")
    }

    /// Ohne Einträge, die schon in der Konfiguration stehen, und ohne Doppelte.
    fn without(mut self, cfg: &config::Config) -> Self {
        let mut nets: Vec<IpNet> = Vec::new();
        for n in self.networks {
            if !cfg.allowed_networks.contains(&n) && !nets.contains(&n) {
                nets.push(n);
            }
        }
        let mut hosts: Vec<String> = Vec::new();
        for h in self.hosts {
            if !cfg.trusted_hosts.contains(&h) && !hosts.contains(&h) && h != "localhost" {
                hosts.push(h);
            }
        }
        self.networks = nets;
        self.hosts = hosts;
        self
    }
}

/// Pfad der Datei.
pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("settings").join("access")
}

/// Prüft Formulareingaben (Komma oder Zeilenumbruch getrennt).
pub fn parse_form(networks: &str, hosts: &str, cfg: &config::Config) -> Result<Extras, String> {
    let networks = config::parse_extra_networks("Netze", networks)
        .map_err(|e| format!("Netze: {}", e.reason()))?;
    let hosts = config::parse_hosts("Hostnamen", hosts)
        .map_err(|e| format!("Hostnamen: {}", e.reason()))?;
    let extras = Extras { networks, hosts }.without(cfg);
    if extras.networks.len() > MAX_ENTRIES || extras.hosts.len() > MAX_ENTRIES {
        return Err(format!("Höchstens {MAX_ENTRIES} Einträge je Liste."));
    }
    Ok(extras)
}

/// Liest die Datei. Fehlt sie, gibt es keine Ergänzungen. Ist sie kaputt, startet
/// die App nicht (fail closed).
pub fn load(data_dir: &Path, cfg: &config::Config) -> Result<Extras, String> {
    let file = path(data_dir);
    let raw = match fs::read_to_string(&file) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Extras::default()),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let mut nets = Vec::new();
    let mut hosts = Vec::new();
    for line in raw.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once(' ') {
            Some(("network", v)) => nets.push(v.trim()),
            Some(("host", v)) => hosts.push(v.trim()),
            _ => return Err(format!("{}: unbekannte Zeile {line:?}", file.display())),
        }
    }
    parse_form(&nets.join(","), &hosts.join(","), cfg)
        .map_err(|e| format!("{}: {e}", file.display()))
}

/// Schreibt die Datei atomar (erst temporär, dann umbenennen), nur für die App lesbar.
pub fn save(data_dir: &Path, extras: &Extras) -> std::io::Result<()> {
    let file = path(data_dir);
    let dir = data_dir.join("settings");
    db::create_private_dir(&dir)?;
    let mut text = format!("{HEADER}\n");
    for n in &extras.networks {
        text.push_str(&format!("network {n}\n"));
    }
    for h in &extras.hosts {
        text.push_str(&format!("host {h}\n"));
    }
    let tmp = dir.join("access.tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, &file)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    struct Map(HashMap<&'static str, &'static str>);
    impl config::Source for Map {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).map(|v| (*v).to_owned())
        }
    }

    fn cfg() -> config::Config {
        config::Config::load(&Map([("KB_TRUSTED_HOSTS", "kb.home.arpa")]
            .into_iter()
            .collect()))
        .unwrap()
    }

    #[test]
    fn form_rules() {
        let c = cfg();
        let e = parse_form(
            "100.64.0.0/10\r\n203.0.113.7, 10.0.0.0/8",
            "Wiki.Lan\nkb.home.arpa",
            &c,
        )
        .unwrap();
        // 10.0.0.0/8 und kb.home.arpa stehen schon in der Konfiguration.
        assert_eq!(e.networks.len(), 2);
        assert_eq!(e.hosts, vec!["wiki.lan".to_owned()]);
        assert!(parse_form("0.0.0.0/0", "", &c).is_err());
        assert!(parse_form("::/16", "", &c).is_err());
        assert!(parse_form("quatsch", "", &c).is_err());
        assert!(parse_form("", "bad_host", &c).is_err());
        let many: Vec<String> = (0..40).map(|i| format!("h{i}.lan")).collect();
        assert!(parse_form("", &many.join(","), &c).is_err());
        assert_eq!(parse_form("", "", &c).unwrap(), Extras::default());
    }

    #[test]
    fn save_load_roundtrip_and_strict() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg();
        assert_eq!(load(dir.path(), &c).unwrap(), Extras::default());
        let e = parse_form("100.64.0.0/10", "wiki.lan", &c).unwrap();
        save(dir.path(), &e).unwrap();
        assert_eq!(load(dir.path(), &c).unwrap(), e);
        let mode = fs::metadata(path(dir.path())).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        fs::write(path(dir.path()), "network 0.0.0.0/0\n").unwrap();
        assert!(load(dir.path(), &c).is_err());
        fs::write(path(dir.path()), "irgendwas\n").unwrap();
        assert!(load(dir.path(), &c).is_err());
    }
}
