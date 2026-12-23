//! HTTPS als Standard: TLS 1.3 mit rustls, Zertifikat
//! eigenes oder beim ersten Start selbst signiert.

use std::{
    fmt, fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
};

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use rustls::{ServerConfig, crypto::aws_lc_rs};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tokio_rustls::TlsAcceptor;

/// Laufzeit eines selbst erzeugten Zertifikats.
const SELF_SIGNED_DAYS: i64 = 397;
/// Rechtzeitig vor Ablauf neu erzeugen.
const RENEW_BEFORE_DAYS: i64 = 30;

/// Fehler beim Einrichten von TLS.
#[derive(Debug)]
pub enum TlsError {
    /// Datei nicht lesbar oder schreibbar.
    Io(PathBuf, std::io::Error),
    /// PEM-Inhalt ungültig.
    Pem(PathBuf, String),
    /// Zertifikat konnte nicht erzeugt werden.
    Generate(rcgen::Error),
    /// rustls lehnt Zertifikat oder Schlüssel ab.
    Rustls(rustls::Error),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(p, e) => write!(f, "TLS-Datei {}: {e}", p.display()),
            Self::Pem(p, e) => write!(f, "TLS-Datei {} ist kein gültiges PEM: {e}", p.display()),
            Self::Generate(e) => write!(f, "Zertifikat konnte nicht erzeugt werden: {e}"),
            Self::Rustls(e) => write!(f, "TLS-Konfiguration ungültig: {e}"),
        }
    }
}

impl std::error::Error for TlsError {}

/// Pfade zu Zertifikat (Kette) und privatem Schlüssel im PEM-Format.
#[derive(Debug, Clone)]
pub struct CertFiles {
    /// Zertifikatskette, Server-Zertifikat zuerst.
    pub cert: PathBuf,
    /// Privater Schlüssel (PKCS#8, SEC1 oder PKCS#1).
    pub key: PathBuf,
}

/// Fertige TLS-Einrichtung.
#[derive(Debug)]
pub struct Tls {
    /// rustls-Serverkonfiguration.
    pub config: Arc<ServerConfig>,
    /// SHA-256-Fingerabdruck des Server-Zertifikats (zum Abgleich im Browser).
    pub fingerprint: String,
}

/// TLS für neue Verbindungen, im laufenden Betrieb austauschbar.
#[derive(Clone)]
pub struct SharedAcceptor(Arc<RwLock<TlsAcceptor>>);

impl SharedAcceptor {
    /// Beginnt mit dieser Einrichtung.
    pub fn new(tls: &Tls) -> Self {
        Self(Arc::new(RwLock::new(tls.config.clone().into())))
    }

    /// Was jetzt gilt.
    pub fn current(&self) -> TlsAcceptor {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Gilt für alle weiteren Verbindungen; offene behalten ihre.
    pub fn replace(&self, tls: &Tls) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = tls.config.clone().into();
    }
}

/// Erneuert das selbst signierte Zertifikat, falls es bald abläuft, und nimmt es
/// sofort in Betrieb. `hosts` sind die Namen vom Start, damit neue Namen nicht
/// unerwartet ein neues Zertifikat auslösen. Liefert den neuen Fingerabdruck.
pub fn renew(
    acceptor: &SharedAcceptor,
    current: &str,
    dir: &Path,
    hosts: &[String],
) -> Result<Option<String>, TlsError> {
    let tls = self_signed(dir, hosts).or_else(|e| {
        // Scheitert es erst nach dem Schreiben des Zertifikats, gilt trotzdem das
        // neue: Der Healthcheck vergleicht mit der Datei. Passen Schlüssel und
        // Zertifikat dort nicht zusammen, lehnt `load` ab und das alte bleibt.
        load(&CertFiles {
            cert: dir.join("cert.pem"),
            key: dir.join("key.pem"),
        })
        .ok()
        .filter(|t| t.fingerprint != current)
        .ok_or(e)
    })?;
    if tls.fingerprint == current {
        return Ok(None);
    }
    acceptor.replace(&tls);
    Ok(Some(tls.fingerprint))
}

/// Lädt vorhandene Dateien. Der private Schlüssel darf nur für den Besitzer lesbar sein.
pub fn load(files: &CertFiles) -> Result<Tls, TlsError> {
    let mode = fs::metadata(&files.key)
        .map_err(|e| TlsError::Io(files.key.clone(), e))?
        .permissions()
        .mode()
        & 0o777;
    if mode & 0o077 != 0 {
        return Err(TlsError::Io(
            files.key.clone(),
            std::io::Error::other(format!(
                "Rechte {mode:o}: privater Schlüssel darf nur für den Besitzer lesbar sein"
            )),
        ));
    }
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&files.cert)
        .map_err(|e| TlsError::Pem(files.cert.clone(), e.to_string()))?
        .collect::<Result<_, _>>()
        .map_err(|e| TlsError::Pem(files.cert.clone(), e.to_string()))?;
    let key = PrivateKeyDer::from_pem_file(&files.key)
        .map_err(|e| TlsError::Pem(files.key.clone(), e.to_string()))?;
    build(chain, key)
}

