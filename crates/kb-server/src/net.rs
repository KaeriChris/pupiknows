//! Netz-Erlaubnisliste, Client-Adresse hinter Proxys und Host-Prüfung.

use std::{
    net::IpAddr,
    sync::{Arc, RwLock},
};

use axum::http::{HeaderMap, Uri, header};
use ipnet::IpNet;

/// Entscheidet anhand der Konfiguration, wer die App erreichen darf.
#[derive(Debug, Clone)]
pub struct AccessPolicy {
    allowed: Vec<IpNet>,
    proxies: Vec<IpNet>,
    hosts: Vec<String>,
    /// Adressen, die trotz erlaubtem Netz abgelehnt werden (Standard-Gateway, siehe
    /// [`default_gateways_v4`]).
    blocked: Vec<IpAddr>,
    /// Nur-HTTP-Betrieb: direkte Verbindungen nur von Proxys und Loopback.
    proxy_only: bool,
}

/// Ergebnis der Prüfung einer Anfrage.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Erlaubt; enthält die ermittelte Client-Adresse.
    Allow(IpAddr),
    /// Client-Netz nicht erlaubt.
    DenyNetwork,
    /// Anfrage über Proxy, aber Kopfzeile fehlt oder ist kaputt.
    BadForwarding,
    /// Host-Kopfzeile fehlt oder ist nicht erlaubt.
    BadHost,
}

/// Höchstzahl ausgewerteter Einträge in `X-Forwarded-For`.
const MAX_FORWARDED_HOPS: usize = 16;

impl AccessPolicy {
    /// Neue Richtlinie.
    pub fn new(
        allowed: Vec<IpNet>,
        proxies: Vec<IpNet>,
        hosts: Vec<String>,
        blocked: Vec<IpAddr>,
    ) -> Self {
        Self {
            allowed,
            proxies,
            hosts,
            blocked,
            proxy_only: false,
        }
    }

    /// Im Nur-HTTP-Betrieb dürfen nur eingetragene Proxys (und Loopback für den
    /// Healthcheck) direkt verbinden; sonst liefe Klartext durchs Heimnetz.
    pub fn proxy_only(mut self, on: bool) -> Self {
        self.proxy_only = on;
        self
    }

    fn direct_peer_ok(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        if Self::in_list(&self.proxies, peer) {
            return true;
        }
        if self.proxy_only {
            return peer.is_loopback();
        }
        self.allowed_client(peer)
    }

    fn allowed_client(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        !self.blocked.contains(&ip) && Self::in_list(&self.allowed, ip)
    }

    fn in_list(list: &[IpNet], ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        list.iter().any(|n| n.contains(&ip))
    }

    /// Kopie mit zusätzlichen Netzen und Hostnamen (aus der Einrichtung).
    pub fn with_extras(&self, networks: &[IpNet], hosts: &[String]) -> Self {
        let mut p = self.clone();
        p.allowed.extend(networks.iter().copied());
        p.hosts.extend(hosts.iter().cloned());
        p
    }

    /// Prüfung direkt nach dem TCP-Verbindungsaufbau: nur erlaubte Netze und
    /// eingetragene Proxys dürfen überhaupt eine Verbindung halten.
    pub fn accept_peer(&self, peer: IpAddr) -> bool {
        self.direct_peer_ok(peer)
    }

    /// Steht hinter dieser Gegenstelle mehr als ein Rechner (eingetragener
    /// Proxy), oder ist es der eigene (Healthcheck)?
    pub fn shared_peer(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        peer.is_loopback() || Self::in_list(&self.proxies, peer)
    }

    /// Prüfung jeder Anfrage. `peer` ist die echte TCP-Gegenstelle.
    pub fn check(&self, peer: IpAddr, uri: &Uri, headers: &HeaderMap) -> Verdict {
        if !self.direct_peer_ok(peer) {
            return Verdict::DenyNetwork;
        }
        let client = match self.client_ip(peer, headers) {
            Ok(ip) => ip,
            Err(v) => return v,
        };
        if !self.allowed_client(client) {
            return Verdict::DenyNetwork;
        }
        if !self.host_ok(uri, headers) {
            return Verdict::BadHost;
        }
        Verdict::Allow(client.to_canonical())
    }

