//! Tags für alle Einträge: Dateien, Notizen und Karten.
//!
//! Ein Tag ist ein kurzer Text am Eintrag. Es gibt keine gemeinsame Tag-Liste:
//! Vorschläge und Übersichten zeigen nur Tags von Einträgen, die das Konto
//! lesen darf, damit niemand Tags aus fremden Bereichen sieht. Groß- und
//! Kleinschreibung zählen beim Vergleich nicht.

use std::collections::HashSet;

use rusqlite::{Connection, params};

use crate::{
    db::DbError,
    entries,
    spaces::{self, Denied, Role},
    token,
};

/// Längster Tag in Zeichen.
pub const MAX_TAG: usize = 50;
/// Höchstzahl Tags je Eintrag.
pub const MAX_PER_ENTRY: usize = 30;
/// Höchstzahl Teile einer Komma-Liste, leere und doppelte mitgezählt.
const MAX_PARTS: usize = 300;

/// Prüft einen Tag: 1 bis [`MAX_TAG`] Zeichen, ohne versteckte Zeichen und
/// ohne Komma; Leerraum innen wird zu einem Leerzeichen, `#` vorne entfallen.
pub fn normalize(raw: &str) -> Option<String> {
    let t = raw
        .trim_start_matches(|c: char| c == '#' || c.is_whitespace())
        .trim_end();
    if t.contains(',') || t.chars().any(crate::text::is_hidden) {
        return None;
    }
    let t = crate::text::nfc(t)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let n = t.chars().count();
    (1..=MAX_TAG).contains(&n).then_some(t)
}

/// Vergleichsschlüssel eines Tags: NFC in Unicode-Kleinschreibung.
pub fn key(tag: &str) -> String {
    crate::text::nfc(tag).to_lowercase()
}

/// Liest eine Komma-Liste. Leere Teile werden übergangen, doppelte (ohne
/// Groß/Klein) zusammengefasst. `None`, wenn ein Teil ungültig ist oder es
/// zu viele sind. Bricht beim ersten überzähligen Teil ab, damit lange
/// Eingaben keine Rechenzeit kosten.
pub fn parse_list(raw: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for (i, part) in raw.split(',').enumerate() {
        if i >= MAX_PARTS {
            return None;
        }
        if part.trim().is_empty() {
            continue;
        }
        let t = normalize(part)?;
        if seen.insert(key(&t)) {
            if out.len() >= MAX_PER_ENTRY {
                return None;
            }
            out.push(t);
        }
    }
    Some(out)
}

/// Fügt Tags hinzu (ohne Rechteprüfung; für Aufrufer, die schon geprüft haben).
/// Über [`MAX_PER_ENTRY`] hinaus wird nichts mehr angehängt. Liefert, wie
/// viele neu sind.
pub fn add_all(c: &Connection, entry: i64, tags: &[String]) -> Result<usize, DbError> {
    let mut added = 0;
    for t in tags {
        let have: i64 = c.query_row(
            "SELECT count(*) FROM entry_tags WHERE entry_id = ?1",
            [entry],
            |r| r.get(0),
        )?;
        if usize::try_from(have).unwrap_or(usize::MAX) >= MAX_PER_ENTRY {
            break;
        }
        added += c.execute(
            "INSERT INTO entry_tags (entry_id, key, tag) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![entry, key(t), t],
        )?;
    }
    Ok(added)
}

/// Bringt gespeicherte Tags in die Form von [`normalize`] und [`key`] (einmal
/// beim Update auf Migration 0016). Doppelte fallen zusammen.
pub fn normalize_stored(c: &Connection) -> Result<(), DbError> {
    let mut stmt = c.prepare("SELECT entry_id, key, tag FROM entry_tags")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<(i64, String, String)>, _>>()?;
    for (entry, old, tag) in rows {
        let new = key(&tag);
        if new == old {
            continue;
        }
        c.execute(
            "INSERT INTO entry_tags (entry_id, key, tag) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![entry, new, crate::text::nfc(&tag)],
        )?;
        c.execute(
            "DELETE FROM entry_tags WHERE entry_id = ?1 AND key = ?2",
            params![entry, old],
        )?;
    }
    Ok(())
}

