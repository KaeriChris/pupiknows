//! Regeln: sortieren und taggen beim einmaligen Lesen.
//!
//! Jede Regel gehört zu einem Bereich und gilt für Dateien, die dort liegen.
//! Bedingungen: Inhalt (ein Wort, alle Wörter, genauer Wortlaut, Regex),
//! Dateityp, Teil des Dateinamens, Teil des Absenders. Alle gesetzten
//! Bedingungen müssen zutreffen. Aktionen: Tags anhängen, Dokumentart setzen.
//! Die Dokumentart setzen Regeln nur, wo die App den Ort bestimmt (kein
//! „Speichern unter“: weder Dokumentart noch freier Ordner gewählt); die Datei
//! wandert dann in den festen Ordner, bei einer Mail samt Anhängen. Wollen
//! Regeln verschiedene Dokumentarten, wird gefragt ([`crate::conflicts`]).
//!
//! Nach dem Hochladen liest der Hilfsprozess jede Datei einmal, wenn eine
//! Regel im Bereich den Inhalt braucht oder bei einer Mail der Absender fehlt.
//! Der Text wird nur hier im Speicher ausgewertet und danach verworfen;
//! gespeichert wird er nur mit Inhaltssuche ([`crate::texts`]). Dateien mit
//! „Ohne Auslesen“ werden nie gelesen und nie von Regeln berührt.
//!
//! Regex nutzt die `regex`-Crate: Laufzeit linear zur Textlänge (kein ReDoS),
//! dazu Größengrenzen für den übersetzten Ausdruck. Der Faktor hängt aber vom
//! Ausdruck ab; deshalb laufen Ausdrücke im Hilfsprozess mit Zeitlimit, und
//! ausgewertet wird immer ohne die Datenbank zu belegen.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use regex::{Regex, RegexBuilder};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Semaphore;

use crate::{
    blobs::Stored,
    conflicts,
    db::{Db, DbError},
    entries,
    extract::{ExtractError, Extractor, Kind as TextKind},
    folders,
    spaces::{self, Denied, Role},
    tags, text,
    texts::{self, Extracted},
    token,
};

/// Höchstzahl Regeln je Bereich.
pub const MAX_PER_SPACE: i64 = 100;
/// Längster Suchbegriff bzw. Ausdruck.
pub const MAX_PATTERN: usize = 500;
/// Längster Name einer Regel.
pub const MAX_NAME: usize = 100;
/// Längster Teil von Dateiname oder Absender.
pub const MAX_PART: usize = 200;
/// Grenze für den übersetzten Ausdruck (Bytes).
const REGEX_SIZE: usize = 1 << 20;
/// Zeit für alle regulären Ausdrücke auf einer Datei; danach werden die
/// übrigen übersprungen. Je Ausdruck gilt zusätzlich das Limit des Hilfsprozesses.
const REGEX_BUDGET: Duration = Duration::from_secs(10);
/// Zeit für die Suche nach zusammengesetzten Begriffen („A-123“) auf einer Datei.
const WORDS_BUDGET: Duration = Duration::from_secs(10);
/// Erreicht ein Ausdruck bei so vielen Dateien das Zeitlimit, läuft die Regel
/// nicht mehr, bis sie jemand speichert.
pub const MAX_SLOW: i64 = 3;
/// So oft wird neu ausgewertet, wenn sich Eintrag oder Regeln währenddessen ändern.
const MAX_TRIES: usize = 3;

/// Gleichzeitige Tests regulärer Ausdrücke.
static TESTS: Semaphore = Semaphore::const_new(2);
/// Immer nur ein Durchgang zur Zeit.
static WORK: Semaphore = Semaphore::const_new(1);

/// Art der Inhaltsbedingung.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    /// Keine Bedingung auf den Inhalt.
    None,
    /// Mindestens eines der Wörter.
    Any,
    /// Alle Wörter, in beliebiger Reihenfolge.
    All,
    /// Genau dieser Wortlaut (Groß/Klein und Leerraum egal).
    Exact,
    /// Regulärer Ausdruck (Groß/Klein egal).
    Regex,
}

impl MatchKind {
    /// Alle Arten in Anzeigereihenfolge.
    pub const ALL: [Self; 5] = [Self::None, Self::Any, Self::All, Self::Exact, Self::Regex];

    /// Wert in DB und Formular.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Any => "any",
            Self::All => "all",
            Self::Exact => "exact",
            Self::Regex => "regex",
        }
    }

    /// Liest den Wert aus DB oder Formular.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// Anzeige.
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Inhalt egal",
            Self::Any => "enthält eines der Wörter",
            Self::All => "enthält alle Wörter",
            Self::Exact => "enthält genau",
            Self::Regex => "passt zum regulären Ausdruck",
        }
    }
}

/// Dateityp als Bedingung.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    /// PDF.
    Pdf,
    /// Text (TXT, Markdown, CSV …).
    Text,
    /// JSON.
    Json,
    /// Outlook-Nachricht.
    Msg,
    /// Bild.
    Image,
}

impl FileType {
    /// Alle Typen in Anzeigereihenfolge.
    pub const ALL: [Self; 5] = [Self::Pdf, Self::Text, Self::Json, Self::Msg, Self::Image];

    /// Wert in DB und Formular.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Text => "text",
            Self::Json => "json",
            Self::Msg => "msg",
            Self::Image => "image",
        }
    }

    /// Liest den Wert aus DB oder Formular.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// Anzeige.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pdf => "PDF",
            Self::Text => "Text",
            Self::Json => "JSON",
            Self::Msg => "Outlook-Nachricht",
            Self::Image => "Bild",
        }
    }

    /// Typ einer Datei, wie ihn Ablage und Ansicht sehen.
    pub fn of(media_type: Option<&str>, file_name: Option<&str>) -> Option<Self> {
        if media_type.is_some_and(|m| m.starts_with("image/")) {
            return Some(Self::Image);
        }
        texts::kind_for(media_type, file_name).map(|k| match k {
            TextKind::Pdf => Self::Pdf,
            TextKind::Text => Self::Text,
            TextKind::Json => Self::Json,
            TextKind::Msg => Self::Msg,
        })
    }
}

/// Inhalt einer Regel (geprüft).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    /// Name.
    pub name: String,
    /// Aktiv?
    pub enabled: bool,
    /// Inhaltsbedingung.
    pub match_kind: MatchKind,
    /// Suchbegriff bzw. Ausdruck (leer bei [`MatchKind::None`]).
    pub pattern: String,
    /// Dateityp.
    pub file_type: Option<FileType>,
    /// Teil des Dateinamens.
    pub name_has: Option<String>,
    /// Teil des Absenders.
    pub sender_has: Option<String>,
    /// Anzuhängende Tags.
    pub add_tags: Vec<String>,
    /// Zu setzende Dokumentart.
    pub doc_type: Option<i64>,
}

/// Warum eine Regel nicht gespeichert wird.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// Name fehlt, zu lang oder mit versteckten Zeichen.
    Name,
    /// Suchbegriff fehlt, ist zu lang oder enthält versteckte Zeichen.
    Pattern,
    /// Suchbegriff eingetragen, aber „Inhalt egal“ gewählt.
    UnusedPattern,
    /// Ausdruck ungültig oder zu groß.
    Regex,
    /// Dateiname- oder Absenderteil ungültig.
    Part,
    /// Tags ungültig.
    Tags,
    /// Unbekannte Art, unbekannter Typ oder unbekannte Dokumentart.
    Choice,
    /// Weder Tags noch Dokumentart.
    NoAction,
    /// Schon [`MAX_PER_SPACE`] Regeln im Bereich.
    TooMany,
}

