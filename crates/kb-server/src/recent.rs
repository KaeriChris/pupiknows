//! Die letzten Suchen einer Sitzung, damit „Zurück zur Suche“ geht, ohne dass
//! Suchwörter in der Adresse (und so im Browserverlauf) stehen.
//!
//! Nur im Arbeitsspeicher: höchstens [`STEPS`] je Sitzung. Alles ist weg nach
//! dem Abmelden, nach [`KEEP`] ohne Benutzung und sobald die Person den Weg aus
//! Suche und geöffneten Einträgen verlässt (siehe [`on_the_way`]).

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use crate::{app::AppState, session, suche::SearchQuery, token};

/// So viele Suchen bleiben, also so viele Schritte zurück gehen.
pub const STEPS: usize = 3;
/// So lange bleiben sie ohne Benutzung.
const KEEP: Duration = Duration::from_secs(30 * 60);
/// So oft wird Abgelaufenes gelöscht.
const TICK: Duration = Duration::from_secs(60);

type Session = [u8; 32];

/// Eine gemerkte Suche.
struct Search {
    /// Zufällige Kennung für die Adresse; sagt nichts über den Inhalt.
    id: String,
    query: SearchQuery,
    /// Ungültige Eingabe: Die nächste Suche ersetzt sie.
    failed: bool,
    /// Zuletzt gezeigte Seite, ab 1.
    page: usize,
    /// Kennung der Suche, von der aus gesucht wurde.
    before: Option<String>,
}

struct Kept {
    /// Älteste zuerst.
    searches: Vec<Search>,
    /// Kennung der Suche, die zuletzt gezeigt oder von der aus es zuletzt
    /// weiterging.
    shown: String,
    /// Suche beim Verknüpfen: Karte und Eingabe.
    link: Option<(i64, String)>,
    used: Instant,
}

impl Kept {
    fn find(&self, id: &str) -> Option<&Search> {
        self.searches.iter().find(|s| s.id == id)
    }

    /// Macht Platz für eine Suche, die auf `before` folgt: erst eine, zu der von
    /// dort kein „Zurück“ führt (anderer Tab), sonst die älteste.
    fn make_room(&mut self, before: Option<&str>) {
        if self.searches.len() < STEPS {
            return;
        }
        let mut chain = Vec::new();
        let mut at = before;
        while let Some(s) = at.and_then(|id| self.find(id)) {
            chain.push(s.id.as_str());
            at = s.before.as_deref();
        }
        let other = self
            .searches
            .iter()
            .position(|s| !chain.contains(&s.id.as_str()));
        self.searches.remove(other.unwrap_or(0));
    }
}

/// Suchen aller Sitzungen.
#[derive(Default)]
pub struct Recent(Mutex<HashMap<Session, Kept>>);

impl fmt::Debug for Recent {
    // Suchwörter gehören in kein Protokoll.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Recent")
    }
}

/// Adresse der Treffer zu einer Kennung.
pub fn url(id: &str, page: usize) -> String {
    if page > 1 {
        format!("/suche/treffer/{id}?seite={page}")
    } else {
        format!("/suche/treffer/{id}")
    }
}

/// Gehört die Adresse zum Weg aus Suche und geöffneten Einträgen?
pub fn on_the_way(path: &str) -> bool {
    ["/suche", "/eintrag", "/notiz", "/karte"].iter().any(|p| {
        path.strip_prefix(p)
            .is_some_and(|r| r.is_empty() || r.starts_with('/'))
    })
}