    /// Ermittelt die Client-Adresse. `X-Forwarded-For` zählt nur, wenn die
    /// Gegenstelle ein eingetragener Proxy ist; dann wird von rechts gelesen
    /// und die erste Adresse genommen, die kein eingetragener Proxy ist.
    fn client_ip(&self, peer: IpAddr, headers: &HeaderMap) -> Result<IpAddr, Verdict> {
        if !Self::in_list(&self.proxies, peer) {
            return Ok(peer);
        }
        let mut hops: Vec<&str> = Vec::new();
        for value in headers.get_all("x-forwarded-for") {
            let s = value.to_str().map_err(|_| Verdict::BadForwarding)?;
            hops.extend(s.split(',').map(str::trim));
            if hops.len() > MAX_FORWARDED_HOPS {
                return Err(Verdict::BadForwarding);
            }
        }
        for hop in hops.iter().rev() {
            let ip: IpAddr = hop.parse().map_err(|_| Verdict::BadForwarding)?;
            if !Self::in_list(&self.proxies, ip) {
                return Ok(ip);
            }
        }
        // Proxy ohne (gültige) Angabe des Clients: lieber ablehnen als dem Proxy vertrauen.
        Err(Verdict::BadForwarding)
    }

    /// Client-Adresse fürs Protokoll: hinter einem Proxy die weitergeleitete,
    /// sonst (oder ohne brauchbare Angabe) die der Gegenstelle.
    pub fn log_address(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        self.client_ip(peer, headers).unwrap_or(peer).to_canonical()
    }

    /// Erlaubt sind `localhost`, IP-Adressen und eingetragene Hostnamen. Damit
    /// greifen DNS-Rebinding und gefälschte Host-Kopfzeilen nicht.
    fn host_ok(&self, uri: &Uri, headers: &HeaderMap) -> bool {
        let raw = match uri.authority() {
            Some(a) => a.host().to_owned(),
            None => match headers.get(header::HOST).and_then(|h| h.to_str().ok()) {
                Some(h) => strip_port(h).to_owned(),
                None => return false,
            },
        };
        let host = raw.trim_end_matches('.').to_ascii_lowercase();
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        host == "localhost" || bare.parse::<IpAddr>().is_ok() || self.hosts.contains(&host)
    }
}

/// Zur Laufzeit austauschbare Richtlinie (Änderung in der Einrichtung wirkt sofort).
#[derive(Debug, Clone)]
pub struct SharedPolicy(Arc<RwLock<AccessPolicy>>);

impl SharedPolicy {
    /// Neue geteilte Richtlinie.
    pub fn new(p: AccessPolicy) -> Self {
        Self(Arc::new(RwLock::new(p)))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, AccessPolicy> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Siehe [`AccessPolicy::accept_peer`].
    pub fn accept_peer(&self, peer: IpAddr) -> bool {
        self.read().accept_peer(peer)
    }

    /// Siehe [`AccessPolicy::shared_peer`].
    pub fn shared_peer(&self, peer: IpAddr) -> bool {
        self.read().shared_peer(peer)
    }

    /// Siehe [`AccessPolicy::check`].
    pub fn check(&self, peer: IpAddr, uri: &Uri, headers: &HeaderMap) -> Verdict {
        self.read().check(peer, uri, headers)
    }

    /// Siehe [`AccessPolicy::log_address`].
    pub fn log_address(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        self.read().log_address(peer, headers)
    }

    /// Ersetzt die Richtlinie.
    pub fn replace(&self, p: AccessPolicy) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = p;
    }
}

/// Liest die IPv4-Standard-Gateways aus `/proc/net/route`.
///
/// Hintergrund: Hinter Docker-Portweiterleitungen, die die Quelladresse nicht
/// erhalten (docker-proxy, Rootless-Docker mit Standard-Porttreiber), erscheint
/// *jeder* Client, auch aus dem Internet, mit der Gateway-Adresse des Docker-Netzes.
/// Diese liegt in einem privaten Bereich und würde sonst die Erlaubnisliste aushebeln.
pub fn default_gateways_v4(route_table: &str) -> Vec<IpAddr> {
    route_table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let (_iface, dest, gw) = (cols.next()?, cols.next()?, cols.next()?);
            if dest != "00000000" {
                return None;
            }
            // Der Kernel gibt den Wert in Netz-Byte-Reihenfolge als native u32 aus.
            let raw = u32::from_str_radix(gw, 16).ok().filter(|v| *v != 0)?;
            Some(IpAddr::V4(std::net::Ipv4Addr::from(raw.to_ne_bytes())))
        })
        .collect()
}