impl Invalid {
    /// Meldung für das Formular.
    pub fn message(&self) -> &'static str {
        match self {
            Self::Name => "Name: 1 bis 100 Zeichen, ohne Steuerzeichen.",
            Self::Pattern => {
                "Suchbegriff: bei dieser Bedingung nötig, höchstens 500 Zeichen, ohne Steuerzeichen."
            }
            Self::UnusedPattern => {
                "Du hast einen Suchbegriff eingetragen, aber „Inhalt egal“ gewählt. Bitte wähle, wie gesucht wird, oder leere das Feld."
            }
            Self::Regex => {
                "Der reguläre Ausdruck ist ungültig oder zu groß. Rückverweise und Lookaround gibt es nicht."
            }
            Self::Part => "Dateiname und Absender: höchstens 200 Zeichen, ohne Steuerzeichen.",
            Self::Tags => {
                "Tags: höchstens 30, je bis 50 Zeichen, durch Kommas getrennt, ohne Steuerzeichen."
            }
            Self::Choice => "Ungültige Auswahl. Bitte die Seite neu laden.",
            Self::NoAction => "Eine Regel braucht mindestens eine Aktion: Tags oder Dokumentart.",
            Self::TooMany => "Dieser Bereich hat schon 100 Regeln.",
        }
    }
}

/// Formularwerte, ungeprüft.
#[derive(Debug, Clone, Default)]
pub struct Raw<'a> {
    /// Name.
    pub name: &'a str,
    /// Haken „aktiv“.
    pub enabled: bool,
    /// Art der Inhaltsbedingung.
    pub match_kind: &'a str,
    /// Suchbegriff.
    pub pattern: &'a str,
    /// Dateityp (leer: egal).
    pub file_type: &'a str,
    /// Teil des Dateinamens.
    pub name_has: &'a str,
    /// Teil des Absenders.
    pub sender_has: &'a str,
    /// Tags.
    pub add_tags: &'a str,
    /// Dokumentart (leer: keine).
    pub doc_type: &'a str,
}

fn part(raw: &str) -> Result<Option<String>, Invalid> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    text::line(raw, 1, MAX_PART).map(Some).ok_or(Invalid::Part)
}

impl Draft {
    /// Prüft Formularwerte (ohne DB; die Dokumentart prüft [`create`]/[`update`]).
    pub fn check(r: &Raw<'_>) -> Result<Self, Invalid> {
        let name = text::line(r.name, 1, MAX_NAME).ok_or(Invalid::Name)?;
        let match_kind = MatchKind::parse(r.match_kind).ok_or(Invalid::Choice)?;
        let pattern = if match_kind == MatchKind::None {
            // Nicht still wegwerfen, was jemand eingetippt hat.
            if !r.pattern.trim().is_empty() {
                return Err(Invalid::UnusedPattern);
            }
            String::new()
        } else {
            text::line(r.pattern, 1, MAX_PATTERN).ok_or(Invalid::Pattern)?
        };
        if match_kind == MatchKind::Regex {
            compile(&pattern).ok_or(Invalid::Regex)?;
        }
        if matches!(match_kind, MatchKind::Any | MatchKind::All) && terms(&pattern).is_empty() {
            return Err(Invalid::Pattern);
        }
        let file_type = match r.file_type {
            "" => None,
            t => Some(FileType::parse(t).ok_or(Invalid::Choice)?),
        };
        let add_tags = tags::parse_list(r.add_tags).ok_or(Invalid::Tags)?;
        let doc_type = match r.doc_type.trim() {
            "" => None,
            t => Some(
                t.parse::<i64>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or(Invalid::Choice)?,
            ),
        };
        if add_tags.is_empty() && doc_type.is_none() {
            return Err(Invalid::NoAction);
        }
        Ok(Self {
            name,
            enabled: r.enabled,
            match_kind,
            pattern,
            file_type,
            name_has: part(r.name_has)?,
            sender_has: part(r.sender_has)?,
            add_tags,
            doc_type,
        })
    }
}

/// Gespeicherte Regel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// ID.
    pub id: i64,
    /// Bereich.
    pub space_id: i64,
    /// Bei so vielen Dateien war der Ausdruck zu langsam.
    pub slow: i64,
    /// Inhalt.
    pub draft: Draft,
}

/// Übersetzt einen Ausdruck mit Größengrenzen; `None`, wenn ungültig.
pub fn compile(pattern: &str) -> Option<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .multi_line(true)
        .crlf(true)
        .size_limit(REGEX_SIZE)
        .dfa_size_limit(REGEX_SIZE)
        .nest_limit(64)
        .build()
        .ok()
}

/// Wörter in Kleinschreibung: Folgen von Buchstaben und Ziffern.
fn words(text: &str) -> Vec<String> {
    text::nfc(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Begriffe einer Wortliste, getrennt durch Leerraum, Komma oder Semikolon.
/// Ein Begriff mit Sonderzeichen („E-Mail“, „12.05.2026“) ist eine Folge von
/// Wörtern, die so hintereinander im Text stehen muss.
fn terms(pattern: &str) -> Vec<Vec<String>> {
    pattern
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(words)
        .filter(|w| !w.is_empty())
        .collect()
}

fn collapse(text: &str) -> String {
    text::nfc(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Was eine Regel prüft.
#[derive(Debug, Clone, Copy, Default)]
pub struct Input<'a> {
    /// Gelesener Text (`None`: nicht lesbar oder nicht gelesen).
    pub text: Option<&'a str>,
    /// Dateiname.
    pub file_name: Option<&'a str>,
    /// Dateityp.
    pub file_type: Option<FileType>,
    /// Absender.
    pub sender: Option<&'a str>,
}

/// Einmal aufbereiteter Text für alle Regeln eines Eintrags.
struct Prepared<'a> {
    raw: Option<&'a str>,
    words: HashSet<String>,
    /// Alle Wörter der Reihe nach, mit je einem Leerzeichen davor und danach.
    sequence: String,
    collapsed: String,
    start: Instant,
}

impl<'a> Prepared<'a> {
    fn new(text: Option<&'a str>) -> Self {
        let words = text.map(words).unwrap_or_default();
        Self {
            raw: text,
            sequence: format!(" {} ", words.join(" ")),
            words: words.into_iter().collect(),
            collapsed: text.map(collapse).unwrap_or_default(),
            start: Instant::now(),
        }
    }

    /// Kommt der Begriff vor? Zusammengesetzte Begriffe zählen nach Ablauf von
    /// [`WORDS_BUDGET`] als nicht gefunden.
    fn has(&self, term: &[String]) -> bool {
        term.iter().all(|w| self.words.contains(w))
            && (term.len() == 1
                || (self.start.elapsed() < WORDS_BUDGET
                    && self.sequence.contains(&format!(" {} ", term.join(" ")))))
    }
}

/// Ergebnis der Inhaltsbedingung ohne regulären Ausdruck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Content {
    /// Trifft zu (oder keine Bedingung).
    Hit,
    /// Trifft nicht zu.
    Miss,
    /// Es gibt Text, und der Ausdruck entscheidet.
    Regex,
}

/// Ergebnis einer Bedingung (für „Testen“).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// Was geprüft wurde.
    pub what: String,
    /// Trifft zu?
    pub ok: bool,
}

fn contains_ci(hay: Option<&str>, needle: &str) -> bool {
    hay.is_some_and(|h| {
        text::nfc(h)
            .to_lowercase()
            .contains(&text::nfc(needle).to_lowercase())
    })
}

impl Draft {
    /// Inhaltsbedingung, ohne einen regulären Ausdruck auszuführen.
    fn content(&self, text: &Prepared<'_>) -> Content {
        let ok = match self.match_kind {
            MatchKind::None => true,
            _ if text.raw.is_none() => false,
            MatchKind::Any => terms(&self.pattern).iter().any(|t| text.has(t)),
            MatchKind::All => terms(&self.pattern).iter().all(|t| text.has(t)),
            MatchKind::Exact => text.collapsed.contains(&collapse(&self.pattern)),
            MatchKind::Regex => return Content::Regex,
        };
        if ok { Content::Hit } else { Content::Miss }
    }

    /// Passen Dateityp, Dateiname und Absender?
    fn details_match(&self, input: &Input<'_>) -> bool {
        self.file_type.is_none_or(|t| input.file_type == Some(t))
            && self
                .name_has
                .as_ref()
                .is_none_or(|n| contains_ci(input.file_name, n))
            && self
                .sender_has
                .as_ref()
                .is_none_or(|s| contains_ci(input.sender, s))
    }

