//! Gespeicherte Bilder: Profilbilder und Logo. Datenzugriff in `Db::call`.
//!
//! Gespeichert werden nur PNGs, die der Hilfsprozess neu kodiert hat. Sie liegen in
//! der verschlüsselten DB; die Version (Zeitstempel) dient als Cache-Schlüssel.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{db::DbError, token};

/// Neuer Zeitstempel, der sich garantiert vom alten unterscheidet.
fn next_version(old: Option<i64>) -> i64 {
    let now = token::now();
    match old {
        Some(o) if o >= now => o + 1,
        _ => now,
    }
}

/// Profilbild und Version.
pub fn avatar(c: &Connection, user_id: i64) -> Result<Option<(Vec<u8>, i64)>, DbError> {
    Ok(c.query_row(
        "SELECT png, updated_at FROM avatars WHERE user_id = ?1",
        [user_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?)
}

/// Setzt das Profilbild.
pub fn set_avatar(c: &Connection, user_id: i64, png: &[u8]) -> Result<i64, DbError> {
    let old = c
        .query_row(
            "SELECT updated_at FROM avatars WHERE user_id = ?1",
            [user_id],
            |r| r.get(0),
        )
        .optional()?;
    let v = next_version(old);
    c.execute(
        "INSERT INTO avatars (user_id, png, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT (user_id) DO UPDATE SET png = excluded.png, updated_at = excluded.updated_at",
        params![user_id, png, v],
    )?;
    Ok(v)
}

/// Entfernt das Profilbild.
pub fn delete_avatar(c: &Connection, user_id: i64) -> Result<(), DbError> {
    c.execute("DELETE FROM avatars WHERE user_id = ?1", [user_id])?;
    Ok(())
}

/// Logo und Version.
pub fn logo(c: &Connection) -> Result<Option<(Vec<u8>, i64)>, DbError> {
    Ok(c.query_row(
        "SELECT png, updated_at FROM app_images WHERE name = 'logo'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?)
}

/// Nur die Version des Logos.
pub fn logo_version(c: &Connection) -> Result<Option<i64>, DbError> {
    Ok(c.query_row(
        "SELECT updated_at FROM app_images WHERE name = 'logo'",
        [],
        |r| r.get(0),
    )
    .optional()?)
}

/// Setzt das Logo.
pub fn set_logo(c: &Connection, png: &[u8]) -> Result<i64, DbError> {
    let v = next_version(logo_version(c)?);
    c.execute(
        "INSERT INTO app_images (name, png, updated_at) VALUES ('logo', ?1, ?2) \
         ON CONFLICT (name) DO UPDATE SET png = excluded.png, updated_at = excluded.updated_at",
        params![png, v],
    )?;
    Ok(v)
}

/// Entfernt das Logo (Standard-Logo erscheint wieder).
pub fn delete_logo(c: &Connection) -> Result<(), DbError> {
    c.execute("DELETE FROM app_images WHERE name = 'logo'", [])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, keys::MasterKey, users};

    #[tokio::test]
    async fn store_and_replace() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[5; 32])).unwrap();
        db.call(|c| {
            let uid = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
            assert!(avatar(c, uid)?.is_none());
            let v1 = set_avatar(c, uid, b"\x89PNG-eins")?;
            let v2 = set_avatar(c, uid, b"\x89PNG-zwei")?;
            assert!(v2 > v1);
            assert_eq!(avatar(c, uid)?.unwrap().0, b"\x89PNG-zwei");
            c.execute("DELETE FROM users WHERE id = ?1", [uid])?;
            assert!(avatar(c, uid)?.is_none());
            let l = set_logo(c, b"\x89PNG-logo")?;
            assert_eq!(logo_version(c)?, Some(l));
            delete_logo(c)?;
            assert!(logo(c)?.is_none());
            Ok(())
        })
        .await
        .unwrap();
    }
}
