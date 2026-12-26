//! „Ähnliche Inhalte“: findet Einträge, die vom selben handeln, auch wenn kein
//! gesuchtes Wort darin steht.
//!
//! **Was verglichen wird:** nur Gespeichertes. Von jedem Eintrag die Angaben
//! (Titel, Tags, Dokumentart, Absender, Beschreibung, Dateiname), von Notizen und
//! Karten auch der Text, von Dateien der Text nur mit Inhaltssuche. Bei „Ohne
//! Auslesen“ zählen allein die Angaben. Lange Texte werden in Abschnitte geteilt.
//!
//! **Wer was findet:** wie in [`search`]: Jede Abfrage filtert mit
//! [`spaces::READABLE_IDS_SQL`], und Text aus Dateien zählt nur bei Einträgen mit
//! Inhaltssuche. Die Ähnlichkeit hängt nur von den beiden Texten ab, nie von
//! anderen Einträgen.
//!
//! Suchanfragen und ihre Vektoren werden nirgends gespeichert.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashSet},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value};

use crate::{
    db::{self, Db, DbError},
    embedder::{EmbedError, Embedder, Role, Vector, WIDTH},
    search::{self, Filter, Hit},
    spaces, tags,
    text::shorten,
};

/// Treffer, die höchstens gezeigt werden.
pub const SHOWN: usize = 5;
/// So ähnlich muss ein Eintrag der Suchanfrage mindestens sein. Mit deutschen
/// Testanfragen ermittelt: Darunter überwiegt Unpassendes.
pub const MIN_QUERY: f32 = 0.2;
/// Dasselbe zwischen zwei Einträgen; gespeicherte Texte ähneln sich stärker.
pub const MIN_ENTRY: f32 = 0.35;
/// Länge eines Abschnitts in Zeichen.
const PASSAGE: usize = 900;
/// Abschnitte je Text. Was dahinter steht, findet nur die Wortsuche.
const MAX_PASSAGES: usize = 100;
/// So viele Abschnitte eines Eintrags suchen nach ähnlichen Einträgen.
const OWN_PASSAGES: usize = 8;
/// Länge der gezeigten Stelle in Zeichen.
const EXCERPT: usize = 280;
/// Nach so vielen Fehlschlägen macht der Hintergrundlauf erst eine Pause. Dann
/// liegt es wohl nicht am Text.
const MAX_FAILURES: u32 = 3;
/// Pause, bis der Hintergrundlauf ohne Anlass wieder nachsieht.
const TICK: Duration = Duration::from_secs(60);

/// Schlüssel in `meta`: ausgeschaltet, wenn vorhanden.
const OFF_KEY: &str = "similar_off";
/// Schlüssel in `meta`: Stand, mit dem die Vektoren berechnet wurden.
const VERSION_KEY: &str = "similar_version";
/// Modell und Aufteilung der Texte. Ändert sich eines davon, hier hochzählen: Dann
/// werden alle Vektoren neu berechnet.
const VERSION: &str = "multilingual-e5-small-int8/1";

/// Beim Öffnen der Datenbank: verwirft Vektoren eines anderen Standes. Gibt
/// zurück, ob die Funktion eingeschaltet ist.
pub fn prepare(c: &mut Connection) -> Result<bool, DbError> {
    if db::meta_get(c, VERSION_KEY)?.as_deref() != Some(VERSION) {
        let tx = c.transaction()?;
        clear(&tx)?;
        db::meta_set(&tx, VERSION_KEY, Some(VERSION))?;
        tx.commit()?;
    }
    Ok(db::meta_get(c, OFF_KEY)?.is_none())
}

