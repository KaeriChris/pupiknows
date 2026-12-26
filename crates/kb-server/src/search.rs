//! Suche über Angaben, Tags und, wo erlaubt, den Inhalt, mit Filtern.
//!
//! **Wer was findet:** Jede Trefferliste filtert mit
//! [`spaces::READABLE_IDS_SQL`]. Text aus Dateien zählt nur bei Einträgen mit
//! Inhaltssuche, nie bei „Ohne Auslesen“, auch wenn dieselbe Datei anderswo mit
//! Inhaltssuche liegt; Angaben und Tags zählen immer. Die Reihenfolge hängt nur
//! vom Eintrag selbst ab. FTS5-Ränge (`bm25`) bleiben ungenutzt, weil sie mit
//! Zahlen aus allen Bereichen rechnen und so etwas über fremde verraten könnten.
//!
//! Der Index entsteht nur durch Trigger (Migration 0017) mit [`fold`].

use rusqlite::{
    Connection, OptionalExtension, Row, functions::FunctionFlags, params, params_from_iter,
    types::Value,
};

use crate::{
    db::DbError,
    entries::Kind,
    fold::{self, MIN_PART, Piece, Place, fold},
    rules::FileType,
    spaces, tags,
};

/// Längste Suchanfrage in Zeichen.
pub const MAX_QUERY: usize = 200;
/// Höchstzahl Suchwörter.
pub const MAX_WORDS: usize = 8;
/// Treffer je Seite.
pub const PAGE: usize = 25;
/// So viele Seiten lassen sich blättern.
pub const MAX_PAGE: usize = 40;
/// So viel Text (Bytes) wird je Seite höchstens für Auszüge geladen.
const EXCERPT_BUDGET: i64 = 8 * 1024 * 1024;

/// Macht die Funktionen für Trigger und Abfragen bekannt. Muss auf jeder
/// Verbindung laufen, bevor sie schreibt.
pub fn register(c: &Connection) -> Result<(), DbError> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    c.create_scalar_function("kb_fold", 1, flags, |x| Ok(fold(x.get_raw(0).as_str()?)))?;
    c.create_scalar_function("kb_date", 1, flags, |x| {
        Ok(fold::fold_date(x.get_raw(0).as_str()?))
    })?;
    c.create_scalar_function("kb_contains", 2, flags, |x| {
        Ok(fold::contains(
            x.get_raw(0).as_str_or_null()?.unwrap_or_default(),
            x.get_raw(1).as_str()?,
            Place::Anywhere,
        ))
    })?;
    c.create_scalar_function("kb_file_type", 2, flags, |x| {
        let kind = FileType::of(
            x.get_raw(0).as_str_or_null()?,
            x.get_raw(1).as_str_or_null()?,
        );
        Ok(kind.map(FileType::as_str))
    })?;
    Ok(())
}

/// Warum sich eine Eingabe nicht suchen lässt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadQuery {
    /// Länger als [`MAX_QUERY`].
    TooLong,
    /// Mehr als [`MAX_WORDS`] Wörter.
    TooMany,
    /// Kein Buchstabe und keine Ziffer.
    NoWords,
}

impl BadQuery {
    /// Meldung für die Seite.
    pub fn message(self) -> &'static str {
        match self {
            Self::TooLong => "Die Suche darf höchstens 200 Zeichen lang sein.",
            Self::TooMany => "Bitte höchstens 8 Wörter auf einmal suchen.",
            Self::NoWords => "Bitte mindestens einen Buchstaben oder eine Ziffer eingeben.",
        }
    }
}

/// Zerlegt eine Eingabe in gefaltete Suchwörter. Text in Anführungszeichen
/// bleibt zusammen. Leere Eingabe ergibt keine Wörter.
pub fn parse(raw: &str) -> Result<Vec<String>, BadQuery> {
    if raw.chars().count() > MAX_QUERY {
        return Err(BadQuery::TooLong);
    }
    let mut words: Vec<String> = Vec::new();
    for (i, part) in raw.split(['"', '„', '“', '”']).enumerate() {
        // Jedes zweite Stück stand in Anführungszeichen.
        let pieces: Vec<&str> = if i % 2 == 1 {
            vec![part]
        } else {
            part.split_whitespace().collect()
        };
        for w in pieces.into_iter().map(fold) {
            if !w.is_empty() && !words.contains(&w) {
                words.push(w);
            }
        }
    }
    if words.len() > MAX_WORDS {
        return Err(BadQuery::TooMany);
    }
    if words.is_empty() && !raw.trim().is_empty() {
        return Err(BadQuery::NoWords);
    }
    Ok(words)
}