/// Prozent-Kodierung für einen Tag in einer Adresse (`/suche?tag=…`): alles
/// außer `A-Z a-z 0-9 - . _ ~` wird kodiert.
pub fn url(tag: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(tag.len() * 3);
    for b in tag.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Tags mit kodierter Adresse, für Vorlagen.
pub fn with_urls(tags: Vec<String>) -> Vec<(String, String)> {
    tags.into_iter()
        .map(|t| {
            let u = url(&t);
            (t, u)
        })
        .collect()
}

/// Tags eines Eintrags, alphabetisch.
pub fn of_entry(c: &Connection, entry: i64) -> Result<Vec<String>, DbError> {
    let mut stmt = c.prepare("SELECT tag FROM entry_tags WHERE entry_id = ?1 ORDER BY key")?;
    let rows = stmt.query_map([entry], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Ergebnis einer Änderung.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Gespeichert.
    Done,
    /// Schon zu viele Tags am Eintrag.
    TooMany,
}

/// Fügt einem Eintrag Tags hinzu (braucht „Schreiben“).
pub fn add(
    c: &mut Connection,
    user: i64,
    entry: i64,
    tags: &[String],
) -> Result<Result<Change, Denied>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = entries::get(&tx, user, entry, Role::Write)? {
        return Ok(Err(d));
    }
    let have = of_entry(&tx, entry)?;
    let new = tags
        .iter()
        .filter(|t| !have.iter().any(|h| key(h) == key(t)))
        .count();
    if have.len() + new > MAX_PER_ENTRY {
        return Ok(Ok(Change::TooMany));
    }
    add_all(&tx, entry, tags)?;
    tx.execute(
        "UPDATE entries SET updated_at = ?2 WHERE id = ?1",
        params![entry, token::now()],
    )?;
    tx.commit()?;
    Ok(Ok(Change::Done))
}

/// Entfernt einen Tag von einem Eintrag (braucht „Schreiben“).
pub fn remove(
    c: &mut Connection,
    user: i64,
    entry: i64,
    tag: &str,
) -> Result<Result<(), Denied>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = entries::get(&tx, user, entry, Role::Write)? {
        return Ok(Err(d));
    }
    tx.execute(
        "DELETE FROM entry_tags WHERE entry_id = ?1 AND key = ?2",
        params![entry, key(tag)],
    )?;
    tx.execute(
        "UPDATE entries SET updated_at = ?2 WHERE id = ?1",
        params![entry, token::now()],
    )?;
    tx.commit()?;
    Ok(Ok(()))
}

/// Tag mit Anzahl lesbarer Einträge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Count {
    /// Tag; bei mehreren Schreibweisen die im Byte-Vergleich kleinste.
    pub tag: String,
    /// Anzahl Einträge.
    pub count: i64,
}

