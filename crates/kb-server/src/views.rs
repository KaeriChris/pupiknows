//! Gespeicherte Ansichten der Suche. Jede gehört genau einem Konto; alle
//! Funktionen greifen nur auf die des angegebenen Kontos zu.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{db::DbError, token};

/// Höchstzahl Ansichten je Konto.
pub const MAX_VIEWS: i64 = 50;
/// Längster Name in Zeichen.
pub const MAX_NAME: usize = 64;

/// Eine Ansicht.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// ID.
    pub id: i64,
    /// Name.
    pub name: String,
}

/// Ansichten eines Kontos, nach Name.
pub fn list(c: &Connection, user: i64) -> Result<Vec<View>, DbError> {
    let mut stmt =
        c.prepare("SELECT id, name FROM search_views WHERE user_id = ?1 ORDER BY name, id")?;
    let rows = stmt.query_map([user], |r| {
        Ok(View {
            id: r.get(0)?,
            name: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Suche einer Ansicht (`q=…&art=…`), wenn sie dem Konto gehört.
pub fn get(c: &Connection, user: i64, id: i64) -> Result<Option<String>, DbError> {
    Ok(c.query_row(
        "SELECT query FROM search_views WHERE id = ?1 AND user_id = ?2",
        [id, user],
        |r| r.get(0),
    )
    .optional()?)
}

/// Speichert eine Ansicht; eine mit demselben Namen wird ersetzt. `false`,
/// wenn das Konto schon [`MAX_VIEWS`] andere hat.
pub fn save(c: &mut Connection, user: i64, name: &str, query: &str) -> Result<bool, DbError> {
    let tx = c.transaction()?;
    let others: i64 = tx.query_row(
        "SELECT count(*) FROM search_views WHERE user_id = ?1 AND name <> ?2",
        params![user, name],
        |r| r.get(0),
    )?;
    if others >= MAX_VIEWS {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO search_views (id, user_id, name, query, created_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'search_views'), \
         ?1, ?2, ?3, ?4) \
         ON CONFLICT (user_id, name) DO UPDATE SET name = excluded.name, query = excluded.query",
        params![user, name, query, token::now()],
    )?;
    tx.commit()?;
    Ok(true)
}

/// Löscht eine Ansicht. `false`, wenn das Konto keine solche hat.
pub fn delete(c: &Connection, user: i64, id: i64) -> Result<bool, DbError> {
    Ok(c.execute(
        "DELETE FROM search_views WHERE id = ?1 AND user_id = ?2",
        [id, user],
    )? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, keys::MasterKey, users};

    #[tokio::test]
    async fn each_account_has_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[6; 32])).unwrap();
        db.call(|c| {
            let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
            let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
            assert!(save(c, anna, "Strom", "q=strom")?);
            assert!(save(c, bob, "Strom", "q=anders")?);
            assert!(save(c, anna, "STROM", "q=neu")?);
            let own = list(c, anna)?;
            assert_eq!(own.len(), 1, "gleicher Name ersetzt");
            assert_eq!(own[0].name, "STROM");
            assert_eq!(get(c, anna, own[0].id)?.as_deref(), Some("q=neu"));
            assert_eq!(get(c, bob, own[0].id)?, None, "fremde nicht lesbar");
            assert!(!delete(c, bob, own[0].id)?, "fremde nicht löschbar");
            for i in 1..MAX_VIEWS {
                assert!(save(c, anna, &format!("n{i}"), "q=x")?);
            }
            assert!(!save(c, anna, "eine zu viel", "q=x")?);
            assert!(save(c, anna, "strom", "q=geht")?, "ersetzen geht immer");
            assert!(delete(c, anna, own[0].id)?);
            users::delete(c, anna)?;
            assert!(list(c, anna)?.is_empty());
            assert_eq!(list(c, bob)?.len(), 1);
            Ok(())
        })
        .await
        .unwrap();
    }
}
