//! Kontingent je Konto (ASVS 5.2.4), damit niemand allein den Speicher füllt.
//!
//! Gezählt wird, was ein Konto angelegt hat, in allen Bereichen: Dateien mit
//! ihrer Größe, jede gespeicherte Fassung einer Notiz, dazu Karten mit
//! Beschreibung, Checkliste und Kommentaren. Gleiche Dateien zählen bei jedem Eintrag voll, obwohl sie nur einmal auf der Platte liegen:
//! Sonst verriete der Verbrauch, ob eine Datei anderswo schon vorhanden ist.
//! Bereiche, in denen das Konto nicht mehr schreiben darf, zählen nicht mit:
//! Dort könnte es nichts löschen und käme nie wieder unter die Grenze.

use std::ops::RangeInclusive;

use rusqlite::Connection;

use crate::{
    db::{self, DbError},
    spaces::WRITABLE_IDS_SQL,
};

const GIB: u64 = 1024 * 1024 * 1024;

/// Grenzen, gleich für alle Konten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    /// Höchstens so viele Byte.
    pub bytes: u64,
    /// Höchstens so viele Einträge (Dateien, Notizen und Karten).
    pub entries: u64,
}

impl Quota {
    /// Standard für `KB_QUOTA_GB`.
    pub const DEFAULT_GB: i64 = 10;
    /// Standard für `KB_QUOTA_ENTRIES`.
    pub const DEFAULT_ENTRIES: i64 = 20_000;
    /// Erlaubte Gigabyte, in der Konfiguration wie in der Verwaltung.
    pub const GB_RANGE: RangeInclusive<i64> = 1..=100_000;
    /// Erlaubte Zahl der Einträge.
    pub const ENTRIES_RANGE: RangeInclusive<i64> = 1..=10_000_000;

    /// Aus Gigabyte (zu 1024³ Byte) und Zahl der Einträge.
    pub fn new(gb: i64, entries: i64) -> Self {
        Self {
            bytes: gb.unsigned_abs().saturating_mul(GIB),
            entries: entries.unsigned_abs(),
        }
    }

    /// Ganze Gigabyte.
    pub fn gb(self) -> u64 {
        self.bytes / GIB
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self::new(Self::DEFAULT_GB, Self::DEFAULT_ENTRIES)
    }
}

const GB_KEY: &str = "quota_gb";
const ENTRIES_KEY: &str = "quota_entries";

/// In der Verwaltung gesetzte Grenzen. Was fehlt, gibt die Konfiguration vor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Custom {
    /// Gigabyte.
    pub gb: Option<i64>,
    /// Einträge.
    pub entries: Option<i64>,
}