/// Schaltet die Funktion ein oder aus. Ausgeschaltet bleibt kein Vektor liegen.
pub fn switch(c: &mut Connection, on: bool) -> Result<(), DbError> {
    let tx = c.transaction()?;
    db::meta_set(&tx, OFF_KEY, (!on).then_some("1"))?;
    if !on {
        clear(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

fn clear(c: &Connection) -> Result<(), DbError> {
    c.execute("DELETE FROM similar_entries", [])?;
    c.execute("DELETE FROM similar_texts", [])?;
    Ok(())
}

// ------------------------------------------------------------- Abschnitte

/// Teilt einen Text in Abschnitte, möglichst an Absätzen, Satzenden oder
/// Leerzeichen. Immer gleich: Die Nummer eines Abschnitts genügt, um ihn
/// wiederzufinden.
fn passages(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() && out.len() < MAX_PASSAGES {
        let limit = rest.char_indices().nth(PASSAGE).map(|(i, _)| i);
        let end = limit.map_or(rest.len(), |limit| {
            let window = rest.get(..limit).unwrap_or(rest);
            let late = |i: &usize| *i > limit / 2;
            ["\n\n", "\n", ". ", " "]
                .iter()
                .find_map(|s| window.rfind(s).map(|i| i + s.len()).filter(late))
                .unwrap_or(limit)
        });
        let (part, tail) = rest.split_at_checked(end).unwrap_or((rest, ""));
        if part.chars().any(char::is_alphanumeric) {
            out.push(part.trim());
        }
        rest = tail.trim_start();
    }
    out
}

/// Angaben und eigener Text eines Eintrags.
struct Entry {
    title: String,
    /// Weitere Angaben, je Zeile eine.
    details: String,
    /// Text einer Notiz oder Karte.
    body: String,
}

impl Entry {
    fn load(c: &Connection, id: i64) -> Result<Option<Self>, DbError> {
        let row = c
            .query_row(
                "SELECT e.title, d.name, e.sender, e.note, e.file_name, \
                    CASE WHEN e.secret = 0 THEN coalesce( \
                        (SELECT body FROM notes WHERE entry_id = e.id), \
                        (SELECT k.body || coalesce((SELECT group_concat(char(10, 10) || m.body, '') \
                             FROM (SELECT body FROM card_comments WHERE card_id = k.entry_id \
                                   ORDER BY id) m), '') \
                         FROM cards k WHERE k.entry_id = e.id)) END \
                 FROM entries e LEFT JOIN doc_types d ON d.id = e.doc_type_id WHERE e.id = ?1",
                [id],
                |r| {
                    let title: String = r.get(0)?;
                    let details: [Option<String>; 4] =
                        [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?];
                    Ok((title, details, r.get::<_, Option<String>>(5)?))
                },
            )
            .optional()?;
        let Some((title, details, body)) = row else {
            return Ok(None);
        };
        let mut lines = vec![tags::of_entry(c, id)?.join(", ")];
        // Der Titel einer Datei ist oft ihr Name.
        lines.extend(details.into_iter().flatten().filter(|d| *d != title));
        lines.retain(|l| !l.trim().is_empty());
        Ok(Some(Self {
            title,
            details: lines.join("\n"),
            body: body.unwrap_or_default(),
        }))
    }

    /// Texte für das Modell. Der erste enthält alle Angaben, die übrigen den Titel,
    /// damit auch ein Abschnitt aus der Mitte sagt, wovon er handelt.
    fn texts(&self) -> Vec<String> {
        let parts = passages(&self.body);
        let first = [
            &self.title,
            &self.details,
            parts.first().copied().unwrap_or_default(),
        ]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        let others = parts.iter().skip(1);
        std::iter::once(first)
            .chain(others.map(|p| format!("{}\n{p}", self.title)))
            .collect()
    }
}

/// Woher Vektoren stammen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    /// Angaben und eigener Text eines Eintrags.
    Entry(i64),
    /// Text einer Datei (Nummer des Blobs). Er enthält keine Angaben, denn
    /// mehrere Einträge mit verschiedenen Rechten können dieselbe Datei haben.
    Text(i64),
}

impl Source {
    /// Texte für das Modell; `None`, wenn es die Quelle nicht mehr gibt.
    fn texts(self, c: &Connection) -> Result<Option<Vec<String>>, DbError> {
        Ok(match self {
            Self::Entry(id) => Entry::load(c, id)?.map(|e| e.texts()),
            Self::Text(blob) => {
                file_text(c, blob)?.map(|t| passages(&t).iter().map(|p| (*p).to_owned()).collect())
            }
        })
    }

    fn save(self, c: &Connection, vectors: &[u8]) -> Result<(), DbError> {
        let (sql, id) = match self {
            Self::Entry(id) => (
                "INSERT OR REPLACE INTO similar_entries (entry_id, vectors) VALUES (?1, ?2)",
                id,
            ),
            Self::Text(id) => (
                "INSERT OR REPLACE INTO similar_texts (blob_id, vectors) VALUES (?1, ?2)",
                id,
            ),
        };
        c.execute(sql, params![id, vectors])?;
        Ok(())
    }
}

fn file_text(c: &Connection, blob: i64) -> Result<Option<String>, DbError> {
    let mut stmt = c.prepare("SELECT body FROM texts WHERE blob_id = ?1")?;
    Ok(stmt
        .query_row([blob], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

// ------------------------------------------------------------ Hintergrund

/// Nächste Quelle ohne Vektoren, neueste zuerst.
fn next_missing(c: &Connection, skip: &HashSet<Source>) -> Result<Option<Source>, DbError> {
    let find = |sql: &str, source: fn(i64) -> Source| -> Result<Option<Source>, DbError> {
        let mut stmt = c.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        for id in rows {
            let s = source(id?);
            if !skip.contains(&s) {
                return Ok(Some(s));
            }
        }
        Ok(None)
    };
    let entry = find(
        "SELECT id FROM entries e WHERE NOT EXISTS \
             (SELECT 1 FROM similar_entries s WHERE s.entry_id = e.id) ORDER BY id DESC",
        Source::Entry,
    )?;
    if entry.is_some() {
        return Ok(entry);
    }
    find(
        "SELECT blob_id FROM texts t WHERE body IS NOT NULL AND NOT EXISTS \
             (SELECT 1 FROM similar_texts s WHERE s.blob_id = t.blob_id) ORDER BY blob_id DESC",
        Source::Text,
    )
}

/// Berechnet fehlende Vektoren, solange es welche gibt.
async fn fill(db: &Db, embedder: &Embedder, skip: &mut HashSet<Source>) -> Result<(), DbError> {
    let mut failures = 0;
    while db.similar() {
        let known = skip.clone();
        let next = db.call(move |c| {
            let Some(source) = next_missing(c, &known)? else {
                return Ok(None);
            };
            Ok(source.texts(c)?.map(|texts| (source, texts)))
        });
        let Some((source, texts)) = next.await? else {
            return Ok(());
        };
        let mut vectors = Vec::with_capacity(texts.len() * WIDTH);
        let mut failed = false;
        for text in &texts {
            let start = std::time::Instant::now();
            match embedder.embed(Role::Passage, text).await {
                Ok(v) => vectors.extend(v.0.iter().map(|n| n.cast_unsigned())),
                Err(e @ EmbedError::Start(_)) => {
                    tracing::error!(error = %e, "Ähnliche Inhalte: später erneut");
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Ähnliche Inhalte: Eintrag übersprungen");
                    failed = true;
                    break;
                }
            }
            if !db.similar() {
                return Ok(());
            }
            // Höchstens die halbe Zeit rechnen, der Rest gehört allen anderen.
            tokio::time::sleep(start.elapsed().min(Duration::from_secs(2))).await;
        }
        if failed {
            // Bis zum Neustart; sonst käme immer wieder derselbe Text dran.
            skip.insert(source);
            failures += 1;
            if failures >= MAX_FAILURES {
                tokio::time::sleep(TICK).await;
                return Ok(());
            }
            continue;
        }
        let live = db.clone();
        db.call(move |c| {
            let tx = c.transaction()?;
            // Hat sich die Quelle inzwischen geändert, kommt sie noch einmal dran.
            if live.similar() && source.texts(&tx)?.as_ref() == Some(&texts) {
                source.save(&tx, &vectors)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// Hält die Vektoren im Hintergrund aktuell.
pub async fn keep_filled(state: std::sync::Arc<crate::app::AppState>) {
    if !state.embedder.available() {
        tracing::warn!("Sprachmodell fehlt, „Ähnliche Inhalte“ bleibt aus");
        return;
    }
    let mut skip = HashSet::new();
    loop {
        // Gesperrt oder in der Einrichtung gibt es noch keine Datenbank.
        let Some(db) = state.store.db() else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        let mut changes = db.changes();
        if let Err(e) = fill(&db, &state.embedder, &mut skip).await {
            tracing::error!(error = %e, "Ähnliche Inhalte: DB-Fehler");
        }
        state.embedder.rest().await;
        // Änderungen kommen oft in Schüben.
        let _ = tokio::time::timeout(TICK, changes.changed()).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

// ------------------------------------------------------------------ Suche

/// Ähnlichkeit zweier Vektoren von -1 bis 1 (Kosinus des Winkels).
fn similarity(a: &[i8; WIDTH], b: &[u8; WIDTH]) -> f32 {
    let (mut dot, mut aa, mut bb) = (0i32, 0i32, 0i32);
    // Höchstens 384 × 127², passt sicher in 32 Bit.
    for (a, b) in a.iter().zip(b) {
        let (a, b) = (i32::from(*a), i32::from(b.cast_signed()));
        dot = dot.wrapping_add(a.wrapping_mul(b));
        aa = aa.wrapping_add(a.wrapping_mul(a));
        bb = bb.wrapping_add(b.wrapping_mul(b));
    }
    #[expect(clippy::cast_precision_loss, reason = "Näherung genügt")]
    let (dot, lengths) = (dot as f32, (aa as f32).sqrt() * (bb as f32).sqrt());
    if lengths > 0.0 { dot / lengths } else { 0.0 }
}

/// Ähnlichste Stelle eines Eintrags.
#[derive(Debug, Clone, Copy)]
struct Near {
    entry: i64,
    score: f32,
    source: Source,
    /// Nummer des Abschnitts in der Quelle.
    passage: usize,
}

/// Bedingung, unter der der Text einer Datei zu einem Eintrag zählt.
const CONTENT_SQL: &str = "e.secret = 0 AND e.content_search = 1";

/// Lesbare Einträge, die einem der Vektoren ähneln, ähnlichste zuerst.
fn nearest(
    c: &Connection,
    user: i64,
    wanted: &[Vector],
    filter: &Filter,
    min: f32,
) -> Result<Vec<Near>, DbError> {
    let mut args = vec![Value::Integer(user)];
    let conds: String = filter
        .conditions(&mut |v| {
            args.push(v);
            format!("?{}", args.len())
        })
        .iter()
        .map(|c| format!(" AND {c}"))
        .collect();
    let readable = spaces::READABLE_IDS_SQL;
    let mut stmt = c.prepare(&format!(
        "SELECT e.id, NULL, s.vectors FROM entries e \
             JOIN similar_entries s ON s.entry_id = e.id \
             WHERE e.space_id IN ({readable}){conds} \
         UNION ALL \
         SELECT e.id, e.blob_id, s.vectors FROM entries e \
             JOIN similar_texts s ON s.blob_id = e.blob_id \
             WHERE {CONTENT_SQL} AND e.space_id IN ({readable}){conds}"
    ))?;
    let mut rows = stmt.query(params_from_iter(args))?;
    let mut best: BTreeMap<i64, Near> = BTreeMap::new();
    while let Some(r) = rows.next()? {
        let entry: i64 = r.get(0)?;
        let source = match r.get(1)? {
            Some(blob) => Source::Text(blob),
            None => Source::Entry(entry),
        };
        let vectors = r.get_ref(2)?.as_blob().unwrap_or_default();
        for (passage, v) in vectors.as_chunks::<WIDTH>().0.iter().enumerate() {
            let scores = wanted.iter().map(|w| similarity(&w.0, v));
            let score = scores.fold(f32::NEG_INFINITY, f32::max);
            if score >= min && best.get(&entry).is_none_or(|b| b.score < score) {
                best.insert(
                    entry,
                    Near {
                        entry,
                        score,
                        source,
                        passage,
                    },
                );
            }
        }
    }
    let mut out: Vec<Near> = best.into_values().collect();
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(Reverse(a.entry).cmp(&Reverse(b.entry)))
    });
    Ok(out)
}

/// Ähnlicher Eintrag mit der Stelle, die passt.
#[derive(Debug, Clone)]
pub struct Match {
    /// Der Eintrag.
    pub hit: Hit,
    /// Text der Stelle; fehlt, wenn nur die Angaben passen.
    pub excerpt: Option<String>,
}

fn load(c: &Connection, user: i64, near: &[Near]) -> Result<Vec<Match>, DbError> {
    let mut out = Vec::new();
    for n in near {
        // Prüft das Leserecht noch einmal.
        let Some(hit) = search::hit(c, user, n.entry)? else {
            continue;
        };
        let text = match n.source {
            Source::Entry(id) => Entry::load(c, id)?.map(|e| e.body),
            Source::Text(blob) => file_text(c, blob)?,
        };
        let excerpt = text
            .as_deref()
            .and_then(|t| passages(t).get(n.passage).map(|p| shorten(p, EXCERPT)));
        out.push(Match { hit, excerpt });
    }
    Ok(out)
}

/// Einträge, die zu einer Suchanfrage passen, ohne dass die Wortsuche sie findet.
pub fn for_query(
    c: &Connection,
    user: i64,
    query: &Vector,
    words: &[String],
    filter: &Filter,
) -> Result<Vec<Match>, DbError> {
    let mut near = nearest(c, user, std::slice::from_ref(query), filter, MIN_QUERY)?;
    near.truncate(search::PAGE);
    // Was die Wortsuche findet, steht schon in den Treffern.
    let among = Filter {
        among: Some(near.iter().map(|n| n.entry).collect()),
        ..filter.clone()
    };
    let known: HashSet<i64> = search::run(c, user, words, &among, 0)?
        .hits
        .iter()
        .map(|h| h.id)
        .collect();
    near.retain(|n| !known.contains(&n.entry));
    near.truncate(SHOWN);
    load(c, user, &near)
}

/// Einträge, die einem Eintrag ähneln. Das Leserecht an ihm prüft der Aufrufer.
/// `None`, solange seine Vektoren noch nicht berechnet sind.
pub fn for_entry(c: &Connection, user: i64, id: i64) -> Result<Option<Vec<Match>>, DbError> {
    let mut own = Vec::new();
    let mut add = |bytes: Vec<u8>| {
        let all = bytes.as_chunks::<WIDTH>().0.iter().take(OWN_PASSAGES);
        own.extend(all.map(|v| Vector(v.map(u8::cast_signed))));
    };
    let Some(entry) = c
        .query_row(
            "SELECT vectors FROM similar_entries WHERE entry_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    add(entry);
    let text = c
        .query_row(
            &format!(
                "SELECT s.vectors FROM similar_texts s JOIN entries e ON e.blob_id = s.blob_id \
                 WHERE e.id = ?1 AND {CONTENT_SQL}"
            ),
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(t) = text {
        add(t);
    }
    let mut near = nearest(c, user, &own, &Filter::default(), MIN_ENTRY)?;
    near.retain(|n| n.entry != id);
    near.truncate(SHOWN);
    load(c, user, &near).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        embedder::tests::constant,
        entries::{self, Details, NewFile},
        keys::MasterKey,
        notes, users,
    };

    #[test]
    fn passages_are_split_at_good_places() {
        assert!(passages("  \n ").is_empty());
        assert!(passages("… --- …").is_empty());
        assert_eq!(passages(" Ein Satz. "), ["Ein Satz."]);
        let paragraph = "Größe ändern. ".repeat(50);
        let text = format!("{paragraph}\n\n{paragraph}\n\n{paragraph}");
        let parts = passages(&text);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.ends_with("ändern.")));
        // Ohne Leerzeichen: hart geteilt, nie mitten in einem Zeichen.
        let long = "ß".repeat(PASSAGE * 2 + 1);
        let parts = passages(&long);
        let lengths: Vec<_> = parts.iter().map(|p| p.chars().count()).collect();
        assert_eq!(lengths, [PASSAGE, PASSAGE, 1]);
        assert_eq!(passages(&"Wort ".repeat(100_000)).len(), MAX_PASSAGES);
    }

    #[test]
    fn similarity_is_the_angle() {
        let v = |f: fn(usize) -> i8| -> [i8; WIDTH] { std::array::from_fn(f) };
        let (a, b) = (v(|i| (i % 7) as i8), v(|i| if i < 192 { 127 } else { 0 }));
        let bytes = |v: [i8; WIDTH]| v.map(i8::cast_unsigned);
        assert!((similarity(&a, &bytes(a)) - 1.0).abs() < 1e-5);
        assert!((similarity(&a, &bytes(a.map(|x| -x))) + 1.0).abs() < 1e-5);
        assert!(similarity(&b, &bytes(v(|i| if i < 192 { 0 } else { 5 }))).abs() < 1e-5);
        assert_eq!(similarity(&a, &[0; WIDTH]), 0.0);
    }

    struct World {
        _dir: tempfile::TempDir,
        db: Db,
        anna: i64,
        bob: i64,
        own: i64,
        team: i64,
    }

    async fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[6; 32])).unwrap();
        let (anna, bob, own, team) = db
            .call(|c| {
                let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
                let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
                let team = spaces::create_shared(c, anna, "Team")?.unwrap();
                let read = spaces::Change::Add(bob, spaces::Role::Read);
                spaces::change_member(c, team, read)?.unwrap();
                let own = c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [anna],
                    |r| r.get(0),
                )?;
                Ok((anna, bob, own, team))
            })
            .await
            .unwrap();
        World {
            _dir: dir,
            db,
            anna,
            bob,
            own,
            team,
        }
    }

    impl World {
        async fn file(&self, space: i64, title: &str, body: &'static str, place: Details) -> i64 {
            let f = NewFile {
                space_id: space,
                title: title.into(),
                file_name: Some(format!("{title}.txt")),
                media_type: None,
                place: Some(place),
                parent: None,
            };
            let id = entries::store_file(&self.db, self.anna, f, body.as_bytes(), 100_000)
                .await
                .unwrap()
                .unwrap()
                .id;
            self.run(move |c| {
                c.execute(
                    "INSERT OR IGNORE INTO texts (blob_id, kind, body, created_at) \
                     SELECT blob_id, 'text', ?2, 0 FROM entries WHERE id = ?1 \
                     AND secret = 0 AND content_search = 1",
                    params![id, body],
                )?;
                Ok(())
            })
            .await;
            id
        }

        async fn run<T: Send + 'static>(
            &self,
            f: impl FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
        ) -> T {
            self.db.call(f).await.unwrap()
        }

        /// Setzt den Vektor einer Quelle: Richtung `axis`.
        async fn set(&self, source: Source, axis: usize) {
            self.run(move |c| source.save(c, &axis_vector(axis).0.map(i8::cast_unsigned)))
                .await;
        }

        async fn blob(&self, id: i64) -> Source {
            let sql = "SELECT blob_id FROM entries WHERE id = ?1";
            Source::Text(
                self.run(move |c| Ok(c.query_row(sql, [id], |r| r.get(0))?))
                    .await,
            )
        }

        async fn found(&self, user: i64, axis: usize, words: &str) -> Vec<String> {
            let words = search::parse(words).unwrap();
            self.run(move |c| {
                let found = for_query(c, user, &axis_vector(axis), &words, &Filter::default())?;
                Ok(found.into_iter().map(|m| m.hit.title).collect())
            })
            .await
        }

        async fn missing(&self) -> Option<Source> {
            self.run(|c| next_missing(c, &HashSet::new())).await
        }
    }

    fn axis_vector(axis: usize) -> Vector {
        Vector(std::array::from_fn(|i| if i == axis { 127 } else { 0 }))
    }

    fn searchable() -> Details {
        Details {
            content_search: true,
            ..Details::default()
        }
    }

    #[tokio::test]
    async fn only_readable_entries_and_allowed_texts() {
        let w = world().await;
        let secret = Details {
            secret: true,
            ..Details::default()
        };
        let open = w
            .file(w.team, "Offen", "derselbe Inhalt", searchable())
            .await;
        let twin = w
            .file(w.team, "Zwilling", "derselbe Inhalt", Details::default())
            .await;
        let hidden = w.file(w.team, "Geheim", "derselbe Inhalt", secret).await;
        let own = w
            .file(w.own, "Privat", "anderer Inhalt", searchable())
            .await;
        for (n, id) in [open, twin, hidden, own].into_iter().enumerate() {
            w.set(Source::Entry(id), n + 10).await;
        }
        // Der gemeinsame Text zählt nur beim Eintrag mit Inhaltssuche.
        w.set(w.blob(open).await, 1).await;
        assert_eq!(w.found(w.anna, 1, "Suchwort").await, ["Offen"]);
        assert_eq!(w.found(w.bob, 1, "Suchwort").await, ["Offen"]);
        // Über seine Angaben ist auch „Ohne Auslesen“ zu finden.
        assert_eq!(w.found(w.bob, 12, "Suchwort").await, ["Geheim"]);
        // Fremde Bereiche nie, weder Angaben noch Text.
        w.set(w.blob(own).await, 2).await;
        for axis in [2, 13] {
            assert_eq!(w.found(w.anna, axis, "Suchwort").await, ["Privat"]);
            assert!(w.found(w.bob, axis, "Suchwort").await.is_empty());
        }
        // Was die Wortsuche findet, fehlt hier.
        assert!(w.found(w.anna, 1, "offen").await.is_empty());

        // Die gezeigte Stelle stammt aus dem Text der Datei.
        let anna = w.anna;
        let excerpt = w
            .run(move |c| {
                let mut m = for_query(c, anna, &axis_vector(1), &["x".into()], &Filter::default())?;
                Ok(m.remove(0).excerpt)
            })
            .await;
        assert_eq!(excerpt.as_deref(), Some("derselbe Inhalt"));

        // Ähnliche Einträge: nur lesbare, nie der Eintrag selbst.
        w.set(Source::Entry(twin), 13).await;
        let near = |user, id| {
            w.run(move |c| {
                let found = for_entry(c, user, id)?.unwrap();
                Ok(found.into_iter().map(|m| m.hit.title).collect::<Vec<_>>())
            })
        };
        assert_eq!(near(w.anna, twin).await, ["Privat"]);
        assert!(near(w.bob, twin).await.is_empty());
    }

    #[tokio::test]
    async fn changes_discard_vectors() {
        let w = world().await;
        let (anna, team) = (w.anna, w.team);
        let id = w.file(team, "Rechnung", "Strom", searchable()).await;
        let blob = w.blob(id).await;
        for sql in [
            "UPDATE entries SET title = 'Neu' WHERE id = ?1",
            "UPDATE entries SET note = 'Hinweis' WHERE id = ?1",
            "UPDATE entries SET doc_type_id = 1 WHERE id = ?1",
            "UPDATE doc_types SET name = 'Quittung' WHERE id = 1 AND ?1 > 0",
            "INSERT INTO entry_tags (entry_id, key, tag) VALUES (?1, 'haus', 'Haus')",
            "DELETE FROM entry_tags WHERE entry_id = ?1",
        ] {
            w.set(Source::Entry(id), 0).await;
            w.set(blob, 0).await;
            assert_eq!(w.missing().await, None);
            w.run(move |c| Ok(c.execute(sql, [id])?)).await;
            assert_eq!(w.missing().await, Some(Source::Entry(id)), "{sql}");
        }
        w.set(Source::Entry(id), 0).await;

        // Inhaltssuche aus: Text und Vektoren gehen zusammen.
        w.run(move |c| Ok(entries::set_content_search(c, anna, id, false)?.unwrap()))
            .await;
        let left = "SELECT count(*) FROM similar_texts";
        assert_eq!(
            w.run(move |c| Ok(c.query_row(left, [], |r| r.get::<_, i64>(0))?))
                .await,
            0
        );
        assert_eq!(w.missing().await, None);
    }

    #[tokio::test]
    async fn background_run_fills_and_switch_clears() {
        let w = world().await;
        let id = w.file(w.team, "Rechnung", "Strom", searchable()).await;
        let model = tempfile::tempdir().unwrap();
        let embedder = constant(model.path());
        fill(&w.db, &embedder, &mut HashSet::new()).await.unwrap();
        assert_eq!(w.missing().await, None);
        let count = || {
            let sql = "SELECT (SELECT count(*) FROM similar_entries) \
                       + (SELECT count(*) FROM similar_texts)";
            w.run(move |c| Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?))
        };
        assert_eq!(count().await, 2);

        w.db.set_similar(false).await.unwrap();
        assert_eq!(count().await, 0);
        fill(&w.db, &embedder, &mut HashSet::new()).await.unwrap();
        assert_eq!(count().await, 0);
        assert!(!w.run(prepare).await, "bleibt aus");

        w.db.set_similar(true).await.unwrap();
        assert_eq!(w.missing().await, Some(Source::Entry(id)));
        // Anderes Modell: alles neu.
        fill(&w.db, &embedder, &mut HashSet::new()).await.unwrap();
        w.run(|c| db::meta_set(c, VERSION_KEY, Some("alt"))).await;
        assert!(w.run(prepare).await);
        assert_eq!(count().await, 0);
    }

    #[tokio::test]
    async fn notes_carry_title_and_text() {
        let w = world().await;
        let (anna, own) = (w.anna, w.own);
        let body = format!(
            "Erster Absatz. {}\n\nLetzter Absatz.",
            "Mehr Text. ".repeat(90)
        );
        let texts = w
            .run(move |c| {
                let id = notes::create(c, anna, own, "Heizung", &body)?.unwrap();
                Source::Entry(id).texts(c)
            })
            .await
            .unwrap();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].starts_with("Heizung\nErster Absatz."));
        assert!(texts[1].starts_with("Heizung\n") && texts[1].ends_with("Letzter Absatz."));
    }

    #[tokio::test]
    async fn cards_include_comments() {
        crate::cards::tests::with_board(|c, w| {
            let k = crate::cards::tests::card(c, &w, 0, "Umzug");
            let source = Source::Entry(k);
            let fresh = |c: &Connection| next_missing(c, &HashSet::new()).unwrap().is_none();
            source.save(c, &[1; WIDTH])?;
            assert!(fresh(c));
            crate::comments::add(c, w.anna, k, "Halteverbot beantragen")?.unwrap();
            assert!(!fresh(c), "neuer Kommentar");
            assert_eq!(source.texts(c)?.unwrap(), ["Umzug\nHalteverbot beantragen"]);
            source.save(c, &[1; WIDTH])?;
            // Verschieben ändert den Inhalt nicht.
            c.execute("UPDATE cards SET position = 99 WHERE entry_id = ?1", [k])?;
            assert!(fresh(c));
            c.execute("UPDATE cards SET body = 'Kartons' WHERE entry_id = ?1", [k])?;
            assert!(!fresh(c), "neue Beschreibung");
            // Mit der Karte gehen auch ihre Vektoren.
            source.save(c, &[1; WIDTH])?;
            c.execute("DELETE FROM cards WHERE entry_id = ?1", [k])?;
            assert!(fresh(c));
            Ok(())
        })
        .await;
    }
}
