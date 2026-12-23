//! Kontingent je Konto (ASVS 5.2.4), damit niemand allein den Speicher füllt.
//!
//! Gezählt wird, was ein Konto angelegt hat, in allen Bereichen: Dateien mit
//! ihrer Größe, dazu jede gespeicherte Fassung einer Notiz. Gleiche Dateien
//! zählen bei jedem Eintrag voll, obwohl sie nur einmal auf der Platte liegen:
//! Sonst verriete der Verbrauch, ob eine Datei anderswo schon vorhanden ist.
//! Bereiche, in denen das Konto nicht mehr schreiben darf, zählen nicht mit:
//! Dort könnte es nichts löschen und käme nie wieder unter die Grenze.

use rusqlite::Connection;

use crate::{db::DbError, spaces::WRITABLE_IDS_SQL};

const GIB: u64 = 1024 * 1024 * 1024;

/// Grenzen, gleich für alle Konten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    /// Höchstens so viele Byte.
    pub bytes: u64,
    /// Höchstens so viele Einträge (Dateien und Notizen).
    pub entries: u64,
}

impl Quota {
    /// Standard für `KB_QUOTA_GB`.
    pub const DEFAULT_GB: i64 = 10;
    /// Standard für `KB_QUOTA_ENTRIES`.
    pub const DEFAULT_ENTRIES: i64 = 20_000;

    /// Aus Gigabyte (zu 1024³ Byte) und Zahl der Einträge.
    pub fn new(gb: i64, entries: i64) -> Self {
        Self {
            bytes: gb.unsigned_abs().saturating_mul(GIB),
            entries: entries.unsigned_abs(),
        }
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self::new(Self::DEFAULT_GB, Self::DEFAULT_ENTRIES)
    }
}

/// Was ein Konto belegt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Byte.
    pub bytes: u64,
    /// Einträge.
    pub entries: u64,
}

/// Welche Grenze erreicht ist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Full {
    /// Speicherplatz.
    Bytes,
    /// Zahl der Einträge.
    Entries,
}

impl Full {
    /// Meldung für die Seite.
    pub fn message(self) -> &'static str {
        match self {
            Self::Bytes => {
                "Dein Speicherplatz reicht dafür nicht. Lösche, was du nicht mehr brauchst, oder frage die Verwaltung. Den Stand zeigt die Seite „Konto“."
            }
            Self::Entries => {
                "Du hast die Höchstzahl an Einträgen erreicht. Lösche, was du nicht mehr brauchst, oder frage die Verwaltung. Den Stand zeigt die Seite „Konto“."
            }
        }
    }
}

/// Größe aller Fassungen eines Kontos.
fn notes_sql() -> String {
    format!(
        "SELECT coalesce(sum(octet_length(v.body)), 0) FROM note_versions v \
         JOIN entries e ON e.id = v.entry_id \
         WHERE v.saved_by = ?1 AND e.space_id IN ({WRITABLE_IDS_SQL})"
    )
}

/// Verbrauch eines Kontos.
pub fn usage(c: &Connection, user: i64) -> Result<Usage, DbError> {
    let (entries, files): (i64, i64) = c.query_row(
        &format!(
            "SELECT count(*), coalesce(sum(b.size), 0) FROM entries e \
             LEFT JOIN blobs b ON b.id = e.blob_id \
             WHERE e.created_by = ?1 AND e.space_id IN ({WRITABLE_IDS_SQL})"
        ),
        [user],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let notes: i64 = c.query_row(&notes_sql(), [user], |r| r.get(0))?;
    Ok(Usage {
        bytes: files.unsigned_abs().saturating_add(notes.unsigned_abs()),
        entries: entries.unsigned_abs(),
    })
}

/// Passt noch `add` dazu? Im selben `Db::call` wie das Speichern aufrufen, damit
/// sich nichts dazwischenschiebt.
pub fn check(
    c: &Connection,
    user: i64,
    quota: Quota,
    add: Usage,
) -> Result<Result<(), Full>, DbError> {
    Ok(fits(usage(c, user)?, quota, add))
}

/// Passt `add` noch zu `used`?
pub fn fits(used: Usage, quota: Quota, add: Usage) -> Result<(), Full> {
    if used.bytes.saturating_add(add.bytes) > quota.bytes {
        Err(Full::Bytes)
    } else if add.entries > 0 && used.entries.saturating_add(add.entries) > quota.entries {
        Err(Full::Entries)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::Db,
        keys::MasterKey,
        notes,
        spaces::{self, Role},
        users,
    };

    #[tokio::test]
    async fn every_note_version_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[2; 32])).unwrap();
        db.call(|c| {
            let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
            let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
            let space = spaces::create_shared(c, anna, "Team")?.unwrap();
            // Byte, nicht Zeichen.
            let id = notes::create(c, anna, space, "Plan", "äb")?.unwrap();
            notes::update(c, anna, id, 1, "Plan", "abcd")?.unwrap();
            let used = Usage {
                bytes: 7,
                entries: 1,
            };
            assert_eq!(usage(c, anna)?, used);
            assert_eq!(usage(c, bob)?, Usage::default());
            // Bobs Fassung zählt bei ihm, bis er dort nicht mehr schreiben darf.
            spaces::change_member(c, space, spaces::Change::Add(bob, Role::Write))?.unwrap();
            notes::update(c, bob, id, 2, "Plan", "abc")?.unwrap();
            assert_eq!(usage(c, bob)?.bytes, 3);
            spaces::change_member(c, space, spaces::Change::SetRole(bob, Role::Read))?.unwrap();
            assert_eq!(usage(c, bob)?, Usage::default());
            assert_eq!(usage(c, anna)?, used);
            let quota = Quota {
                bytes: 8,
                entries: 1,
            };
            let fits = |bytes, entries| check(c, anna, quota, Usage { bytes, entries });
            assert_eq!(fits(1, 0)?, Ok(()));
            assert_eq!(fits(2, 0)?, Err(Full::Bytes));
            assert_eq!(fits(1, 1)?, Err(Full::Entries));
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Läuft bei jedem Speichern, während die Datenbank gesperrt ist: Die Texte
    /// dürfen dafür nicht gelesen werden.
    #[tokio::test]
    async fn note_sizes_come_from_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[3; 32])).unwrap();
        let plan = db
            .call(|c| {
                let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {}", notes_sql()))?;
                let rows = q.query_map([1], |r| r.get::<_, String>(3))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap();
        assert!(
            plan.iter()
                .any(|l| l.contains("COVERING INDEX note_versions_by_user")),
            "{plan:?}"
        );
    }
}
