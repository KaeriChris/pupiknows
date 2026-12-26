//! Suchseite: Suchfeld, Treffer mit Fundstellen und Tag-Übersicht, Filter
//! und gespeicherte Ansichten.

use std::{sync::Arc, time::Duration};

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    db::DbError,
    eintrag::space_label,
    entries::Kind,
    folders,
    pages::{self, Layout, Section},
    rules::FileType,
    search::{self, Choices, Filter, Form as Art, Found, Shown},
    session::Current,
    slots::{Slot, Slots},
    spaces, tags, text, token, views,
};

/// Gleichzeitige Suchen insgesamt und je Konto. Jede belegt kurz die
/// Datenbank und rechnet danach Auszüge.
static SLOTS: Slots = Slots::new(4, 2);
/// So lange wartet eine Suche auf einen freien Platz.
const WAIT: Duration = Duration::from_secs(10);

/// Tag mit Adresse und Anzahl (Übersicht).
#[derive(Debug)]
struct TagRow {
    tag: String,
    url: String,
    count: i64,
}

/// Treffer für die Vorlage.
#[derive(Debug)]
struct Row {
    href: String,
    kind: &'static str,
    space: String,
    doc_type: Option<String>,
    date: Option<String>,
    when: String,
    tags: Vec<(String, String)>,
    shown: Shown,
}

/// Ergebnis einer Suche.
#[derive(Debug)]
struct Results {
    rows: Vec<Row>,
    /// Nummer des ersten Treffers.
    first: usize,
    newer: Option<String>,
    older: Option<String>,
    /// Es gäbe mehr, als sich blättern lässt.
    capped: bool,
}

/// Auswahlfeld eines Filters.
#[derive(Debug)]
struct Select {
    name: &'static str,
    label: &'static str,
    /// Wert, Anzeige, gewählt?
    options: Vec<(String, String, bool)>,
}

/// Gespeicherte Ansicht.
#[derive(Debug)]
struct ViewRow {
    id: i64,
    name: String,
    url: String,
}

#[derive(Template)]
#[template(path = "suche.html")]
struct SearchPage {
    layout: Layout,
    csrf: String,
    search: Search,
    selects: Vec<Select>,
    /// Gesetzte Filter: Anzeige und dieselbe Suche ohne ihn.
    active: Vec<(String, String)>,
    error: Option<&'static str>,
    results: Option<Results>,
    tags: Vec<TagRow>,
    views: Vec<ViewRow>,
}

/// Eingaben der Suchseite. Alles Text, damit leere Felder und Unsinn keine
/// Fehlerseite ergeben.
#[derive(Debug, Default, Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    tag: Option<String>,
    art: Option<String>,
    typ: Option<String>,
    bereich: Option<String>,
    person: Option<String>,
    von: Option<String>,
    bis: Option<String>,
    /// Seite ab 1.
    seite: Option<String>,
}

/// Geprüfte Suche: Suchbegriffe wie eingegeben, dazu die Filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Search {
    q: String,
    filter: Filter,
}

fn art_value(a: Art) -> &'static str {
    match a {
        Art::Note => "notiz",
        Art::Card => "karte",
        Art::File => "datei",
        Art::Type(t) => t.as_str(),
    }
}

fn art_label(a: Art) -> &'static str {
    match a {
        Art::Note => "Notiz",
        Art::Card => "Karte",
        Art::File => "Datei",
        Art::Type(t) => t.label(),
    }
}

/// Alle Arten in Anzeigereihenfolge.
fn arts() -> impl Iterator<Item = Art> {
    [Art::Note, Art::Card, Art::File]
        .into_iter()
        .chain(FileType::ALL.into_iter().map(Art::Type))
}

impl Search {
    /// Liest die Eingaben. Unbekannte Werte zählen als nicht gesetzt; ein
    /// falsches Datum ergibt eine Meldung.
    fn parse(input: &SearchQuery) -> (Self, Vec<String>, Option<&'static str>) {
        let id = |s: &Option<String>| s.as_deref()?.parse::<i64>().ok();
        let mut error = None;
        let mut date = |s: &Option<String>| {
            folders::parse_date(s.as_deref().unwrap_or_default()).unwrap_or_else(|_| {
                error = Some("Bitte ein gültiges Datum eingeben.");
                None
            })
        };
        let (from, to) = (date(&input.von), date(&input.bis));
        if from.as_ref().zip(to.as_ref()).is_some_and(|(a, b)| a > b) {
            error = Some("„Von“ liegt nach „Bis“.");
        }
        let tag = input.tag.as_deref().filter(|t| !t.trim().is_empty());
        let filter = Filter {
            tag: tag.and_then(tags::normalize),
            form: input
                .art
                .as_deref()
                .and_then(|s| arts().find(|a| art_value(*a) == s)),
            doc_type: id(&input.typ),
            space: id(&input.bereich),
            person: id(&input.person),
            from,
            to,
            linkable_to: None,
        };
        if tag.is_some() && filter.tag.is_none() {
            error = Some("Bitte nur einen Tag eingeben, höchstens 50 Zeichen und ohne Komma.");
        }
        let raw = input.q.as_deref().unwrap_or_default().trim();
        let words = search::parse(raw).unwrap_or_else(|e| {
            error = Some(e.message());
            Vec::new()
        });
        // Überlanges nicht zurückspiegeln.
        let q = raw.chars().take(search::MAX_QUERY).collect();
        (Self { q, filter }, words, error)
    }

