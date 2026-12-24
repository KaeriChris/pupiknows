//! Benutzerkonten (Datenzugriff). Alle Funktionen laufen innerhalb von `Db::call`.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{db::DbError, token};

/// Ein Benutzerkonto ohne Passwort-Hash.
#[derive(Debug, Clone)]
pub struct User {
    /// Interne ID.
    pub id: i64,
    /// Anmeldename (klein, ASCII).
    pub username: String,
    /// Anzeigename.
    pub display_name: String,
    /// Administrator.
    pub is_admin: bool,
    /// Version des Profilbilds, falls vorhanden.
    pub avatar_version: Option<i64>,
}

/// Prüft und normalisiert einen Benutzernamen: 3 bis 32 Zeichen aus `a-z 0-9 . _ -`,
/// beginnt mit Buchstabe oder Ziffer. Großbuchstaben werden klein geschrieben.
pub fn normalize_username(raw: &str) -> Option<String> {
    let name = raw.trim().to_ascii_lowercase();
    let ok = (3..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric());
    ok.then_some(name)
}

/// Prüft einen Anzeigenamen: 1 bis 64 Zeichen, keine Steuerzeichen.
pub fn normalize_display_name(raw: &str) -> Option<String> {
    crate::text::line(raw, 1, 64)
}

/// Anzahl aller Konten.
pub fn count(c: &Connection) -> Result<i64, DbError> {
    Ok(c.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?)
}

/// Legt ein Konto an und liefert die ID.
pub fn create(
    c: &Connection,
    username: &str,
    display_name: &str,
    password_hash: &str,
    is_admin: bool,
) -> Result<i64, DbError> {
    let now = token::now();
    c.execute(
        "INSERT INTO users (id, username, display_name, password_hash, is_admin, created_at, \
         password_changed_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'users'), \
         ?1, ?2, ?3, ?4, ?5, ?5)",
        params![username, display_name, password_hash, is_admin, now],
    )?;
    Ok(c.last_insert_rowid())
}

/// Gespeichertes Passwort eines Kontos.
#[derive(Debug, Clone)]
pub struct StoredPassword {
    /// Argon2-Hash.
    pub hash: String,
    /// Steigt mit jedem neuen Passwort ([`password_version`]).
    pub version: i64,
}

/// Daten für die Anmeldung: Konto und Passwort, nur für aktive Konten.
pub fn for_login(
    c: &Connection,
    username: &str,
) -> Result<Option<(User, StoredPassword)>, DbError> {
    Ok(c.query_row(
        "SELECT id, username, display_name, is_admin, password_hash, password_changed_at \
         FROM users WHERE username = ?1 AND disabled = 0",
        [username],
        |r| {
            Ok((
                User {
                    id: r.get(0)?,
                    username: r.get(1)?,
                    display_name: r.get(2)?,
                    is_admin: r.get(3)?,
                    avatar_version: None,
                },
                StoredPassword {
                    hash: r.get(4)?,
                    version: r.get(5)?,
                },
            ))
        },
    )
    .optional()?)
}

/// ID eines aktiven Kontos nach Anmeldename.
pub fn active_id(c: &Connection, username: &str) -> Result<Option<i64>, DbError> {
    Ok(c.query_row(
        "SELECT id FROM users WHERE username = ?1 AND disabled = 0",
        [username],
        |r| r.get(0),
    )
    .optional()?)
}

/// Gespeichertes Passwort eines aktiven Kontos.
pub fn stored_password(c: &Connection, user_id: i64) -> Result<Option<StoredPassword>, DbError> {
    Ok(c.query_row(
        "SELECT password_hash, password_changed_at FROM users WHERE id = ?1 AND disabled = 0",
        [user_id],
        |r| {
            Ok(StoredPassword {
                hash: r.get(0)?,
                version: r.get(1)?,
            })
        },
    )
    .optional()?)
}

