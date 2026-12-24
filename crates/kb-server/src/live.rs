//! Live-Aktualisierung: Offene Seiten von Boards, Karten und Notizen erfahren,
//! dass sich etwas geändert hat und wer gerade bearbeitet (Server-Sent Events).
//!
//! Eine Meldung enthält nie Inhalte, nur einen Zähler und die Namen der
//! Bearbeitenden. Neue Inhalte holt die Seite über die normale Adresse, wo die
//! üblichen Prüfungen gelten. Vor jeder Meldung und mindestens alle
//! [`HEARTBEAT`] prüft der Server Sitzung und Rechte neu; fehlt etwas davon,
//! endet der Strom.
//!
//! Was sich geändert hat, muss niemand melden: Nach jedem schreibenden Zugriff
//! auf die Datenbank sieht jeder Strom selbst nach.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderName, StatusCode, header},
    response::{IntoResponse, Response},
};
use http_body::Frame;
use rusqlite::Connection;
use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use crate::{
    app::AppState,
    boards, cards,
    db::{Db, DbError},
    notes,
    session::{self, Current, Lifetime},
    spaces::{Denied, Role},
};

/// Offene Ströme je Konto.
const MAX_PER_USER: usize = 8;
/// Spätestens so oft wird neu geprüft und ein Lebenszeichen gesendet. Muss
/// kürzer sein als das Schreib-Zeitlimit des Servers und übliche Proxy-Limits.
const HEARTBEAT: Duration = Duration::from_secs(25);
/// Pause nach jeder Prüfung; mehrere Änderungen fallen so zusammen.
const PAUSE: Duration = Duration::from_millis(500);
/// So lange darf ein Client eine Meldung nicht abnehmen.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Offene Ströme und wer gerade bearbeitet. Nur im Speicher.
#[derive(Debug)]
pub struct Live {
    /// Höchstzahl offener Ströme insgesamt.
    max: usize,
    inner: Mutex<Inner>,
    /// Meldet sich, wenn sich bei den Bearbeitenden etwas ändert.
    editing: watch::Sender<u64>,
    stopping: watch::Sender<bool>,
}

#[derive(Debug, Default)]
struct Inner {
    /// Offene Ströme je Konto.
    open: HashMap<i64, usize>,
    next: u64,
    /// Bearbeitende je Eintrag.
    editors: HashMap<i64, Vec<Editor>>,
}

#[derive(Debug)]
struct Editor {
    /// Unterscheidet mehrere Fenster derselben Person.
    window: u64,
    user: i64,
    name: String,
}

impl Live {
    /// Ströme belegen höchstens die Hälfte der Verbindungen, damit für normale
    /// Anfragen immer welche frei bleiben.
    pub fn new(max_connections: usize) -> Self {
        Self {
            max: (max_connections / 2).max(1),
            inner: Mutex::default(),
            editing: watch::Sender::new(0),
            stopping: watch::Sender::new(false),
        }
    }

    /// Beendet alle Ströme, damit das Herunterfahren nicht auf sie wartet.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Belegt einen Platz; `None`, wenn keiner frei ist.
    fn enter(self: &Arc<Self>, user: i64) -> Option<Place> {
        let mut inner = self.lock();
        if inner.open.values().sum::<usize>() >= self.max {
            return None;
        }
        let own = inner.open.entry(user).or_default();
        if *own >= MAX_PER_USER {
            return None;
        }
        *own += 1;
        Some(Place {
            live: self.clone(),
            user,
        })
    }

    /// Trägt `user` als bearbeitend ein, bis der Rückgabewert verschwindet.
    fn edit(self: &Arc<Self>, entry: i64, user: i64, name: &str) -> Editing {
        let mut inner = self.lock();
        inner.next += 1;
        let window = inner.next;
        inner.editors.entry(entry).or_default().push(Editor {
            window,
            user,
            name: name.to_owned(),
        });
        drop(inner);
        self.editing.send_modify(|n| *n = n.wrapping_add(1));
        Editing {
            live: self.clone(),
            entry,
            window,
        }
    }

