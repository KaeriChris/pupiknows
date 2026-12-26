//! Suchseite: Suchfeld, Treffer mit Fundstellen und Tag-Übersicht, Filter
//! und gespeicherte Ansichten.
//!
//! Was gesucht wird, steht nie in der Adresse, sonst bliebe es im Verlauf des
//! Browsers und im Protokoll eines Proxys. Eine Suche kommt per Formular, wird
//! kurz gemerkt ([`recent`]) und unter einer zufälligen Kennung gezeigt.

use std::{sync::Arc, time::Duration};

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, Query, State},
    http::{StatusCode, Uri},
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
    recent,
    rules::FileType,
    search::{self, Choices, Filter, Form as Art, Found, Hit, Shown},
    session::Current,
    slots::{Slot, Slots},
    spaces, tags, text, token, views,
};

/// Gleichzeitige Suchen insgesamt und je Konto. Jede belegt kurz die
/// Datenbank und rechnet danach Auszüge.
static SLOTS: Slots = Slots::new(4, 2);
/// So lange wartet eine Suche auf einen freien Platz.
const WAIT: Duration = Duration::from_secs(10);

/// Tag mit Anzahl (Übersicht).
#[derive(Debug)]
struct TagRow {
    tag: String,
    count: i64,
}

/// Treffer für die Vorlage.
#[derive(Debug)]
pub(crate) struct Row {
    pub(crate) href: String,
    pub(crate) kind: &'static str,
    pub(crate) space: String,
    pub(crate) doc_type: Option<String>,
    pub(crate) date: Option<String>,
    pub(crate) when: String,
    pub(crate) tags: Vec<String>,
    pub(crate) shown: Shown,
}

impl Row {
    /// `search`: Kennung der Suche, zu der „Zurück“ führt, oder leer.
    pub(crate) fn new(h: Hit, shown: Shown, search: &str) -> Self {
        let (page, kind) = match h.kind {
            Kind::Note => ("notiz", "Notiz"),
            Kind::Card => ("karte", "Karte"),
            Kind::File => ("eintrag", "Datei"),
            Kind::Mail => ("eintrag", "Mail"),
        };
        Self {
            href: if search.is_empty() {
                format!("/{page}/{}", h.id)
            } else {
                format!("/{page}/{}?suche={search}", h.id)
            },
            kind,
            space: space_label(h.private, &h.space_name),
            doc_type: h.doc_type,
            date: h.doc_date.as_deref().map(german_date),
            when: token::format_utc(h.updated_at),
            tags: h.tags,
            shown,
        }
    }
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
}

#[derive(Template)]
#[template(path = "suche.html")]
struct SearchPage {
    layout: Layout,
    csrf: String,
    search: Search,
    selects: Vec<Select>,
    /// Gesetzte Filter: Anzeige und dieselbe Suche ohne ihn.
    active: Vec<(String, Search)>,
    error: Option<&'static str>,
    results: Option<Results>,
    /// Block „Ähnliche Inhalte“ anbieten?
    similar: bool,
    /// Kennung der gezeigten Suche, sonst leer.
    id: String,
    /// Adresse der Suche davor.
    before: Option<String>,
    tags: Vec<TagRow>,
    views: Vec<ViewRow>,
}

/// Eingaben der Suchseite. Alles Text, damit leere Felder und Unsinn keine
/// Fehlerseite ergeben.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SearchQuery {
    /// Suchbegriffe.
    pub(crate) q: Option<String>,
    tag: Option<String>,
    art: Option<String>,
    typ: Option<String>,
    bereich: Option<String>,
    person: Option<String>,
    von: Option<String>,
    bis: Option<String>,
}

impl SearchQuery {
    /// Kürzt alles auf ein Zeichen mehr als erlaubt: So bleibt „zu lang“
    /// erkennbar, ohne beliebig viel zu merken.
    fn shortened(self) -> Self {
        let cut = |s: Option<String>| {
            s.map(|s| s.chars().take(search::MAX_QUERY + 1).collect::<String>())
        };
        Self {
            q: cut(self.q),
            tag: cut(self.tag),
            art: cut(self.art),
            typ: cut(self.typ),
            bereich: cut(self.bereich),
            person: cut(self.person),
            von: cut(self.von),
            bis: cut(self.bis),
        }
    }
}