    /// Probiert die Regel an einem Beispiel aus; der Ausdruck läuft wie sonst im
    /// Hilfsprozess mit Zeitlimit.
    pub async fn test(&self, x: &Extractor, input: &Input<'_>) -> Result<Vec<Check>, ExtractError> {
        let regex = match (self.match_kind, input.text) {
            (MatchKind::Regex, Some(t)) => {
                let _turn = TESTS
                    .acquire()
                    .await
                    .map_err(|e| ExtractError::Failed(e.to_string()))?;
                x.regex_matches(&self.pattern, &text::nfc(t)).await?
            }
            _ => false,
        };
        Ok(self.explain(input, regex))
    }

    /// Bedingungen einzeln; `regex` sagt, ob ein regulärer Ausdruck zutrifft.
    pub(crate) fn explain(&self, input: &Input<'_>, regex: bool) -> Vec<Check> {
        let text = Prepared::new(input.text);
        let mut out = Vec::new();
        if self.match_kind != MatchKind::None {
            let ok = match self.content(&text) {
                Content::Hit => true,
                Content::Miss => false,
                Content::Regex => regex,
            };
            out.push(Check {
                what: format!("Inhalt {} „{}“", self.match_kind.label(), self.pattern),
                ok,
            });
        }
        if let Some(t) = self.file_type {
            out.push(Check {
                what: format!("Dateityp {}", t.label()),
                ok: input.file_type == Some(t),
            });
        }
        if let Some(n) = &self.name_has {
            out.push(Check {
                what: format!("Dateiname enthält „{n}“"),
                ok: contains_ci(input.file_name, n),
            });
        }
        if let Some(s) = &self.sender_has {
            out.push(Check {
                what: format!("Absender enthält „{s}“"),
                ok: contains_ci(input.sender, s),
            });
        }
        out
    }

    /// Passen alle Bedingungen außer dem Inhalt? Ein fehlender Absender einer
    /// Mail zählt als möglich (er kommt erst beim Lesen aus dem Kopf).
    fn could_match(&self, input: &Input<'_>) -> bool {
        if input.sender.is_none() && input.file_type == Some(FileType::Msg) {
            let open = Self {
                sender_has: None,
                ..self.clone()
            };
            return open.details_match(input);
        }
        self.details_match(input)
    }

    /// Ohne jede Bedingung: trifft auf jede Datei zu.
    pub fn is_unconditional(&self) -> bool {
        self.match_kind == MatchKind::None
            && self.file_type.is_none()
            && self.name_has.is_none()
            && self.sender_has.is_none()
    }

    /// Braucht die Regel den Inhalt?
    fn needs_text(&self) -> bool {
        self.match_kind != MatchKind::None
    }
}

/// Liest „Von: …“ aus dem Kopf, wie ihn der Hilfsprozess für Mails liefert.
pub fn mail_sender(text: &str) -> Option<String> {
    let line = text
        .lines()
        .take_while(|l| !l.is_empty())
        .find_map(|l| l.strip_prefix("Von: "))?;
    let short: String = line.chars().take(entries::MAX_SENDER).collect();
    entries::normalize_sender(&short).ok().flatten()
}

// ---------------------------------------------------------------------------
// Speicher

const COLS: &str = "id, space_id, name, enabled, match_kind, pattern, file_type, name_has, \
                    sender_has, add_tags, doc_type_id, slow";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Rule>> {
    let kind: String = r.get(4)?;
    let file_type: Option<String> = r.get(6)?;
    let add_tags: String = r.get(9)?;
    let Some(match_kind) = MatchKind::parse(&kind) else {
        return Ok(None);
    };
    Ok(Some(Rule {
        id: r.get(0)?,
        space_id: r.get(1)?,
        slow: r.get(11)?,
        draft: Draft {
            name: r.get(2)?,
            enabled: r.get(3)?,
            match_kind,
            // Ältere Regeln können noch zerlegte Umlaute enthalten.
            pattern: text::nfc(&r.get::<_, String>(5)?).into_owned(),
            file_type: file_type.as_deref().and_then(FileType::parse),
            name_has: r.get(7)?,
            sender_has: r.get(8)?,
            add_tags: tags::parse_list(&add_tags).unwrap_or_default(),
            doc_type: r.get(10)?,
        },
    }))
}

/// Regeln eines Bereichs; `only_enabled`: nur aktive, die nicht als zu
/// langsam angehalten sind.
fn of_space(c: &Connection, space: i64, only_enabled: bool) -> Result<Vec<Rule>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT {COLS} FROM rules WHERE space_id = ?1 AND (?2 = 0 OR (enabled = 1 AND slow < ?3)) \
         ORDER BY id"
    ))?;
    let rows = stmt.query_map(params![space, only_enabled, MAX_SLOW], row)?;
    let mut out = Vec::new();
    for r in rows {
        if let Some(rule) = r? {
            out.push(rule);
        }
    }
    Ok(out)
}

/// Regeln eines Bereichs (braucht „Verwalten“).
pub fn list(c: &Connection, user: i64, space: i64) -> Result<Result<Vec<Rule>, Denied>, DbError> {
    if let Err(d) = spaces::require(c, user, space, Role::Manage)? {
        return Ok(Err(d));
    }
    Ok(Ok(of_space(c, space, false)?))
}

/// Eine Regel (braucht „Verwalten“ in ihrem Bereich).
pub fn get(c: &Connection, user: i64, id: i64) -> Result<Result<Rule, Denied>, DbError> {
    let rule = c
        .query_row(
            &format!("SELECT {COLS} FROM rules WHERE id = ?1"),
            [id],
            row,
        )
        .optional()?
        .flatten();
    let Some(rule) = rule else {
        return Ok(Err(Denied::NotFound));
    };
    Ok(spaces::require(c, user, rule.space_id, Role::Manage)?.map(|_| rule))
}

fn check_doc_type(c: &Connection, d: &Draft) -> Result<Result<(), Invalid>, DbError> {
    Ok(match folders::check_doc_type(c, d.doc_type)? {
        Ok(()) => Ok(()),
        Err(_) => Err(Invalid::Choice),
    })
}

/// Ergebnis beim Speichern.
pub type Saved = Result<Result<i64, Invalid>, Denied>;

/// Legt eine Regel an.
pub fn create(c: &mut Connection, user: i64, space: i64, d: &Draft) -> Result<Saved, DbError> {
    let tx = c.transaction()?;
    if let Err(e) = spaces::require(&tx, user, space, Role::Manage)? {
        return Ok(Err(e));
    }
    if let Err(i) = check_doc_type(&tx, d)? {
        return Ok(Ok(Err(i)));
    }
    let n: i64 = tx.query_row(
        "SELECT count(*) FROM rules WHERE space_id = ?1",
        [space],
        |r| r.get(0),
    )?;
    if n >= MAX_PER_SPACE {
        return Ok(Ok(Err(Invalid::TooMany)));
    }
    let now = token::now();
    tx.execute(
        "INSERT INTO rules (id, space_id, name, enabled, match_kind, pattern, file_type, name_has, \
         sender_has, add_tags, doc_type_id, created_by, created_at, updated_at) \
         VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'rules'), \
         ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![
            space,
            d.name,
            d.enabled,
            d.match_kind.as_str(),
            d.pattern,
            d.file_type.map(FileType::as_str),
            d.name_has,
            d.sender_has,
            d.add_tags.join(", "),
            d.doc_type,
            user,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Ok(Ok(id)))
}