    /// Gesetzte Felder für Formular und Adresse.
    fn fields(&self) -> Vec<(&'static str, String)> {
        let f = &self.filter;
        let id = |i: Option<i64>| i.map(|i| i.to_string());
        [
            ("q", (!self.q.is_empty()).then(|| self.q.clone())),
            ("tag", f.tag.clone()),
            ("art", f.form.map(|a| art_value(a).to_owned())),
            ("typ", id(f.doc_type)),
            ("bereich", id(f.space)),
            ("person", id(f.person)),
            ("von", f.from.clone()),
            ("bis", f.to.clone()),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect()
    }

    /// Die Suche als Adresse ohne Pfad.
    fn query(&self) -> String {
        self.fields()
            .iter()
            .map(|(k, v)| format!("{k}={}", tags::url(v)))
            .collect::<Vec<_>>()
            .join("&")
    }

    /// Adresse einer Seite der Suche (ab 0).
    fn url(&self, page: usize) -> String {
        let mut url = with_query(&self.query());
        if page > 0 {
            url.push_str(&format!("&seite={}", page + 1));
        }
        url
    }

    /// Gesetzte Filter mit Anzeige und der Adresse ohne sie.
    fn active(&self, spaces: &[(i64, String)], choices: &Choices) -> Vec<(String, String)> {
        let f = &self.filter;
        let mut out = Vec::new();
        let mut add = |label: String, change: fn(&mut Filter)| {
            let mut other = self.clone();
            change(&mut other.filter);
            out.push((label, other.url(0)));
        };
        if let Some(t) = &f.tag {
            add(format!("Tag: {t}"), |f| f.tag = None);
        }
        if let Some(a) = f.form {
            add(format!("Art: {}", art_label(a)), |f| f.form = None);
        }
        if let Some(i) = f.doc_type {
            let name = name_of(&choices.doc_types, i);
            add(format!("Dokumentart: {name}"), |f| f.doc_type = None);
        }
        if let Some(i) = f.space {
            add(format!("Bereich: {}", name_of(spaces, i)), |f| {
                f.space = None;
            });
        }
        if let Some(i) = f.person {
            let name = name_of(&choices.people, i);
            add(format!("Angelegt von: {name}"), |f| f.person = None);
        }
        if let Some(d) = &f.from {
            add(format!("ab {}", german_date(d)), |f| f.from = None);
        }
        if let Some(d) = &f.to {
            add(format!("bis {}", german_date(d)), |f| f.to = None);
        }
        out
    }

    /// Auswahlfelder der Filter.
    fn selects(&self, spaces: &[(i64, String)], choices: &Choices) -> Vec<Select> {
        let f = &self.filter;
        let by_id = |name, label, list: &[(i64, String)], chosen: Option<i64>| {
            let mut options: Vec<_> = list
                .iter()
                .map(|(i, n)| (i.to_string(), n.clone(), Some(*i) == chosen))
                .collect();
            // Sonst stünde dort „alle“, obwohl der Filter gilt.
            if let Some(i) = chosen.filter(|i| list.iter().all(|l| l.0 != *i)) {
                options.push((i.to_string(), name_of(list, i), true));
            }
            Select {
                name,
                label,
                options,
            }
        };
        vec![
            Select {
                name: "art",
                label: "Art",
                options: arts()
                    .map(|a| {
                        let chosen = f.form == Some(a);
                        (art_value(a).to_owned(), art_label(a).to_owned(), chosen)
                    })
                    .collect(),
            },
            by_id("typ", "Dokumentart", &choices.doc_types, f.doc_type),
            by_id("bereich", "Bereich", spaces, f.space),
            by_id("person", "Angelegt von", &choices.people, f.person),
        ]
    }
}

/// Name zu einer Nummer. Ob es sie nicht (mehr) gibt oder nur das Recht fehlt,
/// verrät die Antwort nicht.
fn name_of(list: &[(i64, String)], id: i64) -> String {
    list.iter()
        .find(|l| l.0 == id)
        .map_or_else(|| "nicht verfügbar".to_owned(), |l| l.1.clone())
}

fn with_query(query: &str) -> String {
    if query.is_empty() {
        "/suche".to_owned()
    } else {
        format!("/suche?{query}")
    }
}

/// `JJJJ-MM-TT` als `TT.MM.JJJJ`.
pub fn german_date(d: &str) -> String {
    d.rsplit('-').collect::<Vec<_>>().join(".")
}

fn results(found: Found, words: &[String], search: &Search, page: usize) -> Results {
    let last = page + 1 >= search::MAX_PAGE;
    Results {
        first: page * search::PAGE + 1,
        newer: page.checked_sub(1).map(|p| search.url(p)),
        older: (found.more && !last).then(|| search.url(page + 1)),
        capped: found.more && last,
        rows: found
            .hits
            .into_iter()
            .map(|h| Row {
                shown: search::show(&h, words),
                href: match h.kind {
                    Kind::Note => format!("/notiz/{}", h.id),
                    Kind::Card => format!("/karte/{}", h.id),
                    _ => format!("/eintrag/{}", h.id),
                },
                kind: match h.kind {
                    Kind::Note => "Notiz",
                    Kind::File => "Datei",
                    Kind::Card => "Karte",
                    Kind::Mail => "Mail",
                },
                space: space_label(h.private, &h.space_name),
                doc_type: h.doc_type,
                date: h.doc_date.as_deref().map(german_date),
                when: token::format_utc(h.updated_at),
                tags: tags::with_urls(h.tags),
            })
            .collect(),
    }
}

/// Wartet auf einen Platz für eine Suche. `None`: [`busy`] antworten.
pub async fn slot(user: i64) -> Option<Slot> {
    SLOTS.take(user, WAIT).await
}

/// Antwort, wenn kein Platz frei wurde.
pub fn busy(state: &AppState, current: &Current) -> Response {
    pages::error_page(
        state,
        current,
        StatusCode::TOO_MANY_REQUESTS,
        "Bitte kurz warten",
        "Gerade laufen zu viele Suchen. Versuche es gleich noch einmal.",
    )
}

/// Suchseite. Die Eingabe steht in der Adresse, damit „Zurück“ und Lesezeichen
/// gehen; das Protokoll der App enthält sie nicht.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Query(input): Query<SearchQuery>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let page = input
        .seite
        .as_deref()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, search::MAX_PAGE)
        - 1;
    let (search, words, error) = Search::parse(&input);
    let wanted = error.is_none() && (!words.is_empty() || !search.filter.is_empty());
    let Some(slot) = slot(uid).await else {
        return busy(&state, &current);
    };
    let shown = search.clone();
    let res: Result<_, DbError> = async {
        let (found, loaded, words, slot) = db
            .call(move |c| {
                let found = if wanted {
                    Some(search::run(c, uid, &words, &shown.filter, page)?)
                } else {
                    None
                };
                // Die Übersicht hilft nur, solange nichts gesucht ist.
                let all = if wanted {
                    Vec::new()
                } else {
                    tags::overview(c, uid)?
                };
                let spaces: Vec<_> = spaces::list_for(c, uid)?
                    .into_iter()
                    .map(|s| (s.space.id, space_label(s.space.is_private(), &s.space.name)))
                    .collect();
                let loaded = (all, spaces, search::choices(c, uid)?, views::list(c, uid)?);
                // Der Platz wandert mit, damit er auch nach einem Abbruch der
                // Anfrage belegt bleibt, bis die Arbeit wirklich endet.
                Ok((found.map(|f| (f, shown)), loaded, words, slot))
            })
            .await?;
        // Auszüge rechnen, ohne die Datenbank oder andere Anfragen aufzuhalten.
        let results = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            found.map(|(f, search)| results(f, &words, &search, page))
        })
        .await
        .map_err(|e| DbError::Io(std::io::Error::other(e)))?;
        Ok((results, loaded))
    }
    .await;
    let (results, (all, spaces, choices, views)) = match res {
        Ok(v) => v,
        Err(e) => return db_error(&e),
    };
    pages::render_status(
        &SearchPage {
            layout: Layout::new(&state, Some(Section::Suche), &current),
            csrf: current.csrf.clone(),
            selects: search.selects(&spaces, &choices),
            active: search.active(&spaces, &choices),
            search,
            error,
            results,
            tags: all
                .into_iter()
                .map(|c| TagRow {
                    url: tags::url(&c.tag),
                    tag: c.tag,
                    count: c.count,
                })
                .collect(),
            views: views
                .into_iter()
                .map(|v| ViewRow {
                    id: v.id,
                    name: v.name,
                    url: with_query(&v.query),
                })
                .collect(),
        },
        if error.is_some() {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::OK
        },
    )
}