/// Lädt das selbst signierte Zertifikat aus `dir` oder erzeugt es (neu), wenn es
/// fehlt oder bald abläuft.
pub fn self_signed(dir: &Path, hosts: &[String]) -> Result<Tls, TlsError> {
    let files = CertFiles {
        cert: dir.join("cert.pem"),
        key: dir.join("key.pem"),
    };
    let expiry_file = dir.join("expires");
    let hosts_file = dir.join("hosts");
    // Namensliste gehört zum Zertifikat: ändert sie sich, wird neu erzeugt.
    let mut wanted: Vec<String> = hosts.to_vec();
    wanted.sort();
    wanted.dedup();
    let wanted = wanted.join("\n");
    let same_hosts = fs::read_to_string(&hosts_file).is_ok_and(|h| h == wanted);
    let still_valid = fs::read_to_string(&expiry_file)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok())
        .is_some_and(|exp| exp - OffsetDateTime::now_utc() > Duration::days(RENEW_BEFORE_DAYS));
    if still_valid && same_hosts && files.cert.exists() && files.key.exists() {
        return load(&files);
    }

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| TlsError::Io(dir.to_owned(), e))?;
    let (cert_pem, key_pem, expires) = generate(hosts)?;
    // Erst die Gültigkeits-Marker entfernen: bricht das Schreiben ab, wird beim
    // nächsten Start sauber neu erzeugt statt neuer Schlüssel + altes Zertifikat.
    for marker in [&expiry_file, &hosts_file] {
        match fs::remove_file(marker) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(TlsError::Io(marker.to_path_buf(), e)),
        }
    }
    write_private(&files.key, key_pem.as_bytes())?;
    write_private(&files.cert, cert_pem.as_bytes())?;
    write_private(
        &expiry_file,
        expires.unix_timestamp().to_string().as_bytes(),
    )?;
    write_private(&hosts_file, wanted.as_bytes())?;
    tracing::info!(path = %files.cert.display(), "Neues selbst signiertes Zertifikat erzeugt");
    load(&files)
}

fn generate(hosts: &[String]) -> Result<(String, String, OffsetDateTime), TlsError> {
    let mut names: Vec<String> = vec!["localhost".into()];
    names.extend(hosts.iter().cloned());
    let mut params = CertificateParams::new(names).map_err(TlsError::Generate)?;
    for ip in ["127.0.0.1", "::1"] {
        if let Ok(addr) = ip.parse() {
            params.subject_alt_names.push(SanType::IpAddress(addr));
        }
    }
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Knowledgebase (selbst signiert)");
    params.distinguished_name = dn;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::hours(1);
    let expires = now + Duration::days(SELF_SIGNED_DAYS);
    params.not_after = expires;
    // ECDSA P-256 mit SHA-256 (Standard von rcgen).
    let key = KeyPair::generate().map_err(TlsError::Generate)?;
    let cert = params.self_signed(&key).map_err(TlsError::Generate)?;
    Ok((cert.pem(), key.serialize_pem(), expires))
}

fn write_private(path: &Path, data: &[u8]) -> Result<(), TlsError> {
    let tmp = path.with_extension("tmp");
    let io = |e| TlsError::Io(path.to_owned(), e);
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(io)?;
    f.write_all(data).map_err(io)?;
    f.sync_all().map_err(io)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(io)?;
    fs::rename(&tmp, path).map_err(io)
}

