//! Serverseitige Sitzungen (ASVS 7 und 3.3).
//!
//! - 256-Bit-Token aus dem CSPRNG, in der DB nur als SHA-256 gespeichert.
//! - Cookie `__Host-kb_session`: Secure, HttpOnly, SameSite=Lax, Path=/.
//! - Inaktivitäts- und absolute Laufzeit, serverseitiges Abmelden.
//! - Pro Sitzung ein eigenes CSRF-Token (Synchronizer-Token-Muster).

use axum::http::{HeaderMap, HeaderValue, header};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{db::DbError, token, users::User};

/// Name des Sitzungs-Cookies. Das Präfix `__Host-` erzwingt Secure, Path=/ und
/// verbietet Domain (ASVS 3.3.3).
pub const COOKIE: &str = "__Host-kb_session";

/// Laufzeiten einer Sitzung in Sekunden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetime {
    /// Ablauf nach Inaktivität.
    pub idle: i64,
    /// Ablauf nach Anmeldung, unabhängig von Aktivität.
    pub absolute: i64,
}

/// Wie oft `last_seen` höchstens geschrieben wird (spart Schreibzugriffe).
const TOUCH_INTERVAL: i64 = 60;
/// Höchstzahl gleichzeitiger Sitzungen pro Konto; die älteste fliegt raus.
const MAX_PER_USER: i64 = 20;

/// Angemeldeter Benutzer der aktuellen Anfrage.
#[derive(Debug, Clone)]
pub struct Current {
    /// Konto.
    pub user: User,
    /// CSRF-Token für Formulare (Hex).
    pub csrf: String,
    /// Hash des Sitzungs-Tokens (identifiziert die Sitzung).
    pub token_hash: [u8; 32],
    /// Ein Admin hat das Passwort gesetzt; erst ein eigenes gibt die App frei.
    pub must_change_password: bool,
    /// Letzte Eingabe des Passworts in dieser Sitzung (Unix-Sekunden).
    pub confirmed_at: i64,
}

impl Current {
    /// Prüft ein mitgesendetes CSRF-Token in konstanter Zeit.
    pub fn csrf_ok(&self, sent: &str) -> bool {
        token::ct_eq(self.csrf.as_bytes(), sent.as_bytes())
    }

    /// Wurde das Passwort in den letzten `secs` Sekunden eingegeben?
    pub fn confirmed_within(&self, secs: i64) -> bool {
        // Auch nicht in der Zukunft, falls jemand die Uhr zurückstellt.
        (0..secs).contains(&(token::now() - self.confirmed_at))
    }
}

/// Eine Sitzung in der Übersicht.
#[derive(Debug, Clone)]
pub struct Info {
    /// Öffentliche Kennung (nicht das Token).
    pub id: String,
    /// Angemeldet seit (formatiert).
    pub created: String,
    /// Zuletzt aktiv (formatiert).
    pub last_seen: String,
    /// Client-Adresse bei der Anmeldung.
    pub client_ip: String,
    /// Gekürzter User-Agent.
    pub user_agent: String,
    /// Die Sitzung dieser Anfrage.
    pub current: bool,
}

/// Aus dem CSRF-Token, denn das bleibt, wenn die Sitzung ein neues Token bekommt.
fn public_id(csrf: &[u8]) -> String {
    let mut input = b"kb-session-id/".to_vec();
    input.extend_from_slice(csrf);
    let h = token::sha256(&input);
    token::hex(h.get(..12).unwrap_or(&h))
}