impl Custom {
    /// Liest die beiden Formularfelder; ein leeres Feld heißt „Vorgabe“.
    pub fn parse(gb: &str, entries: &str) -> Result<Self, &'static str> {
        let field = |s: &str, range| match s.trim() {
            "" => Some(None),
            s => number(s, range).map(Some),
        };
        Ok(Self {
            gb: field(gb, Quota::GB_RANGE)
                .ok_or("Speicher je Konto: ganze Zahl zwischen 1 und 100000, oder leer lassen.")?,
            entries: field(entries, Quota::ENTRIES_RANGE).ok_or(
                "Einträge je Konto: ganze Zahl zwischen 1 und 10000000, oder leer lassen.",
            )?,
        })
    }

    /// Gespeicherter Stand.
    pub fn load(c: &Connection) -> Result<Self, DbError> {
        let get = |key, range| -> Result<Option<i64>, DbError> {
            let Some(s) = db::meta_get(c, key)? else {
                return Ok(None);
            };
            let n = number(&s, range);
            if n.is_none() {
                tracing::warn!(key, "Gespeicherte Grenze ungültig, es gilt die Vorgabe");
            }
            Ok(n)
        };
        Ok(Self {
            gb: get(GB_KEY, Quota::GB_RANGE)?,
            entries: get(ENTRIES_KEY, Quota::ENTRIES_RANGE)?,
        })
    }

    /// Speichert beide Grenzen zusammen.
    pub fn store(self, c: &mut Connection) -> Result<(), DbError> {
        let tx = c.transaction()?;
        for (key, value) in [(GB_KEY, self.gb), (ENTRIES_KEY, self.entries)] {
            db::meta_set(&tx, key, value.map(|n| n.to_string()).as_deref())?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Was gilt, wenn die Konfiguration `base` vorgibt.
    pub fn over(self, base: Quota) -> Quota {
        let custom = Quota::new(self.gb.unwrap_or(0), self.entries.unwrap_or(0));
        Quota {
            bytes: self.gb.map_or(base.bytes, |_| custom.bytes),
            entries: self.entries.map_or(base.entries, |_| custom.entries),
        }
    }
}

fn number(s: &str, range: RangeInclusive<i64>) -> Option<i64> {
    s.parse().ok().filter(|n| range.contains(n))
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

/// Größe aller Beschreibungen, die ein Konto zuletzt gespeichert hat.
fn cards_sql() -> String {
    format!(
        "SELECT coalesce(sum(octet_length(k.body)), 0) FROM cards k \
         JOIN entries e ON e.id = k.entry_id \
         WHERE k.body_by = ?1 AND e.space_id IN ({WRITABLE_IDS_SQL})"
    )
}

/// Größe aller Punkte in Checklisten, die ein Konto angelegt hat.
fn checks_sql() -> String {
    format!(
        "SELECT coalesce(sum(octet_length(k.text)), 0) FROM card_checks k \
         JOIN entries e ON e.id = k.card_id \
         WHERE k.created_by = ?1 AND e.space_id IN ({WRITABLE_IDS_SQL})"
    )
}

/// Größe aller Kommentare eines Kontos.
fn comments_sql() -> String {
    format!(
        "SELECT coalesce(sum(octet_length(k.body)), 0) FROM card_comments k \
         JOIN entries e ON e.id = k.card_id \
         WHERE k.author = ?1 AND e.space_id IN ({WRITABLE_IDS_SQL})"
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
    let mut bytes = files.unsigned_abs();
    for sql in [notes_sql(), cards_sql(), checks_sql(), comments_sql()] {
        let text: i64 = c.query_row(&sql, [user], |r| r.get(0))?;
        bytes = bytes.saturating_add(text.unsigned_abs());
    }
    Ok(Usage {
        bytes,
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

    #[test]
    fn form_values() {
        let custom = |gb, entries| Custom { gb, entries };
        assert_eq!(Custom::parse("", " "), Ok(Custom::default()));
        assert_eq!(Custom::parse(" 50 ", ""), Ok(custom(Some(50), None)));
        assert_eq!(
            Custom::parse("100000", "10000000"),
            Ok(custom(Some(100_000), Some(10_000_000)))
        );
        for bad in ["0", "-1", "1.5", "viele", "100001", "99999999999999999999"] {
            assert!(Custom::parse(bad, "").is_err(), "{bad}");
        }
        for bad in ["0", "-1", "10000001"] {
            assert!(Custom::parse("", bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn admin_limits_win_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            Db::open(dir.path(), &MasterKey::from_derived(&[4; 32]))
                .unwrap()
                .with_quota(Quota::new(5, 100))
        };
        let db = open();
        assert_eq!(db.quota(), Quota::new(5, 100));
        // Gilt sofort, auch für schon verteilte Kopien.
        let copy = db.clone();
        let only_gb = Custom {
            gb: Some(7),
            entries: None,
        };
        db.set_custom_quota(only_gb).await.unwrap();
        assert_eq!(copy.quota(), Quota::new(7, 100));
        drop((db, copy));

        let db = open();
        assert_eq!(db.custom_quota(), only_gb);
        assert_eq!(db.quota(), Quota::new(7, 100));
        db.set_custom_quota(Custom::default()).await.unwrap();
        assert_eq!(db.quota(), Quota::new(5, 100));
        // Unlesbares hält den Start nicht auf.
        db.call(|c| db::meta_set(c, GB_KEY, Some("viel")))
            .await
            .unwrap();
        drop(db);
        assert_eq!(open().quota(), Quota::new(5, 100));
    }

    /// Läuft bei jedem Speichern, während die Datenbank gesperrt ist: Die Texte
    /// dürfen dafür nicht gelesen werden.
    #[tokio::test]
    async fn text_sizes_come_from_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[3; 32])).unwrap();
        for (sql, index) in [
            (notes_sql(), "note_versions_by_user"),
            (cards_sql(), "cards_by_user"),
            (checks_sql(), "card_checks_by_user"),
            (comments_sql(), "card_comments_by_user"),
        ] {
            let plan = db
                .call(move |c| {
                    let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let rows = q.query_map([1], |r| r.get::<_, String>(3))?;
                    Ok(rows.collect::<Result<Vec<_>, _>>()?)
                })
                .await
                .unwrap();
            assert!(
                plan.iter()
                    .any(|l| l.contains(&format!("COVERING INDEX {index}"))),
                "{plan:?}"
            );
        }
    }
}