/// Stand des Passworts eines aktiven Kontos. Ist er nach der langsamen Prüfung
/// noch derselbe, gilt das geprüfte Passwort noch; ein nur neu berechneter Hash
/// ändert ihn nicht.
pub fn password_version(c: &Connection, user_id: i64) -> Result<Option<i64>, DbError> {
    Ok(stored_password(c, user_id)?.map(|p| p.version))
}

/// Setzt einen neuen Hash. `changed`: neues Passwort (nicht nur neu berechnet);
/// es gilt als selbst gewählt, sonst danach [`require_password_change`] aufrufen.
pub fn set_password_hash(
    c: &Connection,
    user_id: i64,
    hash: &str,
    changed: bool,
) -> Result<(), DbError> {
    if changed {
        c.execute(
            "UPDATE users SET password_hash = ?2, \
             password_changed_at = max(?3, password_changed_at + 1), \
             must_change_password = 0 WHERE id = ?1",
            params![user_id, hash, token::now()],
        )?;
    } else {
        c.execute(
            "UPDATE users SET password_hash = ?2 WHERE id = ?1",
            params![user_id, hash],
        )?;
    }
    Ok(())
}

/// Verlangt ein eigenes Passwort, bevor das Konto die App nutzen kann
/// (ASVS 6.4.1: vom Admin gesetzte Passwörter gelten nur für den Einstieg).
pub fn require_password_change(c: &Connection, user_id: i64) -> Result<(), DbError> {
    c.execute(
        "UPDATE users SET must_change_password = 1 WHERE id = ?1",
        [user_id],
    )?;
    Ok(())
}

/// Ein Konto in der Benutzerverwaltung.
#[derive(Debug, Clone)]
pub struct Row {
    /// Konto.
    pub user: User,
    /// Gesperrt.
    pub disabled: bool,
    /// Angelegt (formatiert).
    pub created: String,
    /// Letzte erfolgreiche Anmeldung (formatiert).
    pub last_login: Option<String>,
    /// Offene Sitzungen.
    pub sessions: i64,
}

const ROW_SQL: &str = "SELECT u.id, u.username, u.display_name, u.is_admin, u.disabled, \
    u.created_at, \
    (SELECT max(at) FROM login_attempts a WHERE a.user_id = u.id AND a.success = 1), \
    (SELECT count(*) FROM sessions s WHERE s.user_id = u.id), \
    (SELECT updated_at FROM avatars v WHERE v.user_id = u.id) \
    FROM users u";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        user: User {
            id: r.get(0)?,
            username: r.get(1)?,
            display_name: r.get(2)?,
            is_admin: r.get(3)?,
            avatar_version: r.get(8)?,
        },
        disabled: r.get(4)?,
        created: token::format_utc(r.get(5)?),
        last_login: r.get::<_, Option<i64>>(6)?.map(token::format_utc),
        sessions: r.get(7)?,
    })
}