fn db_error(e: &DbError) -> Response {
    tracing::error!(error = %e, "Suche: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// Formular „Ansicht speichern“: Name und die Felder der Suche.
#[derive(Debug, Deserialize)]
pub struct SaveForm {
    csrf: String,
    #[serde(default)]
    name: String,
    #[serde(flatten)]
    search: SearchQuery,
}

/// Speichert die aktuelle Suche als Ansicht.
pub async fn save_view(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<SaveForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let refuse = |message: &str| {
        pages::error_page(
            &state,
            &current,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Ansicht nicht gespeichert",
            message,
        )
    };
    let Some(name) = text::line(&form.name, 1, views::MAX_NAME) else {
        return refuse("Der Name braucht 1 bis 64 Zeichen ohne Steuerzeichen.");
    };
    // Gespeichert wird nur, was die App selbst wieder zusammensetzt.
    let (search, _, error) = Search::parse(&form.search);
    if let Some(e) = error {
        return refuse(e);
    }
    let query = search.query();
    if query.is_empty() {
        return refuse("Bitte erst suchen oder einen Filter setzen.");
    }
    let uid = current.user.id;
    match db.call(move |c| views::save(c, uid, &name, &query)).await {
        Ok(true) => Redirect::to(&search.url(0)).into_response(),
        Ok(false) => refuse("Mehr als 50 Ansichten gehen nicht. Bitte zuerst eine löschen."),
        Err(e) => db_error(&e),
    }
}

/// Formular „Ansicht löschen“.
#[derive(Debug, Deserialize)]
pub struct DeleteForm {
    csrf: String,
}

/// Löscht eine eigene Ansicht.
pub async fn delete_view(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<DeleteForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db.call(move |c| views::delete(c, uid, id)).await {
        Ok(true) => Redirect::to("/suche").into_response(),
        Ok(false) => pages::not_found(State(state), Some(Extension(current))).await,
        Err(e) => db_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(fields: &[(&str, &str)]) -> SearchQuery {
        let get = |k: &str| {
            let found = fields.iter().find(|f| f.0 == k);
            found.map(|f| f.1.to_owned())
        };
        SearchQuery {
            q: get("q"),
            tag: get("tag"),
            art: get("art"),
            typ: get("typ"),
            bereich: get("bereich"),
            person: get("person"),
            von: get("von"),
            bis: get("bis"),
            seite: None,
        }
    }

    #[test]
    fn links_keep_the_whole_search() {
        let all = [
            ("q", "a&b ä"),
            ("tag", "x y"),
            ("art", "pdf"),
            ("typ", "1"),
            ("bereich", "2"),
            ("person", "3"),
            ("von", "2025-01-01"),
            ("bis", "2025-12-31"),
        ];
        let (s, _, error) = Search::parse(&input(&all));
        assert_eq!(error, None);
        assert_eq!(
            s.url(2),
            "/suche?q=a%26b%20%C3%A4&tag=x%20y&art=pdf&typ=1&bereich=2&person=3\
             &von=2025-01-01&bis=2025-12-31&seite=3"
        );
        let again: Vec<_> = s.fields();
        assert!(again.iter().map(|(k, v)| (*k, &**v)).eq(all));
        assert_eq!(Search::default().url(0), "/suche");
        assert_eq!(german_date("2025-03-07"), "07.03.2025");
    }

    #[test]
    fn empty_and_odd_values() {
        let (s, words, error) = Search::parse(&input(&[
            ("q", ""),
            ("tag", " "),
            ("art", "xyz"),
            ("typ", "1 OR 1"),
            ("bereich", ""),
            ("person", "99999999999999999999"),
            ("von", " "),
        ]));
        assert_eq!((s, words.len(), error), (Search::default(), 0, None));
        for bad in [
            ("von", "2025-02-30"),
            ("bis", "gestern"),
            ("tag", "Rechnung, 2025"),
        ] {
            assert!(Search::parse(&input(&[bad])).2.is_some());
        }
        let turned = [("von", "2025-02-01"), ("bis", "2025-01-01")];
        assert!(Search::parse(&input(&turned)).2.is_some());
    }

    #[test]
    fn active_filters_can_be_dropped() {
        let (s, ..) = Search::parse(&input(&[("q", "x"), ("typ", "1"), ("bereich", "7")]));
        let choices = Choices {
            doc_types: vec![(1, "Rechnung".into())],
            people: vec![],
        };
        let want = [
            ("Dokumentart: Rechnung", "/suche?q=x&bereich=7"),
            ("Bereich: nicht verfügbar", "/suche?q=x&typ=1"),
        ];
        let got = s.active(&[(2, "Team".into())], &choices);
        assert!(got.iter().map(|(a, b)| (&**a, &**b)).eq(want));
        let selects = s.selects(&[(2, "Team".into())], &choices);
        let chosen: Vec<_> = selects
            .iter()
            .flat_map(|s| &s.options)
            .filter(|o| o.2)
            .map(|o| &*o.0)
            .collect();
        assert_eq!(chosen, ["1", "7"]);
    }
}