/// Entfernt einen Port. Ungültige Formen ergeben einen leeren Namen, der nie erlaubt ist.
fn strip_port(host: &str) -> &str {
    let port_ok = |p: &str| p.is_empty() || p.strip_prefix(':').is_some_and(is_port);
    if let Some(rest) = host.strip_prefix('[') {
        // IPv6-Literal: [::1] oder [::1]:8080
        return match rest.split_once(']') {
            Some((ip, tail)) if port_ok(tail) => ip,
            _ => "",
        };
    }
    match host.rsplit_once(':') {
        Some((h, port)) if is_port(port) && !h.contains(':') => h,
        Some(_) => "",
        None => host,
    }
}

fn is_port(p: &str) -> bool {
    !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit())
}

/// Liest die IPv6-Standard-Gateways aus `/proc/net/ipv6_route`.
pub fn default_gateways_v6(route_table: &str) -> Vec<IpAddr> {
    route_table
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            let (dest, prefix, next_hop) = (cols.first()?, cols.get(1)?, cols.get(4)?);
            if dest.bytes().any(|b| b != b'0') || *prefix != "00" {
                return None;
            }
            let raw = u128::from_str_radix(next_hop, 16)
                .ok()
                .filter(|v| *v != 0)?;
            Some(IpAddr::V6(std::net::Ipv6Addr::from(raw)))
        })
        .collect()
}