impl From<&Search> for SearchQuery {
    fn from(s: &Search) -> Self {
        let mut out = Self::default();
        for (name, value) in s.fields() {
            let field = match name {
                "q" => &mut out.q,
                "tag" => &mut out.tag,
                "art" => &mut out.art,
                "typ" => &mut out.typ,
                "bereich" => &mut out.bereich,
                "person" => &mut out.person,
                "von" => &mut out.von,
                _ => &mut out.bis,
            };
            *field = Some(value);
        }
        out
    }
}

/// Geprüfte Suche: Suchbegriffe wie eingegeben, dazu die Filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Search {
    pub(crate) q: String,
    pub(crate) filter: Filter,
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
    pub(crate) fn parse(input: &SearchQuery) -> (Self, Vec<String>, Option<&'static str>) {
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
            among: None,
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

    /// Gesetzte Felder für Formulare und gespeicherte Ansichten.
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

    /// Die Suche als Text für eine gespeicherte Ansicht.
    fn query(&self) -> String {
        self.fields()
            .iter()
            .map(|(k, v)| format!("{k}={}", tags::url(v)))
            .collect::<Vec<_>>()
            .join("&")
    }

    /// Gesetzte Filter mit Anzeige und der Suche ohne sie.
    fn active(&self, spaces: &[(i64, String)], choices: &Choices) -> Vec<(String, Self)> {
        let f = &self.filter;
        let mut out = Vec::new();
        let mut add = |label: String, change: fn(&mut Filter)| {
            let mut other = self.clone();
            change(&mut other.filter);
            out.push((label, other));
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

/// `JJJJ-MM-TT` als `TT.MM.JJJJ`.
pub fn german_date(d: &str) -> String {
    d.rsplit('-').collect::<Vec<_>>().join(".")
}

fn results(found: Found, words: &[String], id: &str, page: usize) -> Results {
    let last = page + 1 >= search::MAX_PAGE;
    Results {
        first: page * search::PAGE + 1,
        newer: page.checked_sub(1).map(|p| recent::url(id, p + 1)),
        older: (found.more && !last).then(|| recent::url(id, page + 2)),
        capped: found.more && last,
        rows: found
            .hits
            .into_iter()
            .map(|h| {
                let shown = search::show(&h, words);
                Row::new(h, shown, id)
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

/// Merkt eine Suche und leitet zu ihren Treffern weiter.
fn remember(state: &AppState, current: &Current, query: SearchQuery, failed: bool) -> Response {
    match state.recent.push(current.token_hash, query, failed) {
        Ok(id) => Redirect::to(&recent::url(&id, 1)).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Suche: keine Zufallszahlen");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Formular der Suche.
#[derive(Deserialize)]
pub struct SearchForm {
    csrf: String,
    /// Kennung der Suche, von deren Seite das Formular kommt.
    #[serde(default)]
    aus: String,
    #[serde(flatten)]
    search: SearchQuery,
}

/// Nimmt eine Suche an.
pub async fn search(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Form(form): Form<SearchForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    state.recent.opened_from(current.token_hash, &form.aus);
    let (search, _, error) = Search::parse(&form.search);
    if error.is_some() {
        // Wie eingegeben, damit die Seite die Meldung zeigt.
        remember(&state, &current, form.search.shortened(), true)
    } else if search == Search::default() {
        Redirect::to("/suche").into_response()
    } else {
        remember(&state, &current, SearchQuery::from(&search), false)
    }
}

/// Leere Suchseite mit Ansichten und allen Tags.
pub async fn page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
) -> Response {
    show(&state, &current, None).await
}

/// Seite der Treffer.
#[derive(Debug, Deserialize)]
pub struct PageQuery {
    /// Ab 1.
    seite: Option<String>,
}

/// Zeigt eine gemerkte Suche.
pub async fn hits(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<String>,
    Query(p): Query<PageQuery>,
) -> Response {
    let page = p.seite.as_deref().and_then(|s| s.parse::<usize>().ok());
    let page = page.unwrap_or(1).clamp(1, search::MAX_PAGE);
    let Some((query, before)) = state.recent.show(current.token_hash, &id, page) else {
        return pages::error_page(
            &state,
            &current,
            StatusCode::NOT_FOUND,
            "Suche verworfen",
            "Diese Suche ist nicht mehr gemerkt. Bitte suche unter „Suche“ neu.",
        );
    };
    let open = Open {
        id,
        query,
        before,
        page: page - 1,
    };
    show(&state, &current, Some(open)).await
}

/// Gemerkte Suche beim Anzeigen.
struct Open {
    id: String,
    query: SearchQuery,
    before: Option<String>,
    /// Ab 0.
    page: usize,
}

async fn show(state: &AppState, current: &Current, open: Option<Open>) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let Open {
        id,
        query: input,
        before,
        page,
    } = open.unwrap_or_else(|| Open {
        id: String::new(),
        query: SearchQuery::default(),
        before: None,
        page: 0,
    });
    let (search, words, error) = Search::parse(&input);
    let wanted = error.is_none() && (!words.is_empty() || !search.filter.is_empty());
    let Some(slot) = slot(uid).await else {
        return busy(state, current);
    };
    // Nur Filter ohne Suchwort: Da gibt es nichts, dem etwas ähneln könnte.
    let similar = wanted && page == 0 && !words.is_empty() && state.similar();
    let filter = search.filter.clone();
    let for_links = id.clone();
    let res: Result<_, DbError> = async {
        let (found, loaded, words, slot) = db
            .call(move |c| {
                let found = if wanted {
                    Some(search::run(c, uid, &words, &filter, page)?)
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
                Ok((found, loaded, words, slot))
            })
            .await?;
        // Auszüge rechnen, ohne die Datenbank oder andere Anfragen aufzuhalten.
        let results = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            found.map(|f| results(f, &words, &for_links, page))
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
            layout: Layout::new(state, Some(Section::Suche), current),
            csrf: current.csrf.clone(),
            selects: search.selects(&spaces, &choices),
            active: search.active(&spaces, &choices),
            search,
            error,
            results,
            similar,
            id,
            before,
            tags: all
                .into_iter()
                .map(|c| TagRow {
                    tag: c.tag,
                    count: c.count,
                })
                .collect(),
            views: views
                .into_iter()
                .map(|v| ViewRow {
                    id: v.id,
                    name: v.name,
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
    /// Wie in [`SearchForm`].
    #[serde(default)]
    aus: String,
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
    state.recent.opened_from(current.token_hash, &form.aus);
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
        Ok(true) => remember(&state, &current, SearchQuery::from(&search), false),
        Ok(false) => refuse("Mehr als 50 Ansichten gehen nicht. Bitte zuerst eine löschen."),
        Err(e) => db_error(&e),
    }
}

/// Formular „Ansicht öffnen“ oder „Ansicht löschen“.
#[derive(Debug, Deserialize)]
pub struct ViewForm {
    csrf: String,
}

/// Öffnet eine eigene Ansicht.
pub async fn open_view(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<ViewForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let view = match db.call(move |c| views::get(c, uid, id)).await {
        Ok(Some(v)) => v,
        Ok(None) => return pages::not_found(State(state), Some(Extension(current))).await,
        Err(e) => return db_error(&e),
    };
    match stored(&view) {
        Some(q) => remember(&state, &current, q, false),
        None => {
            tracing::error!(id, "Ansicht nicht lesbar");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Liest, was [`Search::query`] geschrieben hat.
fn stored(query: &str) -> Option<SearchQuery> {
    let uri = Uri::builder().path_and_query(format!("/?{query}")).build();
    Some(Query::try_from_uri(&uri.ok()?).ok()?.0)
}

/// Löscht eine eigene Ansicht.
pub async fn delete_view(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<ViewForm>,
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
        }
    }

    #[test]
    fn views_keep_the_whole_search() {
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
        let query = s.query();
        assert_eq!(
            query,
            "q=a%26b%20%C3%A4&tag=x%20y&art=pdf&typ=1&bereich=2&person=3\
             &von=2025-01-01&bis=2025-12-31"
        );
        let read = stored(&query).unwrap();
        assert_eq!(read, SearchQuery::from(&s));
        assert_eq!(Search::parse(&read).0, s, "Ansicht öffnen");
        let again: Vec<_> = s.fields();
        assert!(again.iter().map(|(k, v)| (*k, &**v)).eq(all));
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
            ("Dokumentart: Rechnung", "q=x&bereich=7"),
            ("Bereich: nicht verfügbar", "q=x&typ=1"),
        ];
        let got = s.active(&[(2, "Team".into())], &choices);
        assert!(
            got.iter()
                .map(|(a, b)| (&**a, b.query()))
                .eq(want.map(|(a, b)| (a, b.to_owned())))
        );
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