/// Gefundener Eintrag.
#[derive(Debug, Clone)]
pub struct Hit {
    /// ID.
    pub id: i64,
    /// Art (für den Link).
    pub kind: Kind,
    /// Titel.
    pub title: String,
    /// Dateiname.
    pub file_name: Option<String>,
    /// Absender.
    pub sender: Option<String>,
    /// Beschreibung.
    pub note: Option<String>,
    /// Dokumentart.
    pub doc_type: Option<String>,
    /// Datum des Dokuments `JJJJ-MM-TT`.
    pub doc_date: Option<String>,
    /// Name des Bereichs.
    pub space_name: String,
    /// Privater Bereich?
    pub private: bool,
    /// Geändert (Unix-Sekunden).
    pub updated_at: i64,
    /// Tags.
    pub tags: Vec<String>,
    /// Im Inhalt gefunden?
    pub in_content: bool,
    /// Der Inhalt dazu; fehlt, wenn die Texte der Seite zusammen zu groß sind.
    pub body: Option<String>,
}

/// Eine Seite Treffer.
#[derive(Debug, Clone, Default)]
pub struct Found {
    /// Treffer, beste zuerst.
    pub hits: Vec<Hit>,
    /// Es gibt weitere.
    pub more: bool,
}

/// Art eines Eintrags im Filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// Notiz.
    Note,
    /// Karte auf einem Board.
    Card,
    /// Irgendeine Datei.
    File,
    /// Datei eines Typs.
    Type(FileType),
}

/// Grenzt eine Suche ein; alle gesetzten Angaben müssen zutreffen. Eine Nummer
/// ohne Leserecht findet nichts, genau wie eine, die es nicht gibt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Trägt diesen Tag.
    pub tag: Option<String>,
    /// Art.
    pub form: Option<Form>,
    /// Dokumentart.
    pub doc_type: Option<i64>,
    /// Bereich.
    pub space: Option<i64>,
    /// Wer den Eintrag angelegt hat.
    pub person: Option<i64>,
    /// Frühestes Datum `JJJJ-MM-TT` (Dokument, sonst Ablage).
    pub from: Option<String>,
    /// Spätestes Datum, einschließlich.
    pub to: Option<String>,
    /// Nur Notizen und Dateien, die noch nicht an dieser Karte hängen.
    pub linkable_to: Option<i64>,
    /// Nur diese Einträge.
    pub among: Option<Vec<i64>>,
}

impl Filter {
    /// Nichts gesetzt?
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Bedingungen für SQL; Werte kommen nur über `bind` hinein.
    pub(crate) fn conditions(&self, bind: &mut impl FnMut(Value) -> String) -> Vec<String> {
        // Dasselbe Datum wie im Index (Migration 0017).
        const DATE: &str = "coalesce(e.doc_date, date(e.created_at, 'unixepoch'))";
        let mut out = Vec::new();
        if let Some(t) = &self.tag {
            let p = bind(Value::Text(tags::key(t)));
            out.push(format!(
                "EXISTS (SELECT 1 FROM entry_tags x WHERE x.entry_id = e.id AND x.key = {p})"
            ));
        }
        match self.form {
            None => {}
            Some(Form::Note) => out.push("e.kind = 'note'".to_owned()),
            Some(Form::Card) => out.push("e.kind = 'card'".to_owned()),
            Some(Form::File) => out.push("e.kind = 'file'".to_owned()),
            Some(Form::Type(t)) => {
                let p = bind(Value::Text(t.as_str().to_owned()));
                out.push(format!(
                    "e.kind = 'file' AND kb_file_type(e.media_type, e.file_name) = {p}"
                ));
            }
        }
        for (column, id) in [
            ("e.doc_type_id", self.doc_type),
            ("e.space_id", self.space),
            ("e.created_by", self.person),
        ] {
            if let Some(id) = id {
                out.push(format!("{column} = {}", bind(Value::Integer(id))));
            }
        }
        if let Some(card) = self.linkable_to {
            let p = bind(Value::Integer(card));
            out.push(format!(
                "e.kind IN ('note', 'file') AND NOT EXISTS (SELECT 1 FROM card_links x \
                 WHERE x.card_id = {p} AND x.entry_id = e.id)"
            ));
        }
        if let Some(ids) = &self.among {
            let ids: Vec<_> = ids.iter().map(|i| bind(Value::Integer(*i))).collect();
            out.push(format!("e.id IN ({})", ids.join(", ")));
        }
        for (op, date) in [(">=", &self.from), ("<=", &self.to)] {
            if let Some(d) = date {
                out.push(format!("{DATE} {op} {}", bind(Value::Text(d.clone()))));
            }
        }
        out
    }
}

/// Auswahl für die Filter: Nummer und Name.
#[derive(Debug, Clone, Default)]
pub struct Choices {
    /// Dokumentarten (für alle gleich).
    pub doc_types: Vec<(i64, String)>,
    /// Personen, die in lesbaren Bereichen etwas angelegt haben.
    pub people: Vec<(i64, String)>,
}