    /// Namen aller anderen, die `entry` gerade bearbeiten.
    fn others(&self, entry: i64, user: i64) -> Vec<String> {
        let inner = self.lock();
        let mut seen = Vec::new();
        let mut names = Vec::new();
        for e in inner.editors.get(&entry).into_iter().flatten() {
            if e.user != user && !seen.contains(&e.user) {
                seen.push(e.user);
                names.push(e.name.clone());
            }
        }
        names
    }
}

/// Belegter Platz für einen Strom.
#[derive(Debug)]
struct Place {
    live: Arc<Live>,
    user: i64,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut inner = self.live.lock();
        if let Some(n) = inner.open.get_mut(&self.user) {
            *n -= 1;
            if *n == 0 {
                inner.open.remove(&self.user);
            }
        }
    }
}

/// Jemand bearbeitet gerade einen Eintrag.
#[derive(Debug)]
struct Editing {
    live: Arc<Live>,
    entry: i64,
    window: u64,
}

impl Drop for Editing {
    fn drop(&mut self) {
        let mut inner = self.live.lock();
        if let Some(all) = inner.editors.get_mut(&self.entry) {
            all.retain(|e| e.window != self.window);
            if all.is_empty() {
                inner.editors.remove(&self.entry);
            }
        }
        drop(inner);
        self.live.editing.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// Was eine Seite zeigt.
#[derive(Debug, Clone, Copy)]
enum Subject {
    Board(i64),
    Card(i64),
    Note(i64),
}

impl Subject {
    /// Eintrag, den man bearbeiten kann. Boards und Einträge haben getrennte
    /// Nummern.
    fn entry(self) -> Option<i64> {
        match self {
            Self::Board(_) => None,
            Self::Card(id) | Self::Note(id) => Some(id),
        }
    }

    /// Zähler für Änderungen und die eigene Rolle.
    fn look(self, c: &Connection, user: i64) -> Result<Result<(i64, Role), Denied>, DbError> {
        Ok(match self {
            Self::Board(id) => {
                boards::get(c, user, id, Role::Read)?.map(|b| (b.revision, b.space.role))
            }
            Self::Card(id) => {
                cards::get(c, user, id, Role::Read)?.map(|k| (k.revision, k.board.space.role))
            }
            Self::Note(id) => notes::state(c, user, id)?,
        })
    }
}

/// Ergebnis einer Prüfung.
enum Seen {
    /// Zähler und eigene Rolle.
    State(i64, Role),
    /// Diese Sitzung gibt es nicht mehr.
    NoSession,
    NoAccess,
}

/// Alles, was ein Strom zum Prüfen und Melden braucht.
struct Watcher {
    db: Db,
    live: Arc<Live>,
    subject: Subject,
    user: i64,
    name: String,
    session: [u8; 32],
    life: Lifetime,
    /// Das Formular zum Bearbeiten ist offen.
    wants_edit: bool,
}

impl Watcher {
    async fn look(&self) -> Result<Seen, DbError> {
        let (subject, user, session, life) = (self.subject, self.user, self.session, self.life);
        self.db
            .call(move |c| {
                if !session::still_valid(c, &session, life)? {
                    return Ok(Seen::NoSession);
                }
                Ok(match subject.look(c, user)? {
                    Ok((revision, role)) => Seen::State(revision, role),
                    Err(_) => Seen::NoAccess,
                })
            })
            .await
    }

    /// Meldet Änderungen, bis der Client geht, der Zugriff endet oder der
    /// Server herunterfährt.
    async fn run(self, tx: mpsc::Sender<Bytes>, _place: Place) {
        let mut stopping = self.live.stopping.subscribe();
        tokio::select! {
            () = self.report(&tx) => {}
            () = tx.closed() => {}
            _ = stopping.wait_for(|s| *s) => {}
        }
    }

    async fn report(&self, tx: &mpsc::Sender<Bytes>) {
        let mut data = self.db.changes();
        let mut editing = self.live.editing.subscribe();
        let mut own = None;
        let mut last = None;
        loop {
            // Vor dem Nachsehen: Was währenddessen kommt, zählt für die nächste Runde.
            data.mark_unchanged();
            editing.mark_unchanged();
            let (revision, role) = match self.look().await {
                Ok(Seen::State(revision, role)) => (revision, role),
                // Der Browser verbindet sich gleich neu. Hat die Sitzung nur ein
                // neues Token bekommen, geht es weiter; sonst sagt es `auth::gate`.
                Ok(Seen::NoSession) => return,
                Ok(Seen::NoAccess) => {
                    send(tx, END.into()).await;
                    return;
                }
                Err(e) => {
                    tracing::error!(error = %e, "Live-Aktualisierung: DB-Fehler");
                    return;
                }
            };
            let entry = self.subject.entry();
            // Wer nicht mehr schreiben darf, bearbeitet auch nicht mehr.
            match entry.filter(|_| self.wants_edit && role >= Role::Write) {
                Some(e) if own.is_none() => own = Some(self.live.edit(e, self.user, &self.name)),
                Some(_) => {}
                None => own = None,
            }
            let others = entry.map_or_else(Vec::new, |e| self.live.others(e, self.user));
            let now = message(revision, &others);
            let sent = if last.as_ref() == Some(&now) {
                true
            } else {
                last = Some(now.clone());
                send(tx, now).await
            };
            if !sent {
                return;
            }
            tokio::time::sleep(PAUSE).await;
            tokio::select! {
                r = data.changed() => if r.is_err() { return },
                r = editing.changed() => if r.is_err() { return },
                () = tokio::time::sleep(HEARTBEAT) => {
                    // Kommentarzeile: hält Verbindung und Proxys wach.
                    if !send(tx, ":\n\n".into()).await {
                        return;
                    }
                }
            }
        }
    }
}

/// Letzte Meldung: Anmeldung oder Zugriff fehlen, die Seite soll es sagen.
const END: &str = "event: ende\ndata:\n\n";

/// Antwort, die nur aus [`END`] besteht. Statt einer Umleitung oder eines
/// Fehlers, denn davon erführe die Seite nichts. Ob es den Inhalt gibt, verrät
/// sie nicht.
pub fn ended() -> Response {
    events(Body::from(END))
}

fn events(body: Body) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
            // nginx soll Meldungen nicht sammeln.
            (HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        body,
    )
        .into_response()
}

/// Meldung: erst der Zähler, dann je Zeile ein Name.
fn message(revision: i64, editors: &[String]) -> String {
    let mut out = format!("event: stand\ndata: {revision}\n");
    for name in editors {
        // Anzeigenamen haben keine Zeilenumbrüche; hier hängt aber das Format daran.
        let line: String = name.chars().filter(|c| !c.is_control()).collect();
        out.push_str("data: ");
        out.push_str(&line);
        out.push('\n');
    }
    out.push('\n');
    out
}

async fn send(tx: &mpsc::Sender<Bytes>, text: String) -> bool {
    matches!(
        tokio::time::timeout(STALL_TIMEOUT, tx.send(text.into())).await,
        Ok(Ok(()))
    )
}

/// Antwortkörper, der die Meldungen weiterreicht.
struct Events(mpsc::Receiver<Bytes>);

impl http_body::Body for Events {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx).map(|b| b.map(|b| Ok(Frame::data(b))))
    }
}