/// Alle Tags aus lesbaren Bereichen mit Anzahl, alphabetisch.
pub fn overview(c: &Connection, user: i64) -> Result<Vec<Count>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT min(t.tag), count(*) FROM entry_tags t JOIN entries e ON e.id = t.entry_id \
         WHERE e.space_id IN ({}) GROUP BY t.key ORDER BY t.key LIMIT 2000",
        spaces::READABLE_IDS_SQL
    ))?;
    let rows = stmt.query_map([user], |r| {
        Ok(Count {
            tag: r.get(0)?,
            count: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Vorschläge für ein Eingabefeld: Tags aus lesbaren Bereichen.
pub fn suggestions(c: &Connection, user: i64) -> Result<Vec<String>, DbError> {
    Ok(overview(c, user)?.into_iter().map(|t| t.tag).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, keys::MasterKey, notes, search, users};

    #[test]
    fn old_tags_become_nfc() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE entry_tags (entry_id INTEGER, key TEXT, tag TEXT, \
             PRIMARY KEY (entry_id, key));",
        )
        .unwrap();
        for (e, t) in [
            (1, "Mu\u{308}ller"),
            (1, "Müller"),
            (2, "Mu\u{308}ller"),
            (2, "x"),
        ] {
            c.execute(
                "INSERT INTO entry_tags VALUES (?1, ?2, ?3)",
                params![e, t.to_lowercase(), t],
            )
            .unwrap();
        }
        normalize_stored(&c).unwrap();
        assert_eq!(of_entry(&c, 1).unwrap(), vec!["Müller"]);
        assert_eq!(of_entry(&c, 2).unwrap(), vec!["Müller", "x"]);
    }

    #[test]
    fn urls() {
        assert_eq!(url("Strom & Gas/ä"), "Strom%20%26%20Gas%2F%C3%A4");
    }

    #[test]
    fn rules() {
        assert_eq!(normalize("  #Rechnung  ").as_deref(), Some("Rechnung"));
        assert_eq!(normalize("Strom   2025").as_deref(), Some("Strom 2025"));
        assert_eq!(normalize("a,b"), None);
        assert_eq!(normalize("x\u{202E}y"), None);
        assert_eq!(normalize(""), None);
        assert_eq!(normalize(&"x".repeat(51)), None);
        assert_eq!(
            parse_list("Strom, strom ,, Miete").unwrap(),
            vec!["Strom".to_owned(), "Miete".to_owned()]
        );
        assert!(parse_list("ok, \u{0}").is_none());
        let many = (0..31)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_list(&many).is_none());
        let full = (0..30)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(parse_list(&full).unwrap().len(), MAX_PER_ENTRY);
        // Auch lauter gleiche oder leere Teile sind begrenzt.
        assert!(parse_list(&"a,".repeat(MAX_PARTS)).is_none());
        assert!(parse_list(&",".repeat(MAX_PARTS)).is_none());
        assert_eq!(parse_list(&"a,".repeat(MAX_PARTS - 1)).unwrap(), ["a"]);
    }

    #[test]
    fn huge_lists_end_early() {
        let many = (0..16_600)
            .map(|i| format!("{i:x}"))
            .collect::<Vec<_>>()
            .join(",");
        let start = std::time::Instant::now();
        assert!(parse_list(&many).is_none());
        assert!(start.elapsed() < std::time::Duration::from_millis(100));
    }

    #[tokio::test]
    async fn rights_and_visibility() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[4; 32])).unwrap();
        let res = db
            .call(|c| {
                let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
                let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
                let team = spaces::create_shared(c, anna, "Team")?.unwrap();
                spaces::change_member(c, team, spaces::Change::Add(bob, Role::Read))?.unwrap();
                let own: i64 = c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [anna],
                    |r| r.get(0),
                )?;
                let shared = notes::create(c, anna, team, "Plan", "x")?.unwrap();
                let private = notes::create(c, anna, own, "Geheim", "x")?.unwrap();
                add(c, anna, shared, &["Strom".into(), "Miete".into()])?.unwrap();
                add(c, anna, private, &["Privatsache".into(), "strom".into()])?.unwrap();
                // Groß/Klein auch außerhalb von ASCII: derselbe Tag.
                add(c, anna, shared, &["Ärger".into()])?.unwrap();
                add(c, anna, shared, &["ärger".into()])?.unwrap();
                remove(c, anna, shared, "ÄRGER")?.unwrap();
                // Bob darf lesen, aber nicht taggen.
                let denied = add(c, bob, shared, &["x".into()])?;
                let denied_rm = remove(c, bob, shared, "Strom")?;
                let bob_sees = overview(c, bob)?;
                let anna_sees = overview(c, anna)?;
                let tagged = |t: &str| search::Filter {
                    tag: Some(t.into()),
                    ..search::Filter::default()
                };
                let bob_strom = search::run(c, bob, &[], &tagged("STROM"), 0)?.hits.len();
                let anna_strom = search::run(c, anna, &[], &tagged("strom"), 0)?.hits.len();
                remove(c, anna, shared, "MIETE")?.unwrap();
                let left = of_entry(c, shared)?;
                Ok((
                    denied, denied_rm, bob_sees, anna_sees, bob_strom, anna_strom, left,
                ))
            })
            .await
            .unwrap();
        assert_eq!(res.0, Err(Denied::Forbidden));
        assert_eq!(res.1, Err(Denied::Forbidden));
        let names = |v: &[Count]| v.iter().map(|c| c.tag.clone()).collect::<Vec<_>>();
        assert_eq!(
            names(&res.2),
            vec!["Miete", "Strom"],
            "Bob sieht keine privaten Tags"
        );
        assert_eq!(names(&res.3), vec!["Miete", "Privatsache", "Strom"]);
        assert_eq!(res.3.iter().find(|c| c.tag == "Strom").unwrap().count, 2);
        assert_eq!((res.4, res.5), (1, 2));
        assert_eq!(res.6, vec!["Strom"]);
    }
}