/// Kürzt den User-Agent auf 200 Zeichen ohne Steuerzeichen.
pub fn clean_user_agent(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

/// Legt eine Sitzung an und liefert das Token (Hex) für das Cookie.
pub fn create(
    c: &Connection,
    user_id: i64,
    client_ip: &str,
    user_agent: &str,
) -> Result<String, DbError> {
    let raw = token::random32().map_err(|e| DbError::Io(std::io::Error::other(e)))?;
    let csrf = token::random32().map_err(|e| DbError::Io(std::io::Error::other(e)))?;
    let hash = token::sha256(&raw);
    let now = token::now();
    c.execute(
        "INSERT INTO sessions (token_hash, user_id, csrf_token, created_at, last_seen, \
         client_ip, user_agent, confirmed_at) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?4)",
        params![
            hash.as_slice(),
            user_id,
            csrf.as_slice(),
            now,
            client_ip,
            user_agent
        ],
    )?;
    c.execute(
        "DELETE FROM sessions WHERE user_id = ?1 AND token_hash NOT IN \
         (SELECT token_hash FROM sessions WHERE user_id = ?1 \
          ORDER BY created_at DESC LIMIT ?2)",
        params![user_id, MAX_PER_USER],
    )?;
    Ok(token::hex(&raw))
}

/// Vermerkt, dass gerade das Passwort eingegeben wurde. Die Sitzung bekommt dabei
/// ein neues Token (ASVS 7.2.4); das CSRF-Token bleibt, damit andere offene Seiten
/// weiter funktionieren. `None`, wenn es die Sitzung nicht mehr gibt.
pub fn confirm(c: &Connection, token_hash: &[u8; 32]) -> Result<Option<String>, DbError> {
    let raw = token::random32().map_err(|e| DbError::Io(std::io::Error::other(e)))?;
    let n = c.execute(
        "UPDATE sessions SET token_hash = ?2, confirmed_at = ?3 WHERE token_hash = ?1",
        params![
            token_hash.as_slice(),
            token::sha256(&raw).as_slice(),
            token::now()
        ],
    )?;
    Ok((n == 1).then(|| token::hex(&raw)))
}

/// Wer eine Anfrage ausgelöst hat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Eine Person: Das verschiebt den Ablauf nach Inaktivität.
    Person,
    /// Die offene Seite von selbst; zählt nicht als Aktivität.
    Page,
}

/// Sucht die Sitzung zu einem Cookie-Wert. Abgelaufene Sitzungen werden gelöscht.
pub fn lookup(
    c: &Connection,
    cookie: &str,
    life: Lifetime,
    origin: Origin,
) -> Result<Option<Current>, DbError> {
    let Some(raw) = token::unhex32(cookie) else {
        return Ok(None);
    };
    let hash = token::sha256(&raw);
    let row = c
        .query_row(
            "SELECT s.created_at, s.last_seen, s.csrf_token, u.id, u.username, \
             u.display_name, u.is_admin, v.updated_at, u.must_change_password, \
             s.confirmed_at FROM sessions s \
             JOIN users u ON u.id = s.user_id LEFT JOIN avatars v ON v.user_id = u.id \
             WHERE s.token_hash = ?1 AND u.disabled = 0",
            [hash.as_slice()],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    User {
                        id: r.get(3)?,
                        username: r.get(4)?,
                        display_name: r.get(5)?,
                        is_admin: r.get(6)?,
                        avatar_version: r.get(7)?,
                    },
                    r.get::<_, bool>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            },
        )
        .optional()?;
    let Some((created, last_seen, csrf, user, must_change_password, confirmed_at)) = row else {
        return Ok(None);
    };
    let now = token::now();
    if now - created > life.absolute || now - last_seen > life.idle {
        delete(c, &hash)?;
        return Ok(None);
    }
    if origin == Origin::Person && now - last_seen > TOUCH_INTERVAL {
        c.execute(
            "UPDATE sessions SET last_seen = ?2 WHERE token_hash = ?1",
            params![hash.as_slice(), now],
        )?;
    }
    Ok(Some(Current {
        user,
        csrf: token::hex(&csrf),
        token_hash: hash,
        must_change_password,
        confirmed_at,
    }))
}

/// Gilt die Sitzung noch, mit freigeschaltetem Konto? Ändert nichts; für
/// Antworten, die länger offen bleiben als die Prüfung am Anfang.
pub fn still_valid(c: &Connection, token_hash: &[u8; 32], life: Lifetime) -> Result<bool, DbError> {
    let now = token::now();
    Ok(c.query_row(
        "SELECT EXISTS (SELECT 1 FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.token_hash = ?1 AND s.created_at >= ?2 AND s.last_seen >= ?3 \
         AND u.disabled = 0 AND u.must_change_password = 0)",
        params![token_hash.as_slice(), now - life.absolute, now - life.idle],
        |r| r.get(0),
    )?)
}

/// Beendet eine Sitzung.
pub fn delete(c: &Connection, token_hash: &[u8; 32]) -> Result<(), DbError> {
    c.execute(
        "DELETE FROM sessions WHERE token_hash = ?1",
        [token_hash.as_slice()],
    )?;
    Ok(())
}

/// Beendet alle Sitzungen eines Kontos außer optional einer.
pub fn delete_others(
    c: &Connection,
    user_id: i64,
    keep: Option<&[u8; 32]>,
) -> Result<usize, DbError> {
    let keep: &[u8] = keep.map_or(&[], |k| k.as_slice());
    Ok(c.execute(
        "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
        params![user_id, keep],
    )?)
}