fn build(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Tls, TlsError> {
    let fingerprint = chain
        .first()
        .map(fingerprint)
        .ok_or_else(|| TlsError::Pem(PathBuf::from("Zertifikat"), "leere Kette".into()))?;
    // Nur TLS 1.3 (Mozilla-Profil "Modern"), Provider aws-lc-rs: AES-GCM und
    // ChaCha20-Poly1305, Schlüsseltausch inkl. hybridem X25519MLKEM768 (Post-Quanten).
    let mut config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(TlsError::Rustls)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(TlsError::Rustls)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config.max_early_data_size = 0;
    Ok(Tls {
        config: Arc::new(config),
        fingerprint,
    })
}

/// SHA-256-Fingerabdruck im üblichen Format `AA:BB:…`.
pub fn fingerprint(cert: &CertificateDer<'_>) -> String {
    Sha256::digest(cert.as_ref())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_reuses_and_protects_self_signed() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("tls");
        let a = self_signed(&d, &["kb.home.arpa".into()]).unwrap();
        let b = self_signed(&d, &["kb.home.arpa".into()]).unwrap();
        assert_eq!(
            a.fingerprint, b.fingerprint,
            "vorhandenes Zertifikat wird weiterverwendet"
        );
        let c = self_signed(&d, &["kb2.home.arpa".into()]).unwrap();
        assert_ne!(
            a.fingerprint, c.fingerprint,
            "neue Hostnamen erzeugen ein neues Zertifikat"
        );
        assert_eq!(a.fingerprint.len(), 32 * 3 - 1);
        for f in ["cert.pem", "key.pem", "expires", "hosts"] {
            let mode = fs::metadata(d.join(f)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{f}");
        }
        let dmode = fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700);
        assert_eq!(a.config.alpn_protocols.len(), 2);
    }

    #[test]
    fn renews_when_expiring() {
        let dir = tempfile::tempdir().unwrap();
        let a = self_signed(dir.path(), &[]).unwrap();
        // Abgebrochene Erneuerung (Marker fehlt) führt zu sauberer Neuerzeugung.
        fs::remove_file(dir.path().join("hosts")).unwrap();
        let a2 = self_signed(dir.path(), &[]).unwrap();
        assert_ne!(a.fingerprint, a2.fingerprint);
        let a = a2;
        let soon = OffsetDateTime::now_utc() + Duration::days(5);
        fs::write(
            dir.path().join("expires"),
            soon.unix_timestamp().to_string(),
        )
        .unwrap();
        let b = self_signed(dir.path(), &[]).unwrap();
        assert_ne!(a.fingerprint, b.fingerprint);
    }

    #[test]
    fn renewal_reaches_the_running_server() {
        let dir = tempfile::tempdir().unwrap();
        let old = self_signed(dir.path(), &[]).unwrap();
        let shared = SharedAcceptor::new(&old);
        let same = |tls: &Tls| Arc::ptr_eq(shared.current().config(), &tls.config);
        assert!(same(&old));
        let renewed = renew(&shared, &old.fingerprint, dir.path(), &[]).unwrap();
        assert_eq!(renewed, None);
        assert!(same(&old), "noch lange gültig: nichts tauschen");
        let soon = OffsetDateTime::now_utc() + Duration::days(5);
        fs::write(
            dir.path().join("expires"),
            soon.unix_timestamp().to_string(),
        )
        .unwrap();
        let new = renew(&shared, &old.fingerprint, dir.path(), &[])
            .unwrap()
            .unwrap();
        assert_ne!(new, old.fingerprint);
        assert!(!same(&old));
        // Der Healthcheck vergleicht mit der Datei: Sie passt zum neuen.
        assert_eq!(self_signed(dir.path(), &[]).unwrap().fingerprint, new);

        // Schreiben bricht nach dem Zertifikat ab: Datei und Betrieb bleiben gleich.
        fs::remove_file(dir.path().join("expires")).unwrap();
        fs::create_dir(dir.path().join("expires.tmp")).unwrap();
        let third = renew(&shared, &new, dir.path(), &[]).unwrap().unwrap();
        assert_ne!(third, new);
        let in_file = load(&CertFiles {
            cert: dir.path().join("cert.pem"),
            key: dir.path().join("key.pem"),
        });
        assert_eq!(in_file.unwrap().fingerprint, third);
        // Bricht es schon vor dem Zertifikat ab, bleibt das bisherige.
        fs::create_dir(dir.path().join("cert.tmp")).unwrap();
        assert!(renew(&shared, &third, dir.path(), &[]).is_err());
    }

    /// Echter Handshake im Speicher: TLS 1.3 und hybrider Post-Quanten-Schlüsseltausch.
    #[test]
    fn handshake_uses_tls13_and_post_quantum_group() {
        use rustls::{ClientConnection, NamedGroup, ProtocolVersion, ServerConnection};

        let dir = tempfile::tempdir().unwrap();
        let tls = self_signed(dir.path(), &[]).unwrap();
        let leaf = CertificateDer::pem_file_iter(dir.path().join("cert.pem"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let client_cfg = crate::health::pinned_client_config(leaf).unwrap();
        let name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
        let mut client = ClientConnection::new(Arc::new(client_cfg), name).unwrap();
        let mut server = ServerConnection::new(tls.config.clone()).unwrap();
        for _ in 0..10 {
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            server.read_tls(&mut buf.as_slice()).unwrap();
            server.process_new_packets().unwrap();
            let mut buf = Vec::new();
            server.write_tls(&mut buf).unwrap();
            client.read_tls(&mut buf.as_slice()).unwrap();
            client.process_new_packets().unwrap();
            if !client.is_handshaking() && !server.is_handshaking() {
                break;
            }
        }
        assert!(!client.is_handshaking());
        assert_eq!(server.protocol_version(), Some(ProtocolVersion::TLSv1_3));
        let group = server.negotiated_key_exchange_group().unwrap().name();
        assert_eq!(group, NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn rejects_garbage_files() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("c.pem");
        let key = dir.path().join("k.pem");
        fs::write(&cert, "kein pem").unwrap();
        fs::write(&key, "kein pem").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&CertFiles { cert, key }).is_err());
    }

    #[test]
    fn rejects_readable_private_key() {
        let dir = tempfile::tempdir().unwrap();
        self_signed(dir.path(), &[]).unwrap();
        let key = dir.path().join("key.pem");
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        let files = CertFiles {
            cert: dir.path().join("cert.pem"),
            key,
        };
        assert!(matches!(load(&files), Err(TlsError::Io(..))));
    }
}