/// Gateway-Adressen, die gesperrt bleiben müssen, aber in einem Proxy-Netz liegen.
/// Sonst könnte jeder Client über eine Weiterleitung ohne Quelladresse als
/// „Proxy“ auftreten und seine Adresse per `X-Forwarded-For` selbst wählen.
pub fn gateways_in_proxy_nets(gateways: &[IpAddr], proxies: &[IpNet]) -> Vec<IpAddr> {
    gateways
        .iter()
        .copied()
        .filter(|g| proxies.iter().any(|n| n.contains(g)))
        .collect()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;
    use crate::config::DEFAULT_ALLOWED_NETWORKS;

    fn policy(proxies: &[&str], hosts: &[&str]) -> AccessPolicy {
        AccessPolicy::new(
            DEFAULT_ALLOWED_NETWORKS
                .iter()
                .map(|n| n.parse().unwrap())
                .collect(),
            proxies.iter().map(|n| n.parse().unwrap()).collect(),
            hosts.iter().map(|h| (*h).to_owned()).collect(),
            vec![ip("172.18.0.1")],
        )
    }

    fn hdrs(host: &str, xff: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        for v in xff {
            h.append("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn private_peer_allowed_public_denied() {
        let p = policy(&[], &[]);
        let u = Uri::from_static("/");
        assert_eq!(
            p.check(ip("192.168.1.5"), &u, &hdrs("192.168.1.2:8080", &[])),
            Verdict::Allow(ip("192.168.1.5"))
        );
        assert_eq!(
            p.check(ip("8.8.8.8"), &u, &hdrs("192.168.1.2", &[])),
            Verdict::DenyNetwork
        );
        assert!(!p.accept_peer(ip("8.8.8.8")));
        assert!(p.accept_peer(ip("::ffff:10.0.0.1")));
    }

    #[test]
    fn xff_ignored_without_trusted_proxy() {
        let p = policy(&[], &[]);
        let v = p.check(
            ip("8.8.8.8"),
            &Uri::from_static("/"),
            &hdrs("localhost", &["10.0.0.1"]),
        );
        assert_eq!(v, Verdict::DenyNetwork);
    }

    #[test]
    fn xff_read_from_right_behind_proxy() {
        let p = policy(&["172.20.0.2/32"], &[]);
        let u = Uri::from_static("/");
        // Client fälscht linken Eintrag, Proxy hängt die echte Adresse rechts an.
        let v = p.check(
            ip("172.20.0.2"),
            &u,
            &hdrs("localhost", &["10.0.0.9, 8.8.8.8"]),
        );
        assert_eq!(v, Verdict::DenyNetwork);
        let v = p.check(
            ip("172.20.0.2"),
            &u,
            &hdrs("localhost", &["8.8.8.8", "192.168.1.7"]),
        );
        assert_eq!(v, Verdict::Allow(ip("192.168.1.7")));
        let v = p.check(ip("172.20.0.2"), &u, &hdrs("localhost", &[]));
        assert_eq!(v, Verdict::BadForwarding);
        let v = p.check(ip("172.20.0.2"), &u, &hdrs("localhost", &["garbage"]));
        assert_eq!(v, Verdict::BadForwarding);
    }

    #[test]
    fn public_proxy_is_accepted_at_tcp_level_only() {
        let p = policy(&["203.0.113.10/32"], &[]);
        assert!(p.accept_peer(ip("203.0.113.10")));
        let v = p.check(
            ip("203.0.113.10"),
            &Uri::from_static("/"),
            &hdrs("localhost", &["10.1.1.1"]),
        );
        assert_eq!(v, Verdict::Allow(ip("10.1.1.1")));
    }

    #[test]
    fn gateway_blocked() {
        let p = policy(&[], &[]);
        assert!(!p.accept_peer(ip("172.18.0.1")));
        let v = p.check(
            ip("172.18.0.1"),
            &Uri::from_static("/"),
            &hdrs("localhost", &[]),
        );
        assert_eq!(v, Verdict::DenyNetwork);
        // Proxy-Netz, das das Gateway enthält, wird beim Start abgelehnt.
        let nets: Vec<IpNet> = vec!["172.16.0.0/12".parse().unwrap()];
        assert_eq!(
            gateways_in_proxy_nets(&[ip("172.18.0.1")], &nets),
            vec![ip("172.18.0.1")]
        );
        let nets: Vec<IpNet> = vec!["172.20.0.2/32".parse().unwrap()];
        assert!(gateways_in_proxy_nets(&[ip("172.18.0.1")], &nets).is_empty());
    }

    #[test]
    fn parses_proc_net_ipv6_route() {
        let table = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 \
                     fd000000000000000000000000000001 00000400 00000001 00000000 00000003 eth0\n\
                     fd000000000000000000000000000000 40 00000000000000000000000000000000 00 \
                     00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth0\n";
        assert_eq!(default_gateways_v6(table), vec![ip("fd00::1")]);
    }

    #[test]
    fn proxy_only_mode() {
        let p = policy(&["172.20.0.2/32"], &[]).proxy_only(true);
        assert!(p.accept_peer(ip("172.20.0.2")));
        assert!(p.accept_peer(ip("127.0.0.1")));
        assert!(!p.accept_peer(ip("192.168.1.5")));
        let v = p.check(
            ip("192.168.1.5"),
            &Uri::from_static("/"),
            &hdrs("localhost", &[]),
        );
        assert_eq!(v, Verdict::DenyNetwork);
        let v = p.check(
            ip("172.20.0.2"),
            &Uri::from_static("/"),
            &hdrs("localhost", &["192.168.1.5"]),
        );
        assert_eq!(v, Verdict::Allow(ip("192.168.1.5")));
    }

    #[test]
    fn denied_clients_behind_a_proxy_are_named() {
        let p = policy(&["172.20.0.2/32"], &[]);
        let address = |peer, xff: &[&str]| p.log_address(ip(peer), &hdrs("localhost", xff));
        assert_eq!(address("172.20.0.2", &["203.0.113.9"]), ip("203.0.113.9"));
        // Nur eingetragenen Proxys wird geglaubt.
        assert_eq!(address("192.168.1.5", &["203.0.113.9"]), ip("192.168.1.5"));
        assert_eq!(address("172.20.0.2", &["quatsch"]), ip("172.20.0.2"));
        assert_eq!(address("172.20.0.2", &[]), ip("172.20.0.2"));
    }

    #[test]
    fn parses_proc_net_route() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     eth0\t00000000\t010012AC\t0003\t0\t0\t0\t00000000\n\
                     eth0\t000012AC\t00000000\t0001\t0\t0\t0\t0000FFFF\n";
        assert_eq!(default_gateways_v4(table), vec![ip("172.18.0.1")]);
        assert!(default_gateways_v4("").is_empty());
    }

    #[test]
    fn host_header_checked() {
        let p = policy(&[], &["kb.home.arpa"]);
        let u = Uri::from_static("/");
        let peer = ip("10.0.0.1");
        for ok in [
            "localhost",
            "LOCALHOST:8080",
            "10.0.0.2",
            "[::1]:8443",
            "kb.home.arpa",
            "KB.home.arpa.:443",
        ] {
            assert_eq!(
                p.check(peer, &u, &hdrs(ok, &[])),
                Verdict::Allow(peer),
                "{ok}"
            );
        }
        for bad in [
            "evil.example",
            "kb.home.arpa.evil.example",
            "localhost.evil",
            "[::1]evil",
            "[::1]:80x",
            "localhost:",
            "a:b:80",
        ] {
            assert_eq!(
                p.check(peer, &u, &hdrs(bad, &[])),
                Verdict::BadHost,
                "{bad}"
            );
        }
        assert_eq!(p.check(peer, &u, &HeaderMap::new()), Verdict::BadHost);
    }
}