/// Beendet eine Sitzung des Kontos anhand ihrer öffentlichen Kennung.
pub fn delete_by_public_id(c: &Connection, user_id: i64, id: &str) -> Result<bool, DbError> {
    let mut stmt = c.prepare("SELECT csrf_token FROM sessions WHERE user_id = ?1")?;
    let tokens = stmt
        .query_map([user_id], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for csrf in tokens {
        if token::ct_eq(public_id(&csrf).as_bytes(), id.as_bytes()) {
            c.execute(
                "DELETE FROM sessions WHERE user_id = ?1 AND csrf_token = ?2",
                params![user_id, csrf],
            )?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Sitzungen eines Kontos, neueste zuerst.
pub fn list(
    c: &Connection,
    user_id: i64,
    current: &[u8; 32],
    life: Lifetime,
) -> Result<Vec<Info>, DbError> {
    purge_expired(c, life)?;
    let mut stmt = c.prepare(
        "SELECT token_hash, created_at, last_seen, client_ip, user_agent, csrf_token FROM sessions \
         WHERE user_id = ?1 ORDER BY last_seen DESC",
    )?;
    let rows = stmt.query_map([user_id], |r| {
        let h: Vec<u8> = r.get(0)?;
        Ok(Info {
            id: public_id(&r.get::<_, Vec<u8>>(5)?),
            current: h.as_slice() == current.as_slice(),
            created: token::format_utc(r.get(1)?),
            last_seen: token::format_utc(r.get(2)?),
            client_ip: r.get(3)?,
            user_agent: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Löscht abgelaufene Sitzungen.
pub fn purge_expired(c: &Connection, life: Lifetime) -> Result<usize, DbError> {
    let now = token::now();
    Ok(c.execute(
        "DELETE FROM sessions WHERE created_at < ?1 OR last_seen < ?2",
        params![now - life.absolute, now - life.idle],
    )?)
}

/// Liest das Sitzungs-Cookie aus den Kopfzeilen.
pub fn read_cookie(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, COOKIE)
}

/// Liest ein Cookie per Name (erstes Vorkommen).
pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim().to_owned())
}

/// `Set-Cookie` für ein sicheres Host-Cookie.
pub fn set_cookie(name: &str, value: &str, max_age: i64) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{name}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}"
    ))
    .ok()
}

/// `Set-Cookie`, das ein Cookie sofort löscht.
pub fn clear_cookie(name: &str) -> Option<HeaderValue> {
    set_cookie(name, "", 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, keys::MasterKey, users};

    pub(crate) fn test_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let key = MasterKey::from_derived(&[7u8; 32]);
        let db = Db::open(dir.path(), &key).unwrap();
        (dir, db)
    }

    const LIFE: Lifetime = Lifetime {
        idle: 3600,
        absolute: 86400,
    };

    #[tokio::test]
    async fn create_lookup_expire_delete() {
        let (_d, db) = test_db();
        db.call(|c| {
            let uid = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", true)?;
            let tok = create(c, uid, "192.168.1.5", "Firefox")?;
            let cur = lookup(c, &tok, LIFE, Origin::Person)?.unwrap();
            assert_eq!(cur.user.username, "anna");
            assert!(cur.user.is_admin);
            assert!(cur.csrf_ok(&cur.csrf.clone()));
            assert!(!cur.csrf_ok("falsch"));
            // Token wird nicht im Klartext gespeichert.
            let n: i64 = c.query_row(
                "SELECT count(*) FROM sessions WHERE token_hash = ?1",
                [token::unhex32(&tok).unwrap().as_slice()],
                |r| r.get(0),
            )?;
            assert_eq!(n, 0);
            // Inaktivität: last_seen in die Vergangenheit setzen.
            c.execute("UPDATE sessions SET last_seen = last_seen - 7200", [])?;
            assert!(lookup(c, &tok, LIFE, Origin::Person)?.is_none());
            assert_eq!(
                c.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))?,
                0
            );
            // Absolute Laufzeit.
            let tok = create(c, uid, "192.168.1.5", "Firefox")?;
            c.execute("UPDATE sessions SET created_at = created_at - 90000", [])?;
            assert!(lookup(c, &tok, LIFE, Origin::Person)?.is_none());
            // Gesperrtes Konto.
            let tok = create(c, uid, "192.168.1.5", "Firefox")?;
            c.execute("UPDATE users SET disabled = 1", [])?;
            assert!(lookup(c, &tok, LIFE, Origin::Person)?.is_none());
            c.execute("UPDATE users SET disabled = 0", [])?;
            // Abmelden.
            let cur = lookup(c, &tok, LIFE, Origin::Person)?.unwrap();
            delete(c, &cur.token_hash)?;
            assert!(lookup(c, &tok, LIFE, Origin::Person)?.is_none());
            // Kaputte Werte.
            assert!(lookup(c, "abc", LIFE, Origin::Person)?.is_none());
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Was eine offene Seite von selbst holt, verlängert die Sitzung nicht.
    #[tokio::test]
    async fn open_pages_do_not_keep_a_session_alive() {
        let (_d, db) = test_db();
        db.call(|c| {
            let uid = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
            let tok = create(c, uid, "10.0.0.1", "A")?;
            let hash = token::sha256(&token::unhex32(&tok).unwrap());
            let back = |c: &Connection, s: i64| {
                c.execute("UPDATE sessions SET last_seen = last_seen - ?1", [s])
            };
            back(c, LIFE.idle - 100)?;
            assert!(lookup(c, &tok, LIFE, Origin::Page)?.is_some());
            assert!(still_valid(c, &hash, LIFE)?);
            back(c, 200)?;
            assert!(!still_valid(c, &hash, LIFE)?);
            assert!(lookup(c, &tok, LIFE, Origin::Page)?.is_none());

            let tok = create(c, uid, "10.0.0.1", "A")?;
            let hash = token::sha256(&token::unhex32(&tok).unwrap());
            back(c, LIFE.idle - 100)?;
            assert!(lookup(c, &tok, LIFE, Origin::Person)?.is_some());
            back(c, 200)?;
            assert!(still_valid(c, &hash, LIFE)?);
            c.execute("UPDATE users SET must_change_password = 1", [])?;
            assert!(!still_valid(c, &hash, LIFE)?);
            c.execute(
                "UPDATE users SET must_change_password = 0, disabled = 1",
                [],
            )?;
            assert!(!still_valid(c, &hash, LIFE)?);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn password_from_admin_must_change() {
        let (_d, db) = test_db();
        db.call(|c| {
            let uid = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
            let tok = create(c, uid, "10.0.0.1", "A")?;
            let forced =
                |c: &Connection| Ok::<_, DbError>(lookup(c, &tok, LIFE, Origin::Person)?.unwrap());
            assert!(!forced(c)?.must_change_password);
            users::require_password_change(c, uid)?;
            assert!(forced(c)?.must_change_password);
            // Neu berechneter Hash desselben Passworts ändert daran nichts.
            let version = users::password_version(c, uid)?.unwrap();
            users::set_password_hash(c, uid, "$argon2id$dummy-hash-yy", false)?;
            assert!(forced(c)?.must_change_password);
            assert_eq!(users::password_version(c, uid)?, Some(version));
            users::set_password_hash(c, uid, "$argon2id$dummy-hash-zz", true)?;
            assert!(!forced(c)?.must_change_password);
            // Steigt auch bei zwei Wechseln in derselben Sekunde.
            assert!(users::password_version(c, uid)?.unwrap() > version);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn list_and_end_others() {
        let (_d, db) = test_db();
        db.call(|c| {
            let uid = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
            let a = create(c, uid, "10.0.0.1", "A")?;
            let b = create(c, uid, "10.0.0.2", "B")?;
            let cur = lookup(c, &a, LIFE, Origin::Person)?.unwrap();
            let all = list(c, uid, &cur.token_hash, LIFE)?;
            assert_eq!(all.len(), 2);
            assert_eq!(all.iter().filter(|s| s.current).count(), 1);
            let other = all.iter().find(|s| !s.current).unwrap();
            // Die Kennung gilt auch, wenn die Sitzung inzwischen ein neues Token hat.
            let old = lookup(c, &b, LIFE, Origin::Person)?.unwrap().token_hash;
            let b = confirm(c, &old)?.unwrap();
            assert!(!delete_by_public_id(c, uid + 1, &other.id)?);
            assert!(delete_by_public_id(c, uid, &other.id)?);
            assert!(!delete_by_public_id(c, uid, &other.id)?);
            assert!(lookup(c, &b, LIFE, Origin::Person)?.is_none());
            let _c = create(c, uid, "10.0.0.3", "C")?;
            assert_eq!(delete_others(c, uid, Some(&cur.token_hash))?, 1);
            assert!(lookup(c, &a, LIFE, Origin::Person)?.is_some());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn cookies() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; __Host-kb_session=abc ; b=2"),
        );
        assert_eq!(read_cookie(&h).as_deref(), Some("abc"));
        let v = set_cookie(COOKIE, "x", 60).unwrap();
        let v = v.to_str().unwrap();
        assert!(v.contains("Secure") && v.contains("HttpOnly") && v.contains("SameSite=Lax"));
        assert!(v.contains("Path=/") && !v.contains("Domain"));
    }
}
