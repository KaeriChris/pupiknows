//! Bekannte Geräte: Browser, in denen sich ein Konto schon einmal angemeldet hat.
//!
//! Fehlversuche bremsen auch das Konto, sonst ließe sich ein Passwort von vielen
//! Adressen aus raten. Damit niemand so die rechtmäßige Person aussperrt, zählt die
//! Bremse in einem bekannten Gerät nur dessen eigene Versuche („Device Cookies“
//! laut OWASP). Das Cookie ersetzt nichts: Ohne Passwort kommt damit niemand rein.
//!
//! Ein Browser kann mehreren Konten bekannt sein. Bei jeder Anmeldung bekommt er
//! ein neues Token, in der DB steht nur dessen SHA-256.

use axum::http::{HeaderMap, HeaderValue};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{db::DbError, session, token};

/// Name des Cookies.
const COOKIE: &str = "__Host-kb_device";
/// So lange nach der letzten Anmeldung bleibt ein Gerät bekannt (Sekunden).
const LIFETIME: i64 = 180 * 24 * 60 * 60;
/// Höchstzahl bekannter Geräte je Konto; das älteste fällt weg.
const MAX_PER_USER: i64 = 20;

/// Hash des Tokens aus dem Cookie, falls eines dabei ist.
pub fn from_cookie(headers: &HeaderMap) -> Option<[u8; 32]> {
    let raw = token::unhex32(&session::cookie_value(headers, COOKIE)?)?;
    Some(token::sha256(&raw))
}

/// Nummer für die Bremse, falls sich `username` in diesem Browser schon einmal
/// angemeldet hat. Sie überlebt den Wechsel des Tokens: Sonst könnte jemand, der
/// sich im selben Browser mit dem eigenen Konto anmeldet, die Bremse eines anderen
/// Kontos immer wieder zurücksetzen.
pub fn find(c: &Connection, device: &[u8; 32], username: &str) -> Result<Option<i64>, DbError> {
    Ok(c.query_row(
        "SELECT d.id FROM login_devices d JOIN users u ON u.id = d.user_id \
         WHERE d.token_hash = ?1 AND u.username = ?2 AND d.last_used > ?3",
        params![device.as_slice(), username, token::now() - LIFETIME],
        |r| r.get(0),
    )
    .optional()?)
}

/// Merkt sich den Browser nach einer Anmeldung und liefert das neue Token für
/// [`cookie`]. `old` ist das bisherige; andere Konten ziehen mit um.
pub fn remember(c: &Connection, user: i64, old: Option<&[u8; 32]>) -> Result<String, DbError> {
    let raw = token::random32().map_err(|e| DbError::Io(std::io::Error::other(e)))?;
    let hash = token::sha256(&raw);
    let now = token::now();
    if let Some(old) = old {
        c.execute(
            "UPDATE login_devices SET token_hash = ?2 WHERE token_hash = ?1",
            params![old.as_slice(), hash.as_slice()],
        )?;
    }
    c.execute(
        "INSERT INTO login_devices (token_hash, user_id, last_used) VALUES (?1, ?2, ?3) \
         ON CONFLICT (token_hash, user_id) DO UPDATE SET last_used = excluded.last_used",
        params![hash.as_slice(), user, now],
    )?;
    c.execute(
        "DELETE FROM login_devices WHERE last_used <= ?1",
        [now - LIFETIME],
    )?;
    c.execute(
        "DELETE FROM login_devices WHERE user_id = ?1 AND token_hash NOT IN \
         (SELECT token_hash FROM login_devices WHERE user_id = ?1 \
          ORDER BY last_used DESC, token_hash = ?2 DESC LIMIT ?3)",
        params![user, hash.as_slice(), MAX_PER_USER],
    )?;
    Ok(token::hex(&raw))
}

/// Vergisst die Geräte eines Kontos, außer `keep`. Nach einem Passwortwechsel:
/// Vielleicht kannte jemand das alte.
pub fn forget(c: &Connection, user: i64, keep: Option<&[u8; 32]>) -> Result<(), DbError> {
    let keep: &[u8] = keep.map_or(&[], |k| k.as_slice());
    c.execute(
        "DELETE FROM login_devices WHERE user_id = ?1 AND token_hash != ?2",
        params![user, keep],
    )?;
    Ok(())
}

/// `Set-Cookie` für ein Token aus [`remember`].
pub fn cookie(token: &str) -> Option<HeaderValue> {
    session::set_cookie(COOKIE, token, LIFETIME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, keys::MasterKey, users};

    fn hash(tok: &str) -> [u8; 32] {
        token::sha256(&token::unhex32(tok).unwrap())
    }

    #[tokio::test]
    async fn a_browser_is_known_per_account() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[6; 32])).unwrap();
        db.call(|c| {
            let mk = |n: &str| users::create(c, n, n, "$argon2id$dummy-hash-xx", false);
            let (anna, ben) = (mk("anna")?, mk("ben")?);
            let first = hash(&remember(c, anna, None)?);
            let number = find(c, &first, "anna")?;
            assert!(number.is_some());
            assert_eq!(find(c, &first, "ben")?, None);
            assert_eq!(find(c, &[0; 32], "anna")?, None);
            // Zweites Konto im selben Browser: neues Token, beide bekannt. Annas
            // Nummer bleibt, ihre Bremse beginnt also nicht von vorn.
            let second = hash(&remember(c, ben, Some(&first))?);
            assert_eq!(find(c, &second, "anna")?, number);
            assert!(find(c, &second, "ben")?.is_some_and(|n| Some(n) != number));
            assert_eq!(find(c, &first, "anna")?, None);
            // Ein unbekanntes altes Token schadet nicht.
            remember(c, ben, Some(&[9; 32]))?;
            // Zu alt.
            c.execute(
                "UPDATE login_devices SET last_used = last_used - ?1",
                [LIFETIME],
            )?;
            assert_eq!(find(c, &second, "anna")?, None);
            // Das eben benutzte bleibt immer dabei.
            let mut last = second;
            for _ in 0..MAX_PER_USER + 5 {
                last = hash(&remember(c, anna, None)?);
            }
            assert!(find(c, &last, "anna")?.is_some());
            let n: i64 = c.query_row("SELECT count(*) FROM login_devices", [], |r| r.get(0))?;
            assert_eq!(n, MAX_PER_USER);
            // Neues Passwort: nur der eigene Browser bleibt bekannt.
            let other = hash(&remember(c, anna, None)?);
            forget(c, anna, Some(&last))?;
            assert!(find(c, &last, "anna")?.is_some());
            assert_eq!(find(c, &other, "anna")?, None);
            forget(c, anna, None)?;
            assert_eq!(find(c, &last, "anna")?, None);
            remember(c, anna, None)?;
            users::delete(c, anna)?;
            let n: i64 = c.query_row("SELECT count(*) FROM login_devices", [], |r| r.get(0))?;
            assert_eq!(n, 0);
            Ok(())
        })
        .await
        .unwrap();
    }
}