/// Alle Konten, sortiert nach Benutzername.
pub fn list(c: &Connection) -> Result<Vec<Row>, DbError> {
    let mut stmt = c.prepare(&format!("{ROW_SQL} ORDER BY u.username"))?;
    let rows = stmt.query_map([], row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Ein Konto.
pub fn get(c: &Connection, id: i64) -> Result<Option<Row>, DbError> {
    Ok(
        c.query_row(&format!("{ROW_SQL} WHERE u.id = ?1"), [id], row)
            .optional()?,
    )
}

/// Gibt es den Benutzernamen schon?
pub fn username_taken(c: &Connection, username: &str) -> Result<bool, DbError> {
    Ok(c.query_row(
        "SELECT count(*) FROM users WHERE username = ?1",
        [username],
        |r| r.get::<_, i64>(0),
    )? > 0)
}

/// Anzahl aktiver Administratoren.
pub fn active_admins(c: &Connection) -> Result<i64, DbError> {
    Ok(c.query_row(
        "SELECT count(*) FROM users WHERE is_admin = 1 AND disabled = 0",
        [],
        |r| r.get(0),
    )?)
}

/// Setzt oder entzieht Admin-Rechte.
pub fn set_admin(c: &Connection, id: i64, admin: bool) -> Result<(), DbError> {
    c.execute(
        "UPDATE users SET is_admin = ?2 WHERE id = ?1",
        params![id, admin],
    )?;
    Ok(())
}

/// Sperrt oder entsperrt ein Konto.
pub fn set_disabled(c: &Connection, id: i64, disabled: bool) -> Result<(), DbError> {
    c.execute(
        "UPDATE users SET disabled = ?2 WHERE id = ?1",
        params![id, disabled],
    )?;
    Ok(())
}

/// Ändert den Anzeigenamen.
pub fn set_display_name(c: &Connection, id: i64, name: &str) -> Result<(), DbError> {
    c.execute(
        "UPDATE users SET display_name = ?2 WHERE id = ?1",
        params![id, name],
    )?;
    Ok(())
}

/// Löscht ein Konto samt Sitzungen, Protokoll und Profilbild.
pub fn delete(c: &Connection, id: i64) -> Result<(), DbError> {
    c.execute("DELETE FROM users WHERE id = ?1", [id])?;
    Ok(())
}

/// Ein Eintrag im Anmeldeprotokoll.
#[derive(Debug, Clone)]
pub struct Attempt {
    /// Zeitpunkt (formatiert).
    pub at: String,
    /// Client-Adresse.
    pub client_ip: String,
    /// Erfolgreich.
    pub success: bool,
}

/// Höchstzahl gespeicherter Versuche pro Konto.
const KEEP_ATTEMPTS: i64 = 100;

/// Protokolliert einen Anmeldeversuch und hält das Protokoll klein.
pub fn record_attempt(
    c: &Connection,
    user_id: i64,
    client_ip: &str,
    success: bool,
) -> Result<(), DbError> {
    c.execute(
        "INSERT INTO login_attempts (user_id, at, client_ip, success) VALUES (?1, ?2, ?3, ?4)",
        params![user_id, token::now(), client_ip, success],
    )?;
    c.execute(
        "DELETE FROM login_attempts WHERE user_id = ?1 AND id NOT IN \
         (SELECT id FROM login_attempts WHERE user_id = ?1 ORDER BY id DESC LIMIT ?2)",
        params![user_id, KEEP_ATTEMPTS],
    )?;
    Ok(())
}

/// Letzte Anmeldeversuche eines Kontos, neueste zuerst.
pub fn recent_attempts(c: &Connection, user_id: i64, limit: i64) -> Result<Vec<Attempt>, DbError> {
    let mut stmt = c.prepare(
        "SELECT at, client_ip, success FROM login_attempts WHERE user_id = ?1 \
         ORDER BY id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![user_id, limit], |r| {
        Ok(Attempt {
            at: token::format_utc(r.get(0)?),
            client_ip: r.get(1)?,
            success: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames() {
        assert_eq!(normalize_username(" Anna "), Some("anna".into()));
        assert_eq!(normalize_username("a.b_c-1"), Some("a.b_c-1".into()));
        assert_eq!(normalize_username("ab"), None);
        assert_eq!(normalize_username(".anna"), None);
        assert_eq!(normalize_username("anna maria"), None);
        assert_eq!(normalize_username("änna"), None);
        assert_eq!(normalize_username(&"a".repeat(33)), None);
    }

    #[test]
    fn display_names() {
        assert_eq!(
            normalize_display_name(" Anna Müller "),
            Some("Anna Müller".into())
        );
        assert_eq!(normalize_display_name(""), None);
        assert_eq!(normalize_display_name("a\u{7}b"), None);
        assert_eq!(normalize_display_name(&"ä".repeat(65)), None);
    }
}