impl Recent {
    fn lock(&self) -> MutexGuard<'_, HashMap<Session, Kept>> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|_, k| k.used.elapsed() < KEEP);
        all
    }

    fn change<T>(&self, session: Session, f: impl FnOnce(&mut Kept) -> T) -> T {
        let mut all = self.lock();
        let kept = all.entry(session).or_insert_with(|| Kept {
            searches: Vec::new(),
            shown: String::new(),
            link: None,
            used: Instant::now(),
        });
        kept.used = Instant::now();
        f(kept)
    }

    /// Merkt eine Suche nach der zuletzt gezeigten und liefert ihre Kennung.
    /// Dieselbe noch einmal zählt nicht als Schritt, eine ungültige (`failed`)
    /// nur, bis die nächste kommt.
    pub fn push(
        &self,
        session: Session,
        query: SearchQuery,
        failed: bool,
    ) -> Result<String, getrandom::Error> {
        let id: String = token::hex(&token::random32()?).chars().take(16).collect();
        Ok(self.change(session, |k| {
            let from = k.searches.iter().position(|s| s.id == k.shown);
            if let Some(s) = from.and_then(|i| k.searches.get_mut(i))
                && s.query == query
            {
                s.page = 1;
                return s.id.clone();
            }
            let before = match from {
                Some(i) if k.searches.get(i).is_some_and(|s| s.failed) => {
                    k.searches.remove(i).before
                }
                Some(_) => Some(k.shown.clone()),
                None => None,
            };
            k.make_room(before.as_deref());
            k.searches.push(Search {
                id: id.clone(),
                query,
                failed,
                page: 1,
                before,
            });
            k.shown.clone_from(&id);
            id
        }))
    }

    /// Holt eine Suche zum Anzeigen: Eingabe und Adresse der Suche davor.
    pub fn show(
        &self,
        session: Session,
        id: &str,
        page: usize,
    ) -> Option<(SearchQuery, Option<String>)> {
        let mut all = self.lock();
        let k = all.get_mut(&session)?;
        let s = k.searches.iter_mut().find(|s| s.id == id)?;
        s.page = page;
        let (query, before) = (s.query.clone(), s.before.clone());
        k.used = Instant::now();
        id.clone_into(&mut k.shown);
        let before = before.and_then(|b| k.find(&b).map(|s| url(&s.id, s.page)));
        Some((query, before))
    }

    /// Eingabe einer Suche, ohne sie als gezeigt zu merken.
    pub fn query(&self, session: Session, id: &str) -> Option<SearchQuery> {
        self.lock().get(&session)?.find(id).map(|s| s.query.clone())
    }

    /// Von der Seite dieser Suche ging es weiter, zu einem Eintrag oder einer neuen
    /// Suche. So führt „Zurück“ auch mit mehreren Tabs zur richtigen.
    pub fn opened_from(&self, session: Session, id: &str) {
        let mut all = self.lock();
        if let Some(k) = all.get_mut(&session).filter(|k| k.find(id).is_some()) {
            k.used = Instant::now();
            id.clone_into(&mut k.shown);
        }
    }

    /// Adresse der zuletzt gezeigten Suche, für „Zurück zur Suche“.
    pub fn back(&self, session: Session) -> Option<String> {
        let all = self.lock();
        let k = all.get(&session)?;
        let s = k.find(&k.shown)?;
        Some(url(&s.id, s.page))
    }

    /// Merkt die Eingabe beim Verknüpfen einer Karte.
    pub fn set_link(&self, session: Session, card: i64, q: String) {
        self.change(session, |k| k.link = Some((card, q)));
    }

    /// Die gemerkte Eingabe zu dieser Karte.
    pub fn link(&self, session: Session, card: i64) -> Option<String> {
        let all = self.lock();
        let (id, q) = all.get(&session)?.link.as_ref()?;
        (*id == card).then(|| q.clone())
    }

    /// Verwirft alles zu einer Sitzung.
    pub fn forget(&self, session: &Session) {
        self.lock().remove(session);
    }
}

