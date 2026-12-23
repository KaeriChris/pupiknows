//! `knowledgebase healthcheck`: Prüfung für den Container-Healthcheck.
//!
//! Spricht nur die eigene Loopback-Adresse an; kein allgemeiner Netzwerk-Client.
//! Im HTTPS-Modus wird genau das Zertifikat der App erwartet (Pinning), keine CA.

use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature},
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

use crate::{
    config::{Config, TlsMode},
    tls,
};

const TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST: &[u8] = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

/// Fragt `/healthz` auf der lokalen Adresse ab.
pub fn probe(config: &Config) -> ExitCode {
    let ip = match config.listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    let addr = SocketAddr::new(ip, config.listen.port());
    let result = match &config.tls {
        TlsMode::Off => check_plain(addr),
        TlsMode::SelfSigned => {
            let dir = config.data_dir.join("tls");
            check_tls(addr, &dir.join("cert.pem"))
        }
        TlsMode::Files { cert, .. } => check_tls(addr, cert),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            tracing::error!(error = %e, "Healthcheck fehlgeschlagen");
            ExitCode::FAILURE
        }
    }
}

fn connect(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let s = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    Ok(s)
}

fn status_ok(mut s: impl Read + Write) -> std::io::Result<bool> {
    s.write_all(REQUEST)?;
    s.flush()?;
    let mut buf = [0u8; 12];
    s.read_exact(&mut buf)?;
    Ok(buf.starts_with(b"HTTP/1.1 200"))
}

fn check_plain(addr: SocketAddr) -> std::io::Result<bool> {
    status_ok(connect(addr)?)
}

fn check_tls(addr: SocketAddr, cert_path: &std::path::Path) -> std::io::Result<bool> {
    use rustls_pki_types::pem::PemObject;
    let leaf = CertificateDer::pem_file_iter(cert_path)
        .map_err(std::io::Error::other)?
        .next()
        .ok_or_else(|| std::io::Error::other("kein Zertifikat gefunden"))?
        .map_err(std::io::Error::other)?;
    let config = pinned_client_config(leaf).map_err(std::io::Error::other)?;
    let name = ServerName::IpAddress(addr.ip().into());
    let conn = ClientConnection::new(Arc::new(config), name).map_err(std::io::Error::other)?;
    status_ok(StreamOwned::new(conn, connect(addr)?))
}

/// Client-Konfiguration, die nur das angegebene Zertifikat akzeptiert (TLS 1.3).
pub fn pinned_client_config(leaf: CertificateDer<'static>) -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier = Arc::new(PinnedCert {
        leaf,
        provider: provider.clone(),
    });
    Ok(ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

/// Akzeptiert genau ein bekanntes Zertifikat (byte-genau) und prüft die
/// Handshake-Signatur mit dessen Schlüssel.
#[derive(Debug)]
struct PinnedCert {
    leaf: CertificateDer<'static>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.leaf.as_ref() {
            Ok(ServerCertVerified::assertion())
        } else {
            tracing::error!(
                expected = %tls::fingerprint(&self.leaf),
                got = %tls::fingerprint(end_entity),
                "Healthcheck: unerwartetes Zertifikat"
            );
            Err(rustls::Error::General("unerwartetes Zertifikat".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 ist nicht erlaubt".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