/// Ändert eine Regel. Offene Fragen, an denen sie beteiligt war, wertet der
/// nächste Durchgang neu aus.
pub fn update(c: &mut Connection, user: i64, id: i64, d: &Draft) -> Result<Saved, DbError> {
    let tx = c.transaction()?;
    let old = match get(&tx, user, id)? {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    if let Err(i) = check_doc_type(&tx, d)? {
        return Ok(Ok(Err(i)));
    }
    tx.execute(
        "UPDATE rules SET name = ?2, enabled = ?3, match_kind = ?4, pattern = ?5, file_type = ?6, \
         name_has = ?7, sender_has = ?8, add_tags = ?9, doc_type_id = ?10, updated_at = ?11, slow = 0 \
         WHERE id = ?1",
        params![
            id,
            d.name,
            d.enabled,
            d.match_kind.as_str(),
            d.pattern,
            d.file_type.map(FileType::as_str),
            d.name_has,
            d.sender_has,
            d.add_tags.join(", "),
            d.doc_type,
            token::now()
        ],
    )?;
    let renamed = Draft {
        name: d.name.clone(),
        ..old.draft
    };
    if renamed != *d {
        conflicts::reopen_for_rule(&tx, id)?;
    }
    tx.commit()?;
    Ok(Ok(Ok(id)))
}

/// Löscht eine Regel; liefert ihren Bereich. Offene Fragen, an denen sie
/// beteiligt war, werden wie bei [`update`] neu ausgewertet.
pub fn delete(c: &mut Connection, user: i64, id: i64) -> Result<Result<i64, Denied>, DbError> {
    let tx = c.transaction()?;
    let rule = match get(&tx, user, id)? {
        Ok(r) => r,
        Err(d) => return Ok(Err(d)),
    };
    conflicts::reopen_for_rule(&tx, id)?;
    tx.execute("DELETE FROM rules WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(Ok(rule.space_id))
}

/// Regeln für alle Dateien eines Bereichs erneut anwenden (braucht
/// „Verwalten“; nie bei „Ohne Auslesen“). Liefert die Zahl der Dateien.
pub fn reapply_space(
    c: &Connection,
    user: i64,
    space: i64,
) -> Result<Result<usize, Denied>, DbError> {
    if let Err(d) = spaces::require(c, user, space, Role::Manage)? {
        return Ok(Err(d));
    }
    let n = c.execute(
        "UPDATE entries SET rules_done = 0, auto_paused = 0 \
         WHERE space_id = ?1 AND kind = 'file' AND secret = 0",
        [space],
    )?;
    Ok(Ok(n))
}

/// Regeln für einen Eintrag erneut anwenden (braucht „Schreiben“). `false`,
/// wenn es keine Datei ist oder sie „Ohne Auslesen“ ist. Mehrfaches Drücken
/// merkt den Eintrag nur einmal vor; ein Durchgang liest ihn höchstens einmal.
pub fn reapply_entry(c: &Connection, user: i64, id: i64) -> Result<Result<bool, Denied>, DbError> {
    let e = match entries::get(c, user, id, Role::Write)? {
        Ok(e) => e,
        Err(d) => return Ok(Err(d)),
    };
    if e.kind != entries::Kind::File || e.secret {
        return Ok(Ok(false));
    }
    // Schon vorgemerkt: nicht noch einmal anstoßen.
    c.execute(
        "UPDATE entries SET rules_done = 0, auto_paused = 0 \
         WHERE id = ?1 AND (rules_done = 1 OR auto_paused = 1)",
        [id],
    )?;
    Ok(Ok(true))
}

// ---------------------------------------------------------------------------
// Anwenden im Hintergrund

/// Offene Datei mit allem, was zum Lesen und Auswerten nötig ist.
struct Job {
    id: i64,
    facts: Facts,
    /// Zu lesen: Datei und Art; `None`, wenn kein Lesen nötig oder möglich.
    read: Option<(Stored, TextKind)>,
    /// Schon gespeicherter Text (Inhaltssuche an).
    stored_text: Option<String>,
}

/// Nächste offene Datei. Die Bereiche kommen reihum dran (`last`: Bereich der
/// vorigen Datei), damit ein großer Bereich die anderen nicht aufhält.
/// Gelesen wird nur, wenn eine Regel den Inhalt braucht oder bei einer Mail
/// der Absender fehlt.
fn next_open(c: &Connection, skip: &[i64], last: i64) -> Result<Option<Job>, DbError> {
    let skip = skip
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    // `skip` besteht nur aus Zahlen aus der DB.
    let row = c
        .query_row(
            &format!(
                "SELECT e.id, b.name, b.sha256, b.size \
                 FROM entries e LEFT JOIN blobs b ON b.id = e.blob_id \
                 WHERE e.rules_done = 0 AND e.kind = 'file' AND e.secret = 0 AND e.auto_paused = 0 \
                 AND e.id NOT IN ({skip}) \
                 ORDER BY e.space_id <= ?1, e.space_id, e.id LIMIT 1"
            ),
            [last],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<Vec<u8>>>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((id, name, sha, size)) = row else {
        return Ok(None);
    };
    let Some(facts) = facts(c, id)? else {
        return Ok(None);
    };
    let kind = texts::kind_for(facts.media_type.as_deref(), facts.file_name.as_deref());
    // Nur lesen, wenn eine Regel den Inhalt braucht und ihre übrigen
    // Bedingungen schon passen, oder bei einer Mail der Absender fehlt.
    let input = Input {
        text: None,
        file_name: facts.file_name.as_deref(),
        file_type: facts.file_type(),
        sender: facts.known_sender(),
    };
    let need = facts
        .rules
        .iter()
        .any(|r| r.draft.needs_text() && r.draft.could_match(&input))
        || (kind == Some(TextKind::Msg) && facts.sender.is_none());
    let stored = match (name, sha, size) {
        (Some(n), Some(s), Some(z)) => match (n.try_into(), s.try_into(), u64::try_from(z)) {
            (Ok(name), Ok(sha256), Ok(size)) => Some(Stored { name, sha256, size }),
            _ => None,
        },
        _ => None,
    };
    let stored_text: Option<String> = if need {
        c.query_row(
            "SELECT t.body FROM texts t JOIN entries e ON e.blob_id = t.blob_id \
             WHERE e.id = ?1 AND e.content_search = 1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .flatten()
    } else {
        None
    };
    let read = match (need && stored_text.is_none(), stored, kind) {
        (true, Some(s), Some(k)) => Some((s, k)),
        _ => None,
    };
    Ok(Some(Job {
        id,
        facts,
        read,
        stored_text,
    }))
}

/// Eintrag und Regeln, wie sie der Auswertung zugrunde liegen. Sind sie beim
/// Speichern nicht mehr dieselben, gilt das Ergebnis nicht.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    space: i64,
    media_type: Option<String>,
    file_name: Option<String>,
    sender: Option<String>,
    /// Anhang: Absender der Nachricht im selben Bereich.
    mail_sender: Option<String>,
    rules: Vec<Rule>,
}

impl Facts {
    fn file_type(&self) -> Option<FileType> {
        FileType::of(self.media_type.as_deref(), self.file_name.as_deref())
    }

    /// Absender, soweit ohne Lesen bekannt. Eine angehängte Nachricht hat einen
    /// eigenen, der erst beim Lesen kommt.
    fn known_sender(&self) -> Option<&str> {
        match (&self.sender, self.file_type()) {
            (None, Some(FileType::Msg)) => None,
            (own, _) => own.as_deref().or(self.mail_sender.as_deref()),
        }
    }
}

/// Lädt, was zur Auswertung nötig ist; `None`, wenn der Eintrag nicht mehr
/// offen ist (gelöscht, erledigt oder „Ohne Auslesen“).
fn facts(c: &Connection, id: i64) -> Result<Option<Facts>, DbError> {
    let row = c
        .query_row(
            "SELECT e.space_id, e.media_type, e.file_name, e.sender, \
               (SELECT p.sender FROM entries p WHERE p.id = e.parent_id \
                AND p.space_id = e.space_id AND p.secret = 0) \
             FROM entries e WHERE e.id = ?1 AND e.kind = 'file' AND e.secret = 0 \
             AND e.auto_paused = 0 AND e.rules_done = 0",
            [id],
            |r| {
                Ok(Facts {
                    space: r.get(0)?,
                    media_type: r.get(1)?,
                    file_name: r.get(2)?,
                    sender: r.get(3)?,
                    mail_sender: r.get(4)?,
                    rules: Vec::new(),
                })
            },
        )
        .optional()?;
    Ok(match row {
        Some(f) => Some(Facts {
            rules: of_space(c, f.space, true)?,
            ..f
        }),
        None => None,
    })
}

/// Ergebnis der Auswertung.
#[derive(Debug, Default)]
struct Verdict {
    /// Zutreffende Regeln, in Reihenfolge.
    hits: Vec<Rule>,
    /// Absender aus dem Kopf einer Mail, wenn am Eintrag keiner steht.
    sender: Option<String>,
    /// Regeln, deren Ausdruck das Zeitlimit erreicht hat.
    too_slow: Vec<i64>,
    /// Regeln, die sich nicht prüfen ließen (Zeitlimit, Lesefehler), obwohl
    /// alles andere passt.
    unsure: Vec<Rule>,
}

/// Inhalt einer Datei für die Auswertung.
#[derive(Debug)]
enum Body {
    /// Gelesen.
    Text(String),
    /// Kein Text nötig oder keiner vorhanden.
    None,
    /// Lesen gescheitert: Inhaltsbedingungen bleiben offen.
    Failed,
}

/// Wertet die Regeln aus, ohne die Datenbank zu belegen: Text und Wörter in
/// einem Blocking-Thread, reguläre Ausdrücke im Hilfsprozess. Ein Ausdruck, der
/// zu lange braucht, zählt als nicht zutreffend; bisher schnelle laufen zuerst,
/// damit langsame ihnen keine Zeit wegnehmen. `None`, wenn der
/// Hilfsprozess nicht startet (später erneut versuchen).
async fn evaluate(x: &Extractor, id: i64, facts: Facts, body: Body) -> Option<Verdict> {
    let prepared = tokio::task::spawn_blocking(move || {
        let failed = matches!(body, Body::Failed);
        let text = match body {
            Body::Text(t) => Some(match text::nfc(&t) {
                Cow::Borrowed(_) => t,
                Cow::Owned(n) => n,
            }),
            Body::None | Body::Failed => None,
        };
        let sender = match (&facts.sender, facts.file_type(), &text) {
            (None, Some(FileType::Msg), Some(t)) => mail_sender(t),
            _ => None,
        };
        let input = Input {
            text: text.as_deref(),
            file_name: facts.file_name.as_deref(),
            file_type: facts.file_type(),
            sender: facts
                .sender
                .as_deref()
                .or(sender.as_deref())
                .or(facts.mail_sender.as_deref()),
        };
        let words = Prepared::new(input.text);
        let mut candidates: Vec<(Rule, bool)> = Vec::new();
        let mut unsure = Vec::new();
        for r in facts.rules.iter().filter(|r| r.draft.details_match(&input)) {
            match r.draft.content(&words) {
                Content::Hit => candidates.push((r.clone(), false)),
                Content::Regex => candidates.push((r.clone(), true)),
                Content::Miss if failed => unsure.push(r.clone()),
                Content::Miss => {}
            }
        }
        candidates.sort_by_key(|(r, regex)| (*regex, r.slow));
        (candidates, unsure, sender, text)
    })
    .await;
    let (candidates, mut unsure, sender, text) = match prepared {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(error = %e, entry = id, "Regeln: Auswertung abgebrochen");
            return Some(Verdict::default());
        }
    };
    let text = text.unwrap_or_default();
    let start = Instant::now();
    let mut hits: Vec<Rule> = Vec::new();
    let mut too_slow = Vec::new();
    for (rule, regex) in candidates {
        if regex {
            if start.elapsed() > REGEX_BUDGET {
                tracing::warn!(
                    entry = id,
                    regel = rule.id,
                    "Regeln: Zeit für diese Datei verbraucht, Ausdruck übersprungen"
                );
                unsure.push(rule);
                continue;
            }
            match x.regex_matches(&rule.draft.pattern, &text).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(ExtractError::Spawn(e)) => {
                    tracing::error!(error = %e, "Regeln: Hilfsprozess nicht startbar");
                    return None;
                }
                Err(e) => {
                    if matches!(e, ExtractError::Timeout) {
                        too_slow.push(rule.id);
                    }
                    tracing::warn!(error = %e, entry = id, regel = rule.id, "Regeln: Ausdruck übersprungen");
                    unsure.push(rule);
                    continue;
                }
            }
        }
        hits.push(rule);
    }
    hits.sort_by_key(|r| r.id);
    Some(Verdict {
        hits,
        sender,
        too_slow,
        unsure,
    })
}

/// Speichert das Ergebnis und markiert den Eintrag als erledigt. `false`, wenn
/// sich Eintrag oder Regeln seit der Auswertung geändert haben; dann bleibt
/// der Eintrag offen.
fn store(c: &mut Connection, id: i64, seen: &Facts, v: &Verdict) -> Result<bool, DbError> {
    let tx = c.transaction()?;
    match facts(&tx, id)? {
        // Inzwischen gelöscht, erledigt oder „Ohne Auslesen“: nichts tun.
        None => {
            mark_done(&tx, id)?;
            tx.commit()?;
            return Ok(true);
        }
        Some(now) if now != *seen => return Ok(false),
        Some(_) => {}
    }
    // Automatische Angabe: Absender einer Mail aus dem Kopf.
    let mut changed = false;
    if let Some(s) = &v.sender {
        changed |= tx.execute(
            "UPDATE entries SET sender = ?2 WHERE id = ?1 AND sender IS NULL",
            params![id, s],
        )? > 0;
    }
    let mut new_tags: Vec<String> = Vec::new();
    for t in v.hits.iter().flat_map(|r| &r.draft.add_tags) {
        if !new_tags.iter().any(|n| tags::key(n) == tags::key(t)) {
            new_tags.push(t.clone());
        }
    }
    changed |= tags::add_all(&tx, id, &new_tags)? > 0;
    changed |= choose_doc_type(&tx, id, v)?;
    if changed {
        tx.execute(
            "UPDATE entries SET updated_at = ?2 WHERE id = ?1",
            params![id, token::now()],
        )?;
    }
    mark_done(&tx, id)?;
    tx.commit()?;
    Ok(true)
}

/// Setzt die Dokumentart der zutreffenden Regeln, wenn die App den Ort
/// bestimmt. Sind es verschiedene, bleibt der Eintrag liegen und die Frage wird
/// vermerkt. Regeln, die sich nicht prüfen ließen, zählen dabei als möglich,
/// damit ein Zeitlimit keinen Widerspruch verdeckt. `true`, wenn der Eintrag
/// eingeordnet wurde.
fn choose_doc_type(c: &Connection, id: i64, v: &Verdict) -> Result<bool, DbError> {
    let setting = |rules: &[Rule]| -> Vec<(i64, i64)> {
        rules
            .iter()
            .filter_map(|r| r.draft.doc_type.map(|t| (r.id, t)))
            .collect()
    };
    let (hits, unsure) = (setting(&v.hits), setting(&v.unsure));
    let Some((_, first)) = hits.first() else {
        // Eine offene Frage bleibt, wenn nur die Prüfung gescheitert ist.
        if unsure.is_empty() {
            conflicts::clear(c, id)?;
        }
        return Ok(false);
    };
    conflicts::clear(c, id)?;
    if hits.iter().chain(&unsure).all(|(_, t)| t == first) {
        return file_as(c, id, *first);
    }
    if place_by_app(c, id)?.is_some() {
        let rules: Vec<i64> = hits.iter().chain(&unsure).map(|(r, _)| *r).collect();
        conflicts::record(c, id, &rules)?;
    }
    Ok(false)
}

/// Ort eines Eintrags, den die App bestimmt.
struct AppPlace {
    space: i64,
    folder: Option<i64>,
    filed: bool,
    year: i64,
    user: Option<i64>,
}

/// Ort des Eintrags, wenn ihn die App bestimmt: keine Dokumentart gewählt und
/// kein freier Ordner („Speichern unter“). `None` auch bei „Ohne Auslesen“.
fn place_by_app(c: &Connection, id: i64) -> Result<Option<AppPlace>, DbError> {
    let row = c
        .query_row(
            "SELECT space_id, folder_id, filed_at IS NOT NULL, doc_date, created_at, created_by \
             FROM entries WHERE id = ?1 AND kind = 'file' AND secret = 0 AND doc_type_id IS NULL",
            [id],
            |r| {
                Ok((
                    AppPlace {
                        space: r.get(0)?,
                        folder: r.get(1)?,
                        filed: r.get(2)?,
                        year: 0,
                        user: r.get(5)?,
                    },
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((mut p, date, created)) = row else {
        return Ok(None);
    };
    if let Some(f) = p.folder
        && folders::load_in(c, p.space, f)?.is_none_or(|f| f.is_free())
    {
        return Ok(None);
    }
    p.year = folders::filing_year(c, date.as_deref(), p.folder, created)?;
    Ok(Some(p))
}

/// Setzen Regeln bei diesem Eintrag noch die Dokumentart?
pub fn sets_doc_type(c: &Connection, id: i64) -> Result<bool, DbError> {
    Ok(place_by_app(c, id)?.is_some())
}

/// Ordnet einen Eintrag nach einer Regel ein: Dokumentart setzen und in deren
/// festen Ordner legen. Anhänge einer Nachricht ziehen mit, solange sie noch
/// am selben Ort liegen. `false`, wenn der Ort selbst gewählt wurde.
pub fn file_as(c: &Connection, id: i64, doc_type: i64) -> Result<bool, DbError> {
    let Some(p) = place_by_app(c, id)? else {
        return Ok(false);
    };
    if folders::check_doc_type(c, Some(doc_type))?.is_err() {
        return Ok(false);
    }
    let parts = {
        let mut stmt = c.prepare(
            "SELECT id FROM entries WHERE parent_id = ?1 AND space_id = ?2 AND auto_paused = 0 \
             AND folder_id IS ?3 AND (filed_at IS NOT NULL) = ?4 ORDER BY id",
        )?;
        stmt.query_map(params![id, p.space, p.folder, p.filed], |r| {
            r.get::<_, i64>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    put(c, id, &p, doc_type)?;
    for part in parts {
        // Das Jahr richtet sich nach dem Datum des Anhangs, falls er eines hat.
        if let Some(own) = place_by_app(c, part)? {
            put(c, part, &own, doc_type)?;
        }
    }
    Ok(true)
}

/// Setzt Dokumentart und festen Ordner eines Eintrags.
fn put(c: &Connection, id: i64, p: &AppPlace, doc_type: i64) -> Result<(), DbError> {
    let leaf = folders::fixed_leaf(c, p.space, Some(doc_type), p.year, p.user)?;
    c.execute(
        "UPDATE entries SET doc_type_id = ?2, folder_id = ?3, updated_at = ?4, \
         filed_at = coalesce(filed_at, ?4) WHERE id = ?1",
        params![id, doc_type, leaf, token::now()],
    )?;
    Ok(())
}

/// Noch offen und nicht „Ohne Auslesen“? Sonst als erledigt vermerken.
fn still_open(c: &Connection, id: i64) -> Result<bool, DbError> {
    let open = c
        .query_row(
            "SELECT 1 FROM entries WHERE id = ?1 AND secret = 0 AND auto_paused = 0 AND rules_done = 0",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !open {
        mark_done(c, id)?;
    }
    Ok(open)
}

fn mark_done(c: &Connection, id: i64) -> Result<(), DbError> {
    c.execute("UPDATE entries SET rules_done = 1 WHERE id = ?1", [id])?;
    Ok(())
}

/// Ergebnis von [`apply_to`].
enum Applied {
    /// Erledigt.
    Done,
    /// Eintrag oder Regeln haben sich währenddessen geändert.
    Changed,
    /// Hilfsprozess nicht startbar: später erneut.
    Retry,
}

/// Wertet die Regeln für einen Eintrag aus und speichert das Ergebnis.
async fn apply_to(
    db: &Db,
    x: &Extractor,
    id: i64,
    seen: Facts,
    body: Body,
) -> Result<Applied, DbError> {
    let Some(verdict) = evaluate(x, id, seen.clone(), body).await else {
        return Ok(Applied::Retry);
    };
    db.call(move |c| {
        let stored = store(c, id, &seen, &verdict)?;
        // Nach dem Vergleich in `store`, denn das ändert die Regeln.
        for rule in &verdict.too_slow {
            c.execute("UPDATE rules SET slow = slow + 1 WHERE id = ?1", [rule])?;
        }
        Ok(if stored {
            Applied::Done
        } else {
            Applied::Changed
        })
    })
    .await
}

/// Startet einen Durchgang im Hintergrund.
pub fn apply_later(db: Db, x: Extractor) {
    tokio::spawn(async move {
        apply(&db, &x).await;
    });
}

/// Wendet Regeln auf alle offenen Dateien an; liefert die Zahl der Dateien.
pub async fn apply(db: &Db, x: &Extractor) -> usize {
    let Ok(_turn) = WORK.acquire().await else {
        return 0;
    };
    let mut skip: Vec<i64> = Vec::new();
    let mut changed: HashMap<i64, usize> = HashMap::new();
    let mut last = 0;
    let mut count = 0;
    loop {
        let s = skip.clone();
        let job = match db.call(move |c| next_open(c, &s, last)).await {
            Ok(Some(j)) => j,
            Ok(None) => break,
            Err(e) => {
                tracing::error!(error = %e, "Regeln: DB-Fehler");
                break;
            }
        };
        let id = job.id;
        last = job.facts.space;
        // Einmal lesen; der Text lebt nur bis zum Ende dieses Schritts.
        let body = match (job.stored_text, job.read) {
            (Some(t), _) => Body::Text(t),
            (None, Some((stored, kind))) => {
                // Kurz vor dem Lesen noch einmal: inzwischen „Ohne Auslesen“?
                match db.call(move |c| still_open(c, id)).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        tracing::error!(error = %e, "Regeln: DB-Fehler");
                        break;
                    }
                }
                match texts::run(db, x, &stored, kind).await {
                    Extracted::Done(t) => Body::Text(t),
                    Extracted::Impossible => Body::None,
                    Extracted::Retry => break,
                    // Lesefehler oder Zeitlimit: einmal ist einmal. Regeln ohne
                    // Inhalt laufen trotzdem; erneut nur auf Knopfdruck.
                    Extracted::Skip => {
                        tracing::warn!(entry = id, "Regeln: Datei nicht gelesen");
                        Body::Failed
                    }
                }
            }
            (None, None) => Body::None,
        };
        match apply_to(db, x, id, job.facts, body).await {
            Ok(Applied::Done) => count += 1,
            // Von vorn, denn jetzt kann der Inhalt nötig sein. Ändert sich
            // ständig etwas: offen lassen bis zum nächsten Durchgang.
            Ok(Applied::Changed) => {
                let n = changed.entry(id).or_default();
                *n += 1;
                if *n >= MAX_TRIES {
                    skip.push(id);
                }
            }
            Ok(Applied::Retry) => break,
            Err(e) => {
                // Nicht endlos neu lesen: als erledigt vermerken, erneut nur auf Knopfdruck.
                tracing::error!(error = %e, entry = id, "Regeln: Anwenden fehlgeschlagen");
                let _ = db.call(move |c| mark_done(c, id)).await;
                skip.push(id);
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entries::{Details, NewFile, store_file},
        keys::MasterKey,
        users,
    };

    fn raw<'a>(kind: &'a str, pattern: &'a str) -> Raw<'a> {
        Raw {
            name: "Strom",
            enabled: true,
            match_kind: kind,
            pattern,
            add_tags: "Strom",
            ..Raw::default()
        }
    }

    fn hit(d: &Draft, input: &Input<'_>) -> bool {
        let regex = d.match_kind == MatchKind::Regex
            && input
                .text
                .is_some_and(|t| compile(&d.pattern).unwrap().is_match(t));
        d.explain(input, regex).iter().all(|c| c.ok)
    }

    #[test]
    fn conditions() {
        let text = Input {
            text: Some("Ihre Stromrechnung\nVerbrauch: 4711 kWh,  Abschlag Dezember"),
            file_name: Some("Rechnung-2025.PDF"),
            file_type: Some(FileType::Pdf),
            sender: Some("Stadtwerke Musterstadt"),
        };
        let d = |k, p| Draft::check(&raw(k, p)).unwrap();
        assert!(hit(&d("any", "Gas kWh"), &text));
        assert!(!hit(&d("any", "Gas Wasser"), &text));
        // Ganze Wörter: „Strom“ steckt nur in „Stromrechnung“.
        assert!(!hit(&d("any", "strom"), &text));
        assert!(hit(&d("all", "ABSCHLAG, kwh"), &text));
        assert!(!hit(&d("all", "Abschlag Gas"), &text));
        assert!(!hit(&d("exact", "kwh abschlag"), &text));
        assert!(hit(&d("exact", "kWh, abschlag dezember"), &text));
        assert!(hit(&d("regex", r"^verbrauch"), &text), "^ gilt je Zeile");
        assert!(hit(&d("regex", r"verbrauch:\s*\d{4}"), &text));
        assert!(!hit(&d("regex", r"^\d+$"), &text));
        assert!(hit(&d("none", ""), &text));
        // Ohne Text trifft eine Inhaltsbedingung nie zu.
        let empty = Input { text: None, ..text };
        assert!(!hit(&d("any", "kWh"), &empty));
        assert!(hit(&d("none", ""), &empty));

        let mut full = d("none", "");
        full.file_type = Some(FileType::Pdf);
        full.name_has = Some("rechnung".into());
        full.sender_has = Some("STADTWERKE".into());
        assert!(hit(&full, &text));
        full.file_type = Some(FileType::Msg);
        assert!(!hit(&full, &text));
    }

    #[test]
    fn compound_terms_and_decomposed_umlauts() {
        let d = |k, p| Draft::check(&raw(k, p)).unwrap();
        let t = |s| Input {
            text: Some(s),
            ..Input::default()
        };
        let stray = t("Artikel e und Hausnummer 123, am 12. Mai 2026");
        for p in ["E-Mail", "A-123", "12.05.2026"] {
            assert!(!hit(&d("any", p), &stray), "{p}");
            assert!(!hit(&d("all", p), &stray), "{p}");
        }
        assert!(hit(&d("any", "Gas; E-Mail"), &t("per e-mail.")));
        assert!(hit(
            &d("all", "A-123 12.05.2026"),
            &t("12.05.2026: (A-123)")
        ));
        assert!(!hit(&d("any", "A-123"), &t("BA-1234")));
        assert!(hit(&d("all", "Müller & Co"), &t("Co. Müller")));

        // Zerlegte Umlaute, wie sie vom Mac und aus PDFs kommen.
        let mac = Input {
            text: Some("Fu\u{308}r Frau Mu\u{308}ller"),
            file_name: Some("Mu\u{308}ller.pdf"),
            ..Input::default()
        };
        assert!(hit(&d("any", "müller"), &mac));
        assert!(hit(&d("exact", "für frau"), &mac));
        assert!(hit(&d("any", "Mu\u{308}ller"), &t("Müller")));
        let mut n = d("none", "");
        n.name_has = Some("müller".into());
        assert!(hit(&n, &mac));
    }

    #[test]
    fn reads_only_when_a_rule_could_apply() {
        let mut d = Draft::check(&raw("any", "kWh")).unwrap();
        d.file_type = Some(FileType::Pdf);
        let txt = Input {
            file_name: Some("a.txt"),
            file_type: Some(FileType::Text),
            ..Input::default()
        };
        let pdf = Input {
            file_type: Some(FileType::Pdf),
            ..txt
        };
        assert!(!d.could_match(&txt));
        assert!(d.could_match(&pdf));
        // Absender fehlt bei einer Mail noch: erst lesen, dann entscheiden.
        let mut m = Draft::check(&raw("any", "kWh")).unwrap();
        m.sender_has = Some("Stadtwerke".into());
        let mail = Input {
            file_type: Some(FileType::Msg),
            ..Input::default()
        };
        assert!(m.could_match(&mail));
        assert!(!m.could_match(&txt));
    }

    #[test]
    fn validation() {
        assert_eq!(Draft::check(&raw("any", " ")), Err(Invalid::Pattern));
        assert_eq!(Draft::check(&raw("any", "--")), Err(Invalid::Pattern));
        assert_eq!(Draft::check(&raw("regex", "(a")), Err(Invalid::Regex));
        assert_eq!(Draft::check(&raw("regex", r"(a)\1")), Err(Invalid::Regex));
        assert_eq!(
            Draft::check(&raw("regex", "a{100000}")),
            Err(Invalid::Regex)
        );
        assert_eq!(Draft::check(&raw("bogus", "x")), Err(Invalid::Choice));
        assert_eq!(
            Draft::check(&Raw {
                add_tags: "",
                ..raw("any", "x")
            }),
            Err(Invalid::NoAction)
        );
        assert_eq!(
            Draft::check(&Raw {
                add_tags: "a\u{200b}b",
                ..raw("any", "x")
            }),
            Err(Invalid::Tags)
        );
        assert_eq!(
            Draft::check(&Raw {
                name: "",
                ..raw("any", "x")
            }),
            Err(Invalid::Name)
        );
        assert_eq!(
            Draft::check(&Raw {
                file_type: "exe",
                ..raw("any", "x")
            }),
            Err(Invalid::Choice)
        );
        assert_eq!(
            Draft::check(&raw("none", "Strom")),
            Err(Invalid::UnusedPattern)
        );
        let mut every = Draft::check(&raw("none", " ")).unwrap();
        assert_eq!(every.pattern, "");
        assert!(every.is_unconditional());
        every.name_has = Some("x".into());
        assert!(!every.is_unconditional());
        assert!(!Draft::check(&raw("any", "x")).unwrap().is_unconditional());
    }

    #[test]
    fn sender_from_mail_head() {
        assert_eq!(
            mail_sender("Betreff: Hallo\nVon: Bob <bob@example.org>\n\nVon: falsch"),
            Some("Bob <bob@example.org>".into())
        );
        assert_eq!(mail_sender("Betreff: x\n\nVon: im Text"), None);
        assert_eq!(
            mail_sender(&format!("Von: {}", "x".repeat(500))).map(|s| s.chars().count()),
            Some(entries::MAX_SENDER)
        );
    }

    #[tokio::test]
    async fn applies_on_upload_never_on_secret() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        let (anna, bob, space, invoice) = db
            .call(|c| {
                let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
                let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
                let space = spaces::create_shared(c, anna, "Haus")?.unwrap();
                spaces::change_member(c, space, spaces::Change::Add(bob, Role::Write))?.unwrap();
                let invoice: i64 = c.query_row(
                    "SELECT id FROM doc_types WHERE name = 'Rechnung'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((anna, bob, space, invoice))
            })
            .await
            .unwrap();
        // Nur Verwalter legen Regeln an.
        let rule = Draft {
            doc_type: Some(invoice),
            ..Draft::check(&Raw {
                add_tags: "Strom, Haus",
                ..raw("all", "kWh Abschlag")
            })
            .unwrap()
        };
        let (denied, created) = db
            .call({
                let rule = rule.clone();
                move |c| {
                    Ok((
                        create(c, bob, space, &rule)?,
                        create(c, anna, space, &rule)?,
                    ))
                }
            })
            .await
            .unwrap();
        assert_eq!(denied, Err(Denied::Forbidden));
        assert!(matches!(created, Ok(Ok(_))));

        let x = crate::extract::tests::extractor();
        let add = |name: &'static str, data: &'static [u8], secret: bool| {
            let db = db.clone();
            async move {
                let f = NewFile {
                    space_id: space,
                    title: name.into(),
                    file_name: Some(name.into()),
                    media_type: None,
                    place: Some(Details {
                        secret,
                        ..Details::default()
                    }),
                    parent: None,
                };
                store_file(&db, bob, f, data, 100_000)
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }
        };
        let hit = add("strom.txt", b"Verbrauch 4711 kWh, Abschlag 80 EUR", false).await;
        let miss = add("gas.txt", b"Gas: 1200 kWh", false).await;
        let secret = add("geheim.txt", b"Verbrauch 4711 kWh, Abschlag 80 EUR", true).await;
        assert_eq!(
            apply(&db, &x).await,
            2,
            "„Ohne Auslesen“ wird nicht angefasst"
        );
        let state = |id| {
            let db = db.clone();
            async move {
                db.call(move |c| {
                    let e = entries::get(c, anna, id, Role::Read)?.unwrap();
                    let texts: i64 = c.query_row("SELECT count(*) FROM texts", [], |r| r.get(0))?;
                    Ok((tags::of_entry(c, id)?, e.doc_type_id, e.folder_id, texts))
                })
                .await
                .unwrap()
            }
        };
        let (t, ty, folder, texts) = state(hit).await;
        assert_eq!(t, vec!["Haus", "Strom"]);
        assert_eq!(ty, Some(invoice));
        assert_eq!(texts, 0, "Text wird nach dem Lesen verworfen");
        let expected = db
            .call(move |c| {
                folders::find_leaf(c, space, Some(invoice), {
                    let now = token::now();
                    folders::year_of(None, now)
                })
            })
            .await
            .unwrap();
        assert_eq!(
            Some(folder),
            expected,
            "in den festen Ordner der Dokumentart"
        );
        assert_eq!(state(miss).await.0, Vec::<String>::new());
        assert_eq!(state(miss).await.1, None);
        assert_eq!(state(secret).await.0, Vec::<String>::new());

        // Erneut anwenden: nur Verwalter für den Bereich, nie bei „Ohne Auslesen“.
        let (denied, n) = db
            .call(move |c| {
                Ok((
                    reapply_space(c, bob, space)?,
                    reapply_space(c, anna, space)?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(denied, Err(Denied::Forbidden));
        assert_eq!(n, Ok(2));
        assert_eq!(apply(&db, &x).await, 2);
        assert_eq!(state(hit).await.0, vec!["Haus", "Strom"], "nichts doppelt");
        let secret_again = db
            .call(move |c| reapply_entry(c, anna, secret))
            .await
            .unwrap();
        assert_eq!(secret_again, Ok(false));
    }

    /// Konto mit privatem Bereich, darin eine Textdatei und Regeln.
    async fn private_file(db: &Db, data: Vec<u8>, rules: Vec<Draft>) -> (i64, i64) {
        let (user, space) = db
            .call(move |c| {
                let u = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
                let s: i64 = c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [u],
                    |r| r.get(0),
                )?;
                for d in &rules {
                    create(c, u, s, d)?.unwrap().unwrap();
                }
                Ok((u, s))
            })
            .await
            .unwrap();
        let f = NewFile {
            space_id: space,
            title: "a.txt".into(),
            file_name: Some("a.txt".into()),
            media_type: None,
            place: Some(Details::default()),
            parent: None,
        };
        let id = store_file(db, user, f, &data[..], 100_000_000)
            .await
            .unwrap()
            .unwrap()
            .id;
        (space, id)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expensive_regex_blocks_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        // 4 MiB aus scheinbar zufälligen a und b (Xorshift).
        let mut n = 0x9E37_79B9_u32;
        let data: Vec<u8> = (0..4 * 1024 * 1024)
            .map(|_| {
                n ^= n << 13;
                n ^= n >> 17;
                n ^= n << 5;
                if n & 1 == 0 { b'a' } else { b'b' }
            })
            .collect();
        let slow = Draft::check(&raw("regex", "a[ab]{900}c")).unwrap();
        let good = Draft::check(&Raw {
            add_tags: "Gut",
            ..raw("regex", "^[ab]")
        })
        .unwrap();
        let (space, id) = private_file(&db, data, vec![slow, good]).await;
        let x = crate::extract::tests::extractor();
        let run = tokio::spawn({
            let db = db.clone();
            async move { apply(&db, &x).await }
        });
        let mut worst = Duration::ZERO;
        while !run.is_finished() {
            let t = Instant::now();
            assert!(db.ping().await);
            worst = worst.max(t.elapsed());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(run.await.unwrap(), 1);
        assert!(worst < Duration::from_secs(1), "DB belegt: {worst:?}");
        let (tags, open) = db
            .call(move |c| Ok((tags::of_entry(c, id)?, still_open(c, id)?)))
            .await
            .unwrap();
        // Nach drei Dateien läuft der langsame Ausdruck nicht mehr mit.
        let (slow, active) = db
            .call(move |c| {
                let slow = of_space(c, space, false)?.first().unwrap().slow;
                c.execute("UPDATE rules SET slow = ?1 WHERE slow > 0", [MAX_SLOW])?;
                Ok((slow, of_space(c, space, true)?.len()))
            })
            .await
            .unwrap();
        assert_eq!((slow, active), (1, 1));
        assert_eq!(tags, vec!["Gut"], "die übrigen Regeln gelten trotzdem");
        assert!(!open, "erledigt, kein Neustart von vorn");
    }

    #[tokio::test]
    async fn stale_result_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        let rule = Draft::check(&raw("none", "")).unwrap();
        let (_, id) = private_file(&db, b"x".to_vec(), vec![rule]).await;
        let x = crate::extract::tests::extractor();
        let seen = db.call(move |c| facts(c, id)).await.unwrap().unwrap();
        let v = evaluate(&x, id, seen.clone(), Body::None).await.unwrap();
        assert_eq!(v.hits.len(), 1);
        db.call(|c| Ok(c.execute("UPDATE rules SET enabled = 0", [])?))
            .await
            .unwrap();
        let (stored, tags, open) = db
            .call(move |c| {
                Ok((
                    store(c, id, &seen, &v)?,
                    tags::of_entry(c, id)?,
                    still_open(c, id)?,
                ))
            })
            .await
            .unwrap();
        assert!(!stored && tags.is_empty() && open);
    }

    #[tokio::test]
    async fn unchecked_rules_do_not_hide_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        let types: Vec<i64> = db
            .call(|c| Ok(folders::doc_types(c)?.iter().map(|t| t.id).collect()))
            .await
            .unwrap();
        let sure = Draft {
            doc_type: Some(types[0]),
            ..Draft::check(&raw("none", "")).unwrap()
        };
        let text = Draft {
            doc_type: Some(types[1]),
            ..Draft::check(&raw("any", "kWh")).unwrap()
        };
        let (_, id) = private_file(&db, b"x".to_vec(), vec![sure, text]).await;
        let x = crate::extract::tests::extractor();
        let run = |body| {
            let (db, x) = (db.clone(), &x);
            async move {
                let seen = db
                    .call(move |c| {
                        c.execute("UPDATE entries SET rules_done = 0", [])?;
                        facts(c, id)
                    })
                    .await
                    .unwrap()
                    .unwrap();
                let v = evaluate(x, id, seen.clone(), body).await.unwrap();
                db.call(move |c| {
                    store(c, id, &seen, &v)?;
                    Ok((
                        conflicts::choices(c, id)?.len(),
                        place_by_app(c, id)?.is_some(),
                    ))
                })
                .await
                .unwrap()
            }
        };
        assert_eq!(run(Body::Failed).await, (2, true), "fragen statt raten");
        // Trifft gar nichts sicher zu, bleibt die offene Frage bestehen.
        db.call(|c| {
            Ok(c.execute(
                "UPDATE rules SET name_has = 'nie' WHERE match_kind = 'none'",
                [],
            )?)
        })
        .await
        .unwrap();
        assert_eq!(run(Body::Failed).await, (2, true));
        db.call(|c| Ok(c.execute("UPDATE rules SET name_has = NULL", [])?))
            .await
            .unwrap();
        assert_eq!(run(Body::None).await, (0, false), "eindeutig: eingeordnet");
    }
}