/// Angaben für live.js in der Seite (Vorlage live.html).
#[derive(Debug)]
pub struct LiveView {
    /// Adresse des Stroms.
    pub url: String,
    /// Zähler, den die Seite zeigt.
    pub revision: i64,
    /// Die ganze Seite ist ein Formular zum Bearbeiten.
    pub editing: bool,
}

impl LiveView {
    /// Seite zum Ansehen.
    pub fn new(url: String, revision: i64) -> Self {
        Self {
            url,
            revision,
            editing: false,
        }
    }

    /// Seite zum Bearbeiten.
    pub fn editing(url: String, revision: i64) -> Self {
        Self {
            editing: true,
            ..Self::new(url, revision)
        }
    }
}

/// `?bearbeiten=ja`: Das Formular zum Bearbeiten ist offen.
#[derive(Debug, Deserialize)]
pub struct LiveQuery {
    bearbeiten: Option<String>,
}

async fn stream(state: &AppState, current: Current, subject: Subject, q: &LiveQuery) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let watcher = Watcher {
        db,
        live: state.live.clone(),
        subject,
        user: current.user.id,
        name: current.user.display_name,
        session: current.token_hash,
        life: state.config.session,
        wants_edit: q.bearbeiten.as_deref() == Some("ja"),
    };
    match watcher.look().await {
        Ok(Seen::State(..)) => {}
        Ok(Seen::NoSession | Seen::NoAccess) => return ended(),
        Err(e) => {
            tracing::error!(error = %e, "Live-Aktualisierung: DB-Fehler");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let Some(place) = state.live.enter(watcher.user) else {
        // Die Seite geht auch ohne, nur eben nicht live.
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(watcher.run(tx, place));
    events(Body::new(Events(rx)))
}

/// Strom für ein Board.
pub async fn board(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<LiveQuery>,
) -> Response {
    stream(&state, current, Subject::Board(id), &q).await
}

/// Strom für eine Karte.
pub async fn card(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<LiveQuery>,
) -> Response {
    stream(&state, current, Subject::Card(id), &q).await
}

/// Strom für eine Notiz.
pub async fn note(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Query(q): Query<LiveQuery>,
) -> Response {
    stream(&state, current, Subject::Note(id), &q).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        keys::MasterKey,
        spaces::{self, Change},
        users,
    };

    const LIFE: Lifetime = Lifetime {
        idle: 3600,
        absolute: 86400,
    };

    struct World {
        _dir: tempfile::TempDir,
        db: Db,
        live: Arc<Live>,
        /// Konto und Sitzung.
        anna: (i64, [u8; 32]),
        bob: (i64, [u8; 32]),
        space: i64,
        board: i64,
        card: i64,
    }

    /// Anna verwaltet den Bereich, Bob schreibt mit.
    async fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[5; 32])).unwrap();
        let (anna, bob, space, board, card) = db
            .call(|c| {
                let user = |n: &str| {
                    let id = users::create(c, n, n, "$argon2id$dummy-hash-xx", false)?;
                    let tok = session::create(c, id, "10.0.0.1", "A")?;
                    let raw = crate::token::unhex32(&tok).unwrap();
                    Ok::<_, DbError>((id, crate::token::sha256(&raw)))
                };
                let (anna, bob) = (user("anna")?, user("bob")?);
                let space = spaces::create_shared(c, anna.0, "Team")?.unwrap();
                spaces::change_member(c, space, Change::Add(bob.0, Role::Write))?.unwrap();
                let board = boards::create(c, anna.0, space, "Plan", &["Offen"])?.unwrap();
                let list = boards::lists(c, board)?[0].id;
                let card = cards::create(c, anna.0, list, "Karte")?.unwrap().1;
                Ok((anna, bob, space, board, card))
            })
            .await
            .unwrap();
        World {
            _dir: dir,
            db,
            live: Arc::new(Live::new(64)),
            anna,
            bob,
            space,
            board,
            card,
        }
    }

    impl World {
        fn open(
            &self,
            (user, session): (i64, [u8; 32]),
            name: &str,
            subject: Subject,
            wants_edit: bool,
        ) -> mpsc::Receiver<Bytes> {
            let watcher = Watcher {
                db: self.db.clone(),
                live: self.live.clone(),
                subject,
                user,
                name: name.into(),
                session,
                life: LIFE,
                wants_edit,
            };
            let (tx, rx) = mpsc::channel(1);
            tokio::spawn(watcher.run(tx, self.live.enter(user).unwrap()));
            rx
        }
    }

    /// Nächste Meldung; leer, wenn der Strom zu Ende ist.
    async fn next(rx: &mut mpsc::Receiver<Bytes>) -> String {
        let got = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
        let bytes = got.expect("Meldung fehlt").unwrap_or_default();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn changes_arrive_without_content() {
        let w = world().await;
        let mut rx = w.open(w.bob, "Bob", Subject::Board(w.board), false);
        let first = next(&mut rx).await;
        assert!(first.starts_with("event: stand\ndata: "), "{first}");
        let (anna, card) = (w.anna.0, w.card);
        w.db.call(move |c| cards::update(c, anna, card, 1, "Geheimplan", "x"))
            .await
            .unwrap()
            .unwrap();
        let second = next(&mut rx).await;
        assert_ne!(first, second);
        assert!(second.starts_with("event: stand\n") && !second.contains("Geheim"));
    }

    #[tokio::test]
    async fn stream_ends_with_access_or_session() {
        let w = world().await;
        let mut member = w.open(w.bob, "Bob", Subject::Card(w.card), false);
        let mut session = w.open(w.anna, "Anna", Subject::Card(w.card), false);
        next(&mut member).await;
        next(&mut session).await;
        let (space, bob, anna) = (w.space, w.bob.0, w.anna.1);
        w.db.call(move |c| spaces::change_member(c, space, Change::Remove(bob)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next(&mut member).await, END);
        assert_eq!(next(&mut member).await, "");
        w.db.call(move |c| session::delete(c, &anna)).await.unwrap();
        assert_eq!(next(&mut session).await, "");
        // Wer keinen Zugriff hat, bekommt keinen Zähler zu sehen.
        let mut rx = w.open(w.bob, "Bob", Subject::Board(w.board), false);
        assert_eq!(next(&mut rx).await, END);
    }

    #[tokio::test]
    async fn shows_who_edits_only_while_they_do() {
        let w = world().await;
        let mut rx = w.open(w.anna, "Anna", Subject::Card(w.card), false);
        assert!(!next(&mut rx).await.contains("Bob"));
        let mut editor = w.open(w.bob, "Bob", Subject::Card(w.card), true);
        // Sich selbst sieht niemand.
        assert!(!next(&mut editor).await.contains("Bob"));
        assert!(next(&mut rx).await.ends_with("\ndata: Bob\n\n"));
        // Ohne Schreibrecht bearbeitet auch niemand.
        let (space, bob) = (w.space, w.bob.0);
        let role = move |r| {
            move |c: &mut Connection| spaces::change_member(c, space, Change::SetRole(bob, r))
        };
        w.db.call(role(Role::Read)).await.unwrap().unwrap();
        assert!(!next(&mut rx).await.contains("Bob"));
        w.db.call(role(Role::Write)).await.unwrap().unwrap();
        assert!(next(&mut rx).await.contains("Bob"));
        drop(editor);
        assert!(!next(&mut rx).await.contains("Bob"));
        assert!(w.live.lock().editors.is_empty());
    }

    #[tokio::test]
    async fn places_are_limited_and_come_back() {
        let live = Arc::new(Live::new(20));
        let mine: Vec<_> = (0..MAX_PER_USER).map(|_| live.enter(1).unwrap()).collect();
        assert!(live.enter(1).is_none());
        let _a = live.enter(2).unwrap();
        let _b = live.enter(2).unwrap();
        assert!(live.enter(3).is_none(), "insgesamt voll");
        drop(mine);
        assert!(live.enter(3).is_some());
        assert_eq!(live.lock().open.len(), 1);
    }

    #[tokio::test]
    async fn shutdown_ends_every_stream() {
        let w = world().await;
        let mut rx = w.open(w.anna, "Anna", Subject::Board(w.board), false);
        next(&mut rx).await;
        w.live.stop();
        assert_eq!(next(&mut rx).await, "");
    }

    #[test]
    fn names_cannot_forge_a_message() {
        let text = message(7, &["Bob\n\nevent: ende".into()]);
        assert_eq!(text, "event: stand\ndata: 7\ndata: Bobevent: ende\n\n");
    }
}