/// Löscht regelmäßig Abgelaufenes und alles zu Sitzungen, die es nicht mehr
/// gibt, egal auf welchem Weg sie endeten.
pub async fn expire(state: Arc<AppState>) {
    loop {
        tokio::time::sleep(TICK).await;
        let sessions: Vec<Session> = state.recent.lock().keys().copied().collect();
        let Some(db) = state.store.db().filter(|_| !sessions.is_empty()) else {
            continue;
        };
        let life = state.config.session;
        let ended = db.call(move |c| {
            let mut ended = Vec::new();
            for s in sessions {
                if !session::still_valid(c, &s, life)? {
                    ended.push(s);
                }
            }
            Ok(ended)
        });
        match ended.await {
            Ok(ended) => ended.iter().for_each(|s| state.recent.forget(s)),
            Err(e) => tracing::error!(error = %e, "Suche: Sitzungen nicht geprüft"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Session = [1; 32];
    const B: Session = [2; 32];

    fn q(s: &str) -> SearchQuery {
        let mut query = SearchQuery::default();
        query.q = Some(s.into());
        query
    }

    fn find(r: &Recent, s: &str) -> String {
        r.push(A, q(s), false).unwrap()
    }

    /// Wie viele Schritte es von hier zurück geht, samt dem aus einem Eintrag.
    fn steps(r: &Recent) -> usize {
        let mut n = 0;
        let mut at = r.back(A);
        while let Some(u) = at {
            n += 1;
            let id = u.rsplit('/').next().unwrap();
            at = r.show(A, id.split('?').next().unwrap(), 1).unwrap().1;
        }
        n
    }

    #[test]
    fn three_steps_back_and_no_more() {
        let r = Recent::default();
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|s| find(&r, s));
        assert!(r.show(A, &a, 1).is_none(), "die vierte verdrängt sie");
        let (query, before) = r.show(A, &d, 2).unwrap();
        assert!(query == q("d") && before == Some(url(&c, 1)));
        assert_eq!(r.back(A), Some(url(&d, 2)));
        assert_eq!(steps(&r), 3);
        assert_eq!(r.show(A, &b, 1).unwrap().1, None);
        assert_eq!(find(&r, "b"), b, "dieselbe zählt einmal");
        // Von hier neu gesucht: davor liegt `b`, nicht `d`.
        let e = find(&r, "e");
        assert_eq!(r.show(A, &e, 1).unwrap().1, Some(url(&b, 1)));
    }

    #[test]
    fn mistakes_are_no_step() {
        let r = Recent::default();
        for s in ["a", "b", "c"] {
            find(&r, s);
        }
        let bad = r.push(A, q("!"), true).unwrap();
        find(&r, "d");
        assert!(r.show(A, &bad, 1).is_none());
        assert_eq!(steps(&r), 3);
    }

    #[test]
    fn tabs_do_not_mix() {
        let r = Recent::default();
        let (x, y) = (find(&r, "x"), find(&r, "y"));
        r.opened_from(A, &x);
        assert_eq!(r.back(A), Some(url(&x, 1)));
        r.opened_from(A, "fremd");
        assert_eq!(r.back(A), Some(url(&x, 1)));
        // Von `x` aus weiter: `y` bleibt, solange Platz ist, und weicht zuerst.
        let z = find(&r, "z");
        assert!(r.show(A, &y, 1).is_some());
        r.opened_from(A, &z);
        find(&r, "w");
        assert!(r.show(A, &y, 1).is_none());
        assert_eq!(r.show(A, &z, 1).unwrap().1, Some(url(&x, 1)));
    }

    #[test]
    fn sessions_are_apart_and_forgotten() {
        let r = Recent::default();
        let id = r.push(A, q("a"), false).unwrap();
        assert!(r.show(B, &id, 1).is_none() && r.back(B).is_none());
        r.set_link(A, 7, "x".into());
        assert_eq!(r.link(A, 7).as_deref(), Some("x"));
        assert!(r.link(A, 8).is_none() && r.link(B, 7).is_none());
        r.forget(&A);
        assert!(r.back(A).is_none() && r.link(A, 7).is_none());
        r.push(A, q("a"), false).unwrap();
        if let Some(old) = Instant::now().checked_sub(KEEP) {
            r.0.lock().unwrap().get_mut(&A).unwrap().used = old;
            assert!(r.back(A).is_none());
            assert!(r.0.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn the_way() {
        for p in [
            "/suche",
            "/suche/treffer/x",
            "/eintrag/1",
            "/karte/1/verknuepfen",
        ] {
            assert!(on_the_way(p), "{p}");
        }
        for p in ["/", "/ablage", "/board/1", "/notizen", "/admin"] {
            assert!(!on_the_way(p), "{p}");
        }
    }
}