/// Lädt die Auswahl. Personen aus fremden Bereichen fehlen.
pub fn choices(c: &Connection, user: i64) -> Result<Choices, DbError> {
    let list = |sql: &str, args: &[i64]| -> Result<Vec<(i64, String)>, DbError> {
        let mut stmt = c.prepare(sql)?;
        let rows = stmt.query_map(params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    Ok(Choices {
        doc_types: list(
            "SELECT id, name FROM doc_types ORDER BY name COLLATE NOCASE, id",
            &[],
        )?,
        people: list(
            &format!(
                "SELECT id, display_name FROM users WHERE id IN \
                 (SELECT created_by FROM entries WHERE space_id IN ({})) \
                 ORDER BY display_name COLLATE NOCASE, id",
                spaces::READABLE_IDS_SQL
            ),
            &[user],
        )?,
    })
}

/// Sucht Einträge in lesbaren Bereichen, die **alle** Wörter (aus [`parse`])
/// enthalten und zum Filter passen. Jedes Wort darf an einer
/// anderen Stelle stehen. `page` zählt ab 0. Treffer im Titel kommen zuerst,
/// dann in Tags, dann der Rest; darin zuletzt geänderte zuerst.
pub fn run(
    c: &Connection,
    user: i64,
    words: &[String],
    filter: &Filter,
    page: usize,
) -> Result<Found, DbError> {
    if words.is_empty() && filter.is_empty() {
        return Ok(Found::default());
    }
    let int = |n: usize| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
    let mut args = vec![
        Value::Integer(user),
        int(PAGE + 1),
        int(page.saturating_mul(PAGE)),
    ];
    let mut bind = |v: Value| {
        args.push(v);
        format!("?{}", args.len())
    };
    // Im SQL-Text stehen nur feste Teile und Nummern, nie die Eingabe.
    let mut with = Vec::new();
    let mut conds = filter.conditions(&mut bind);
    let mut bind = |v: String| bind(Value::Text(v));
    let mut scores = vec!["0".to_owned()];
    let mut in_content = vec!["0".to_owned()];
    for (i, w) in words.iter().enumerate() {
        let part = w.chars().count() >= MIN_PART;
        let word = bind(w.clone());
        // Gefaltete Wörter enthalten keine Anführungszeichen.
        let start = bind(if part {
            format!("\"{w}\" *")
        } else {
            format!("\"{w}\"")
        });
        let phrase = part.then(|| bind(format!("\"{w}\"")));
        let has = |col: &str| {
            if part && fold::starts_word(w) {
                format!("instr(' ' || {col}, ' ' || {word}) > 0")
            } else if part {
                format!("instr({col}, {word}) > 0")
            } else {
                format!("instr(' ' || {col} || ' ', ' ' || {word} || ' ') > 0")
            }
        };
        let anywhere = ["title", "tags", "details", "note"].map(has).join(" OR ");
        let entries = match &phrase {
            // Das Trigramm grenzt ein, die Wortgrenze prüft `instr`.
            Some(p) if fold::starts_word(w) => format!("search_entries MATCH {p} AND ({anywhere})"),
            Some(p) => format!("search_entries MATCH {p}"),
            // Unter drei Zeichen gibt es keine Trigramme.
            None => anywhere,
        };
        with.push(format!(
            "e{i}(id) AS MATERIALIZED (SELECT rowid FROM search_entries WHERE {entries}), \
             b{i}(id) AS MATERIALIZED (SELECT rowid FROM search_texts WHERE search_texts MATCH {start}), \
             n{i}(id) AS MATERIALIZED (SELECT rowid FROM search_notes WHERE search_notes MATCH {start}), \
             d{i}(id) AS MATERIALIZED (SELECT id FROM doc_types WHERE kb_contains(name, {word})), \
             f{i}(id) AS (SELECT id FROM folders WHERE kb_contains(name, {word}) \
                 OR (fixed = 'year' AND CAST(fixed_ref AS TEXT) = {word}) \
                 UNION SELECT k.id FROM folders k JOIN f{i} ON k.parent_id = f{i}.id)"
        ));
        let content = format!(
            "((e.secret = 0 AND e.content_search = 1 AND e.blob_id IN b{i}) OR e.id IN n{i})"
        );
        conds.push(format!(
            "(e.id IN e{i} OR e.doc_type_id IN d{i} OR e.folder_id IN f{i} OR {content})"
        ));
        scores.push(format!(
            "CASE WHEN {} THEN 3 WHEN {} THEN 2 ELSE 0 END",
            has("m.title"),
            has("m.tags")
        ));
        in_content.push(content);
    }
    let with = if with.is_empty() {
        String::new()
    } else {
        format!("WITH RECURSIVE {} ", with.join(", "))
    };
    let mut stmt = c.prepare(&format!(
        "{with}SELECT {HIT_COLS}, coalesce({in_content}, 0), \
                (SELECT {score} FROM search_entries m WHERE m.rowid = e.id) AS score \
         FROM {HIT_FROM} \
         WHERE e.space_id IN ({readable}) AND {conds} \
         ORDER BY score DESC, e.updated_at DESC, e.id DESC LIMIT ?2 OFFSET ?3",
        in_content = in_content.join(" OR "),
        score = scores.join(" + "),
        readable = spaces::READABLE_IDS_SQL,
        conds = conds.join(" AND "),
    ))?;
    let rows = stmt.query_map(params_from_iter(args), |r| read_hit(r, r.get(HIT_AFTER)?))?;
    let mut hits = Vec::new();
    for row in rows {
        hits.extend(row?);
    }
    let more = hits.len() > PAGE;
    hits.truncate(PAGE);
    let mut budget = EXCERPT_BUDGET;
    for h in &mut hits {
        h.tags = tags::of_entry(c, h.id)?;
        if h.in_content {
            h.body = body(c, h, &mut budget)?;
        }
    }
    Ok(Found { hits, more })
}

const HIT_COLS: &str = "e.id, e.kind, e.title, e.file_name, e.sender, e.note, d.name, \
     e.doc_date, s.name, s.kind = 'private', e.updated_at";
/// Spalten nach `HIT_COLS` beginnen bei diesem Index.
const HIT_AFTER: usize = 11;
const HIT_FROM: &str = "entries e JOIN spaces s ON s.id = e.space_id \
     LEFT JOIN doc_types d ON d.id = e.doc_type_id";

/// Liest `HIT_COLS`, noch ohne Tags und Inhalt.
fn read_hit(r: &Row<'_>, in_content: bool) -> rusqlite::Result<Option<Hit>> {
    let Some(kind) = Kind::parse(&r.get::<_, String>(1)?) else {
        return Ok(None);
    };
    Ok(Some(Hit {
        id: r.get(0)?,
        kind,
        title: r.get(2)?,
        file_name: r.get(3)?,
        sender: r.get(4)?,
        note: r.get(5)?,
        doc_type: r.get(6)?,
        doc_date: r.get(7)?,
        space_name: r.get(8)?,
        private: r.get(9)?,
        updated_at: r.get(10)?,
        in_content,
        tags: Vec::new(),
        body: None,
    }))
}

/// Ein einzelner Eintrag als Treffer, wenn `user` ihn lesen darf.
pub fn hit(c: &Connection, user: i64, id: i64) -> Result<Option<Hit>, DbError> {
    let found = c
        .query_row(
            &format!(
                "SELECT {HIT_COLS} FROM {HIT_FROM} WHERE e.id = ?2 AND e.space_id IN ({})",
                spaces::READABLE_IDS_SQL
            ),
            [user, id],
            |r| read_hit(r, false),
        )
        .optional()?
        .flatten();
    let Some(mut hit) = found else {
        return Ok(None);
    };
    hit.tags = tags::of_entry(c, id)?;
    Ok(Some(hit))
}

/// Lädt den Inhalt eines Treffers, solange `budget` reicht. Nur für Einträge,
/// die [`run`] schon als lesbar und „im Inhalt gefunden“ geliefert hat.
fn body(c: &Connection, h: &Hit, budget: &mut i64) -> Result<Option<String>, DbError> {
    let from = match h.kind {
        Kind::Note => "notes WHERE entry_id = ?1",
        Kind::Card => "cards WHERE entry_id = ?1",
        Kind::File | Kind::Mail => {
            "texts WHERE blob_id = (SELECT blob_id FROM entries WHERE id = ?1 \
             AND secret = 0 AND content_search = 1)"
        }
    };
    // Erst die Größe: Sie kostet kein Lesen des ganzen Textes.
    let size: Option<i64> = c
        .query_row(
            &format!("SELECT octet_length(body) FROM {from}"),
            params![h.id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    match size {
        Some(n) if n <= *budget => {
            *budget -= n;
            Ok(
                c.query_row(&format!("SELECT body FROM {from}"), params![h.id], |r| {
                    r.get(0)
                })?,
            )
        }
        _ => Ok(None),
    }
}

/// Aufbereiteter Treffer: was die Seite zeigt, mit Hervorhebung.
#[derive(Debug, Clone)]
pub struct Shown {
    /// Titel.
    pub title: Vec<Piece>,
    /// Weitere Fundstellen: Beschriftung und Text.
    pub found: Vec<(&'static str, Vec<Piece>)>,
    /// Im Inhalt gefunden, aber ohne Auszug.
    pub content_only: bool,
}

/// Bereitet einen Treffer auf (rechnet, ohne Datenbank).
pub fn show(h: &Hit, words: &[String]) -> Shown {
    let mut found = Vec::new();
    for (label, text) in [("Dateiname", &h.file_name), ("Absender", &h.sender)] {
        // Der Titel ist oft der Dateiname; doppelt zeigen hilft nicht.
        if let Some(t) = text.as_deref().filter(|t| *t != h.title) {
            let p = fold::highlight(t, words, Place::Anywhere);
            if p.iter().any(|p| p.hit) {
                found.push((label, p));
            }
        }
    }
    let note = h.note.as_deref();
    if let Some(p) = note.and_then(|t| fold::excerpt(t, words, Place::Anywhere)) {
        found.push(("Beschreibung", p));
    }
    let content = h
        .body
        .as_deref()
        .and_then(|t| fold::excerpt(t, words, Place::WordStart));
    let content_only = h.in_content && content.is_none();
    found.extend(content.map(|p| ("Inhalt", p)));
    Shown {
        title: fold::highlight(&h.title, words, Place::Anywhere),
        found,
        content_only,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::Db,
        entries::{self, Details, NewFile},
        folders,
        keys::MasterKey,
        notes,
        spaces::Role,
        users,
    };

    struct World {
        _dir: tempfile::TempDir,
        db: Db,
        anna: i64,
        bob: i64,
        team: i64,
        own: i64,
    }

    async fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[6; 32])).unwrap();
        let (anna, bob, team, own) = db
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
                Ok((anna, bob, team, own))
            })
            .await
            .unwrap();
        World {
            _dir: dir,
            db,
            anna,
            bob,
            team,
            own,
        }
    }

    impl World {
        async fn file(&self, space: i64, title: &str, data: &[u8], place: Details) -> i64 {
            let f = NewFile {
                space_id: space,
                title: title.into(),
                file_name: Some(title.into()),
                media_type: None,
                place: Some(place),
                parent: None,
            };
            entries::store_file(&self.db, self.anna, f, data, 100_000)
                .await
                .unwrap()
                .unwrap()
                .id
        }

        /// Wie der Hintergrundlauf: Text zur Datei eines Eintrags speichern.
        async fn text(&self, id: i64, body: &str) {
            let body = body.to_owned();
            self.db
                .call(move |c| {
                    c.execute(
                        "INSERT INTO texts (blob_id, kind, body, created_at) \
                         SELECT blob_id, 'text', ?2, 0 FROM entries WHERE id = ?1",
                        params![id, body],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }

        async fn sql(&self, sql: &'static str, id: i64) {
            self.db
                .call(move |c| Ok(c.execute(sql, [id])?))
                .await
                .unwrap();
        }

        async fn find(&self, user: i64, q: &str) -> Vec<i64> {
            let words = parse(q).unwrap();
            self.db
                .call(move |c| {
                    Ok(run(c, user, &words, &Filter::default(), 0)?
                        .hits
                        .iter()
                        .map(|h| h.id)
                        .collect())
                })
                .await
                .unwrap()
        }

        /// Zeilen in den drei Index-Tabellen.
        async fn rows(&self) -> (i64, i64, i64) {
            self.db
                .call(|c| {
                    Ok(c.query_row(
                        "SELECT (SELECT count(*) FROM search_entries), \
                         (SELECT count(*) FROM search_texts), (SELECT count(*) FROM search_notes)",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?)
                })
                .await
                .unwrap()
        }
    }

    fn with_content() -> Details {
        Details {
            content_search: true,
            ..Details::default()
        }
    }

    #[test]
    fn queries() {
        let w = |q| parse(q).unwrap();
        assert_eq!(w("  Müller  Strom strom "), ["mueller", "strom"]);
        assert_eq!(w("\"offene Posten\" 2025"), ["offene posten", "2025"]);
        assert_eq!(w("„offene Posten“ x"), ["offene posten", "x"]);
        assert_eq!(w("\"offen"), ["offen"]);
        assert_eq!(w("E-Mail"), ["e mail"]);
        assert!(w("   ").is_empty());
        assert_eq!(parse("\"*\" -"), Err(BadQuery::NoWords));
        assert_eq!(parse(&"x".repeat(201)), Err(BadQuery::TooLong));
        assert_eq!(parse("1 2 3 4 5 6 7 8 9"), Err(BadQuery::TooMany));
    }

    #[tokio::test]
    async fn finds_by_every_detail() {
        let w = world().await;
        let (anna, team) = (w.anna, w.team);
        let types = w.db.call(|c| folders::doc_types(c)).await.unwrap();
        let bill = types.iter().find(|t| t.name == "Rechnung").unwrap().id;
        let id = w
            .file(
                team,
                "Abschlag Stromversorgung",
                b"1",
                Details {
                    doc_type: Some(bill),
                    doc_date: Some("2024-03-07".into()),
                    sender: Some("Stadtwerke Köln".into()),
                    note: Some("Zählerstand geschätzt".into()),
                    tags: vec!["Nebenkosten".into()],
                    ..Details::default()
                },
            )
            .await;
        w.file(
            team,
            "Platz bauen",
            b"2",
            Details {
                doc_date: Some("2024-03-17".into()),
                ..Details::default()
            },
        )
        .await;
        for q in [
            "strom",
            "versorgung",
            "STADTWERKE koeln",
            "köln",
            "zähler",
            "nebenkosten",
            "rechnung",
            "rechnung 2024",
            "07.03.2024",
            "7.3.2024",
            "7. märz 2024",
            "2024-03-07",
            "strom rechnung koeln 2024",
            "\"stadtwerke köln\"",
        ] {
            assert_eq!(w.find(anna, q).await, [id], "{q}");
        }
        for q in [
            "strom miete",
            "\"köln stadtwerke\"",
            "9",
            "rom köl xyz",
            "z.B.",
        ] {
            assert!(w.find(anna, q).await.is_empty(), "{q}");
        }
        // Umbenannte Dokumentart und freier Ordner gelten sofort.
        w.db.call(move |c| {
            folders::rename_doc_type(c, bill, "Faktura")?.unwrap();
            let year: i64 =
                c.query_row("SELECT folder_id FROM entries WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?;
            let f = folders::create_free(c, anna, team, Some(year), "Wohnung Süd")?
                .unwrap()
                .unwrap();
            entries::move_to_folder(c, anna, id, Some(f))?
                .unwrap()
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(w.find(anna, "faktura").await, [id]);
        assert_eq!(w.find(anna, "sued wohnung").await, [id]);
        assert!(w.find(anna, "rechnung").await.is_empty());
    }

    #[tokio::test]
    async fn only_readable_spaces() {
        let w = world().await;
        let (anna, team, own) = (w.anna, w.team, w.own);
        let shared = w.file(team, "Strom Team", b"1", with_content()).await;
        let private = w.file(own, "Strom Privat", b"2", with_content()).await;
        w.text(shared, "gemeinsam Kaffee").await;
        w.text(private, "geheim Kaffee").await;
        let (n1, n2) =
            w.db.call(move |c| {
                Ok((
                    notes::create(c, anna, team, "Notiz A", "Kaffee kochen")?.unwrap(),
                    notes::create(c, anna, own, "Notiz B", "Kaffee kaufen")?.unwrap(),
                ))
            })
            .await
            .unwrap();
        let sorted = |mut v: Vec<i64>| {
            v.sort_unstable();
            v
        };
        assert_eq!(sorted(w.find(w.bob, "strom").await), [shared]);
        assert_eq!(sorted(w.find(w.bob, "kaffee").await), [shared, n1]);
        assert_eq!(
            sorted(w.find(anna, "kaffee").await),
            [shared, private, n1, n2]
        );
        assert!(w.find(w.bob, "geheim").await.is_empty());
        let eve =
            w.db.call(|c| users::create(c, "eve", "Eve", "$argon2id$dummy-hash-xx", true))
                .await
                .unwrap();
        for q in ["strom", "kaffee", "st"] {
            assert!(
                w.find(eve, q).await.is_empty(),
                "auch Admins sehen nichts: {q}"
            );
        }
        // Mitgliedschaft weg, Treffer weg.
        w.sql("DELETE FROM space_members WHERE user_id = ?1", w.bob)
            .await;
        assert!(w.find(w.bob, "kaffee").await.is_empty());
    }

    #[tokio::test]
    async fn content_needs_the_option() {
        let w = world().await;
        let (anna, bob, team, own) = (w.anna, w.bob, w.team, w.own);
        // Dieselbe Datei: privat mit Inhaltssuche, im Team ohne bzw. geheim.
        let open = w.file(own, "Offen", b"gleich", with_content()).await;
        let plain = w
            .file(team, "Standard", b"gleich", Details::default())
            .await;
        let secret = w
            .file(
                team,
                "Tresor",
                b"gleich",
                Details {
                    secret: true,
                    note: Some("Beschriftung".into()),
                    ..Details::default()
                },
            )
            .await;
        w.text(open, "Losungswort Stromrechnung").await;
        assert_eq!(w.find(anna, "losung").await, [open]);
        assert!(w.find(bob, "losung").await.is_empty());
        // Im Inhalt zählt der Wortanfang, kurze Wörter nur ganz.
        assert!(w.find(anna, "rechnung").await.is_empty());
        assert!(w.find(anna, "lo").await.is_empty());
        // Angaben bleiben bei „Ohne Auslesen“ suchbar.
        assert_eq!(w.find(bob, "beschrift").await, [secret]);
        // Inhalt und Angaben gemischt.
        assert_eq!(w.find(anna, "offen losungswort").await, [open]);
        // Auch wer an der Prüfung vorbei beides setzt, gibt nichts preis.
        w.sql(
            "UPDATE entries SET content_search = 1 WHERE id = ?1",
            secret,
        )
        .await;
        assert!(w.find(bob, "losung").await.is_empty());
        w.sql("UPDATE entries SET content_search = 1 WHERE id = ?1", plain)
            .await;
        assert_eq!(w.find(bob, "losung").await, [plain]);
    }

    #[tokio::test]
    async fn index_follows_every_change() {
        let w = world().await;
        let (anna, team) = (w.anna, w.team);
        let id = w.file(team, "Alt", b"x", with_content()).await;
        w.text(id, "Inhaltswort").await;
        let note =
            w.db.call(move |c| {
                entries::rename(c, anna, id, "Neuer Titel")?.unwrap();
                tags::add(c, anna, id, &["Bleibt".into(), "Geht".into()])?.unwrap();
                tags::remove(c, anna, id, "geht")?.unwrap();
                let n = notes::create(c, anna, team, "Liste", "Milch")?.unwrap();
                notes::update(c, anna, n, 1, "Liste", "Butter")?.unwrap();
                Ok(n)
            })
            .await
            .unwrap();
        assert!(!w.find(anna, "alt").await.is_empty(), "Dateiname bleibt");
        assert_eq!(w.find(anna, "neuer bleibt").await, [id]);
        assert!(w.find(anna, "geht").await.is_empty());
        assert!(w.find(anna, "milch").await.is_empty());
        assert_eq!(w.find(anna, "butter").await, [note]);
        assert_eq!(w.rows().await, (2, 1, 1));
        // Inhaltssuche aus: Text und Index weg.
        w.db.call(move |c| entries::set_content_search(c, anna, id, false))
            .await
            .unwrap()
            .unwrap();
        assert!(w.find(anna, "inhaltswort").await.is_empty());
        assert_eq!(w.rows().await, (2, 0, 1));
        // Ganzer Bereich weg (Kaskade über Einträge, Tags und Notizen).
        w.sql("DELETE FROM spaces WHERE id = ?1", team).await;
        assert_eq!(w.rows().await, (0, 0, 0));
        w.db.call(|c| {
            for t in ["search_entries", "search_texts", "search_notes"] {
                c.execute(
                    &format!("INSERT INTO {t} ({t}) VALUES ('integrity-check')"),
                    [],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn deleted_text_leaves_no_trace_in_the_index() {
        let w = world().await;
        let id = w.file(w.team, "Datei", b"x", with_content()).await;
        w.text(id, "Zebrastreifen").await;
        let traces = || async {
            w.db.call(|c| {
                let mut n = 0;
                let mut stmt = c.prepare("SELECT block FROM search_texts_data")?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    let b: Vec<u8> = r.get(0)?;
                    n += usize::from(b.windows(5).any(|w| w == b"zebra"));
                }
                Ok(n)
            })
            .await
            .unwrap()
        };
        assert_eq!(traces().await, 1);
        w.sql(
            "UPDATE entries SET secret = 1, content_search = 0 WHERE id = ?1",
            id,
        )
        .await;
        assert_eq!(traces().await, 0);
    }

    #[tokio::test]
    async fn best_hits_first_and_pages() {
        let w = world().await;
        let (anna, team) = (w.anna, w.team);
        let (title, tag, body) =
            w.db.call(move |c| {
                let title = notes::create(c, anna, team, "Garten", "-")?.unwrap();
                let tag = notes::create(c, anna, team, "Zwei", "-")?.unwrap();
                tags::add(c, anna, tag, &["Garten".into()])?.unwrap();
                let body = notes::create(c, anna, team, "Drei", "Im Garten")?.unwrap();
                for (id, at) in [(title, 1), (tag, 2), (body, 3)] {
                    c.execute("UPDATE entries SET updated_at = ?2 WHERE id = ?1", [id, at])?;
                }
                for i in 0..PAGE {
                    notes::create(c, anna, team, &format!("Serie {i}"), "-")?.unwrap();
                }
                notes::create(c, anna, team, "Serie Ende", "-")?.unwrap();
                Ok((title, tag, body))
            })
            .await
            .unwrap();
        assert_eq!(w.find(anna, "garten").await, [title, tag, body]);
        let words = parse("serie").unwrap();
        let tagged = Filter {
            tag: Some("GARTEN".into()),
            ..Filter::default()
        };
        let (a, b, tagged) =
            w.db.call(move |c| {
                Ok((
                    run(c, anna, &words, &Filter::default(), 0)?,
                    run(c, anna, &words, &Filter::default(), 1)?,
                    run(c, anna, &[], &tagged, 0)?,
                ))
            })
            .await
            .unwrap();
        assert_eq!((a.hits.len(), a.more), (PAGE, true));
        assert_eq!((b.hits.len(), b.more), (1, false));
        assert_eq!(tagged.hits.iter().map(|h| h.id).collect::<Vec<_>>(), [tag]);
    }

    #[tokio::test]
    async fn filters_only_narrow() {
        let w = world().await;
        let (anna, bob, team, own) = (w.anna, w.bob, w.team, w.own);
        let types = w.db.call(|c| folders::doc_types(c)).await.unwrap();
        let bill = types.iter().find(|t| t.name == "Rechnung").unwrap().id;
        let dated = |date: &str| Details {
            doc_type: Some(bill),
            doc_date: Some(date.into()),
            ..Details::default()
        };
        let old = w.file(team, "strom.txt", b"1", dated("2024-12-31")).await;
        let new = w.file(team, "strom.json", b"2", dated("2025-01-01")).await;
        let private = w
            .file(own, "strom.pdf.txt", b"3", dated("2025-06-01"))
            .await;
        let note =
            w.db.call(move |c| Ok(notes::create(c, anna, team, "Strom", "-")?.unwrap()))
                .await
                .unwrap();
        w.sql("UPDATE entries SET created_by = NULL WHERE id = ?1", old)
            .await;
        let none = Filter::default();
        let run_as = async |user, words: &str, filter: &Filter| {
            let (words, filter) = (parse(words).unwrap(), filter.clone());
            w.db.call(move |c| {
                let mut ids: Vec<_> = run(c, user, &words, &filter, 0)?
                    .hits
                    .iter()
                    .map(|h| h.id)
                    .collect();
                ids.sort_unstable();
                Ok(ids)
            })
            .await
            .unwrap()
        };
        let form = |f| Filter {
            form: Some(f),
            ..none.clone()
        };
        let cases = [
            (form(Form::Note), vec![note]),
            (form(Form::File), vec![old, new, private]),
            (form(Form::Type(FileType::Json)), vec![new]),
            (form(Form::Type(FileType::Text)), vec![old, private]),
            (form(Form::Type(FileType::Image)), vec![]),
            (
                Filter {
                    doc_type: Some(bill),
                    ..none.clone()
                },
                vec![old, new, private],
            ),
            (
                Filter {
                    space: Some(own),
                    ..none.clone()
                },
                vec![private],
            ),
            (
                Filter {
                    person: Some(anna),
                    ..none.clone()
                },
                vec![new, private, note],
            ),
            (
                Filter {
                    from: Some("2025-01-01".into()),
                    to: Some("2025-06-01".into()),
                    ..none.clone()
                },
                vec![new, private],
            ),
            (
                Filter {
                    to: Some("2024-12-31".into()),
                    space: Some(team),
                    ..none.clone()
                },
                vec![old],
            ),
            // Ohne Datum des Dokuments zählt der Tag der Ablage (heute).
            (
                Filter {
                    from: Some("2026-01-01".into()),
                    ..none.clone()
                },
                vec![note],
            ),
        ];
        for (filter, want) in &cases {
            assert_eq!(run_as(anna, "", filter).await, *want, "{filter:?}");
            assert_eq!(run_as(anna, "strom", filter).await, *want, "{filter:?}");
            let shared: Vec<_> = want.iter().copied().filter(|i| *i != private).collect();
            assert_eq!(run_as(bob, "", filter).await, shared, "Bob: {filter:?}");
        }
        assert!(run_as(anna, "", &none).await.is_empty());
    }

    #[tokio::test]
    async fn people_only_from_readable_spaces() {
        let w = world().await;
        let (anna, bob, team, own) = (w.anna, w.bob, w.team, w.own);
        let names = async |user| {
            w.db.call(move |c| choices(c, user))
                .await
                .unwrap()
                .people
                .into_iter()
                .map(|p| p.1)
                .collect::<Vec<_>>()
        };
        w.db.call(move |c| Ok(notes::create(c, anna, own, "Privat", "-")?.unwrap()))
            .await
            .unwrap();
        assert_eq!(names(anna).await, ["Anna"]);
        assert!(names(bob).await.is_empty());
        w.db.call(move |c| Ok(notes::create(c, anna, team, "Team", "-")?.unwrap()))
            .await
            .unwrap();
        assert_eq!(names(bob).await, ["Anna"]);
    }

    #[tokio::test]
    async fn operators_are_plain_text() {
        let w = world().await;
        let (anna, team) = (w.anna, w.team);
        let id = w
            .db
            .call(move |c| Ok(notes::create(c, anna, team, "NEAR und NOT", "a AND b")?.unwrap()))
            .await
            .unwrap();
        assert_eq!(w.find(anna, "NOT near").await, [id]);
        for q in [
            "title:NEAR",
            "NEAR(a b)",
            "a* OR",
            "'; DROP TABLE entries; --",
            "\"\"\"",
            "^x {title}:",
            "%_",
            "कि ก็ 漢字",
            "½ ª",
        ] {
            if parse(q).is_ok() {
                w.find(anna, q).await;
            }
        }
    }

    #[test]
    fn shows_where_it_was_found() {
        let h = Hit {
            id: 1,
            kind: Kind::File,
            title: "a.txt".into(),
            file_name: Some("a.txt".into()),
            sender: Some("Stadtwerke".into()),
            note: Some("Strom <b>".into()),
            doc_type: None,
            doc_date: None,
            space_name: "x".into(),
            private: false,
            updated_at: 0,
            tags: vec![],
            in_content: true,
            body: Some("viel Strom".into()),
        };
        let words = parse("strom txt").unwrap();
        let s = show(&h, &words);
        let labels: Vec<_> = s.found.iter().map(|f| f.0).collect();
        assert_eq!(labels, ["Beschreibung", "Inhalt"]);
        assert!(!s.content_only);
        let s = show(&Hit { body: None, ..h }, &words);
        assert!(s.content_only);
    }
}
