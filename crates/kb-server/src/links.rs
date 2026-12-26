//! Verknüpfungen von Karten zu Notizen und Dateien.
//!
//! Eine Verknüpfung gibt keine Rechte. Karte und Ziel können in verschiedenen
//! Bereichen liegen; jede Seite zeigt die andere nur, wenn das Konto sie lesen
//! darf, und verrät sonst nicht, dass es sie gibt. Setzen und lösen braucht
//! „Schreiben“ an der Karte und „Lesen“ am Ziel.

use rusqlite::Connection;

use crate::{
    boards::{Outcome, Refused},
    cards,
    db::DbError,
    entries::{self, Kind},
    spaces::{self, Denied, Role},
};

/// Höchstzahl Verknüpfungen je Karte, die ein Konto sehen kann.
pub const MAX_LINKS: usize = 50;
/// So viele Karten zeigt eine Notiz oder Datei höchstens.
pub const MAX_CARDS: usize = 100;

pub const TOO_MANY: &str = "Mehr als 50 Verknüpfungen je Karte gehen nicht.";
pub const TARGET_GONE: &str =
    "Diese Notiz oder Datei gibt es nicht mehr, oder du hast keinen Zugriff.";

/// Verknüpfte Notiz oder Datei.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Eintrag.
    pub id: i64,
    /// Notiz? Sonst Datei.
    pub note: bool,
    /// Titel.
    pub title: String,
    /// Name des Bereichs.
    pub space_name: String,
    /// Privater Bereich?
    pub private: bool,
}

/// Karte, die eine Notiz oder Datei verwendet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardRef {
    /// Karte.
    pub id: i64,
    /// Titel.
    pub title: String,
    /// Titel des Boards.
    pub board: String,
    /// Erledigt?
    pub done: bool,
}

/// Was an der Karte hängt und `user` lesen darf, nach Titel. Rechte an der
/// Karte prüft der Aufrufer mit [`cards::get`].
pub fn of_card(c: &Connection, user: i64, card: i64) -> Result<Vec<Target>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT e.id, e.kind = 'note', e.title, p.name, p.kind = 'private' \
         FROM card_links x JOIN entries e ON e.id = x.entry_id JOIN spaces p ON p.id = e.space_id \
         WHERE x.card_id = ?2 AND e.space_id IN ({}) ORDER BY e.title COLLATE NOCASE, e.id",
        spaces::READABLE_IDS_SQL
    ))?;
    let rows = stmt.query_map([user, card], |r| {
        Ok(Target {
            id: r.get(0)?,
            note: r.get(1)?,
            title: r.get(2)?,
            space_name: r.get(3)?,
            private: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Karten, die den Eintrag verwenden und die `user` lesen darf: offene zuerst,
/// darin die neuesten, höchstens [`MAX_CARDS`]. Rechte am Eintrag prüft der
/// Aufrufer.
pub fn cards_of(c: &Connection, user: i64, entry: i64) -> Result<Vec<CardRef>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT e.id, e.title, b.title, k.done_at IS NOT NULL AS done \
         FROM card_links x JOIN cards k ON k.entry_id = x.card_id JOIN entries e ON e.id = x.card_id \
         JOIN board_lists l ON l.id = k.list_id JOIN boards b ON b.id = l.board_id \
         WHERE x.entry_id = ?2 AND e.space_id IN ({}) ORDER BY done, e.id DESC LIMIT ?3",
        spaces::READABLE_IDS_SQL
    ))?;
    let max = i64::try_from(MAX_CARDS).unwrap_or(i64::MAX);
    let rows = stmt.query_map([user, entry, max], |r| {
        Ok(CardRef {
            id: r.get(0)?,
            title: r.get(1)?,
            board: r.get(2)?,
            done: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Verknüpft die Karte mit einer Notiz oder Datei (`on`) oder löst das wieder.
/// Was `user` nicht lesen darf, verhält sich wie etwas, das es nicht gibt.
///
/// Als Änderung an der Karte zählt das nur, wenn das Ziel in ihrem Bereich
/// liegt. Sonst erführen Leser der Karte von etwas, das sie nicht sehen dürfen.
pub fn set(c: &mut Connection, user: i64, card: i64, entry: i64, on: bool) -> Outcome<()> {
    let tx = c.transaction()?;
    let k = match cards::get(&tx, user, card, Role::Write)? {
        Ok(k) => k,
        Err(d) => return Ok(Err(d.into())),
    };
    let target = match entries::get(&tx, user, entry, Role::Read)? {
        Ok(e) if matches!(e.kind, Kind::Note | Kind::File) => e,
        Ok(_) | Err(Denied::NotFound | Denied::Forbidden) => {
            return Ok(Err(Refused::No(TARGET_GONE)));
        }
    };
    let changed = if on {
        // Nur was das Konto sieht: Verborgene Verknüpfungen anderer nehmen
        // niemandem den Platz weg, und die Grenze verrät sie nicht.
        let have = of_card(&tx, user, card)?;
        if have.len() >= MAX_LINKS && !have.iter().any(|t| t.id == entry) {
            return Ok(Err(Refused::No(TOO_MANY)));
        }
        tx.execute(
            "INSERT INTO card_links (card_id, entry_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            [card, entry],
        )?
    } else {
        tx.execute(
            "DELETE FROM card_links WHERE card_id = ?1 AND entry_id = ?2",
            [card, entry],
        )?
    };
    if changed > 0 && target.space_id == k.entry.space_id {
        cards::touch(&tx, &k)?;
    }
    tx.commit()?;
    Ok(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        boards,
        cards::tests::{World, card, with_board},
        notes,
        search::{self, Filter},
        spaces::Change,
    };

    fn note(c: &mut Connection, user: i64, space: i64, title: &str) -> i64 {
        notes::create(c, user, space, title, "Text")
            .unwrap()
            .unwrap()
    }

    fn private(c: &Connection, user: i64) -> i64 {
        c.query_row("SELECT id FROM spaces WHERE owner_id = ?1", [user], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn titles(c: &Connection, user: i64, card: i64) -> Vec<String> {
        let all = of_card(c, user, card).unwrap();
        all.into_iter().map(|t| t.title).collect()
    }

    fn using(c: &Connection, user: i64, entry: i64) -> Vec<i64> {
        let all = cards_of(c, user, entry).unwrap();
        all.into_iter().map(|k| k.id).collect()
    }

    /// Zähler der Karte und ihres Boards.
    fn revisions(c: &Connection, w: &World, card: i64) -> (i64, i64) {
        let k = cards::get(c, w.anna, card, Role::Read).unwrap().unwrap();
        (k.revision, k.board.revision)
    }

    #[tokio::test]
    async fn each_side_shows_only_what_the_reader_may_see() {
        with_board(|c, w| {
            let k = card(c, &w, 0, "Karte");
            let shared = note(c, w.anna, w.space, "Geteilt");
            let secret = {
                let own = private(c, w.anna);
                note(c, w.anna, own, "Privat")
            };
            set(c, w.anna, k, shared, true)?.unwrap();
            set(c, w.anna, k, secret, true)?.unwrap();
            // Doppelt verknüpfen ändert nichts.
            set(c, w.anna, k, shared, true)?.unwrap();
            assert_eq!(titles(c, w.anna, k), ["Geteilt", "Privat"]);
            // Bob liest den Bereich, Annas private Notiz bleibt ihm verborgen,
            // auch in der Zahl auf dem Board.
            assert_eq!(titles(c, w.bob, k), ["Geteilt"]);
            assert!(titles(c, w.eve, k).is_empty());
            let badge = |c: &Connection, who| cards::on_board(c, who, w.board).unwrap()[0].links;
            assert_eq!((badge(c, w.anna), badge(c, w.bob)), (2, 1));
            assert_eq!(using(c, w.bob, shared), [k]);

            // Umgekehrt: Bobs Notiz in einem Bereich, den Eve lesen darf, zeigt
            // ihr die Karte nicht.
            assert!(using(c, w.eve, shared).is_empty());
            // Wer den Bereich verlässt, sieht auch die Karte nicht mehr.
            spaces::change_member(c, w.space, Change::Remove(w.bob))?.unwrap();
            assert!(using(c, w.bob, shared).is_empty());
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn linking_needs_write_on_the_card_and_read_on_the_target() {
        with_board(|c, w| {
            let (k, other) = (card(c, &w, 0, "Karte"), card(c, &w, 0, "Andere"));
            let n = note(c, w.anna, w.space, "Notiz");
            let foreign = {
                let own = private(c, w.anna);
                note(c, w.anna, own, "Privat")
            };
            for on in [true, false] {
                assert_eq!(
                    set(c, w.bob, k, n, on)?,
                    Err(Refused::Denied(Denied::Forbidden))
                );
                assert_eq!(
                    set(c, w.eve, k, n, on)?,
                    Err(Refused::Denied(Denied::NotFound))
                );
            }
            spaces::change_member(c, w.space, Change::SetRole(w.bob, Role::Write))?.unwrap();
            set(c, w.anna, k, foreign, true)?.unwrap();
            // Fremdes, Fehlendes und Karten: immer dieselbe Antwort, auch beim
            // Lösen einer Verknüpfung, die Bob nicht sieht.
            for target in [foreign, 9999, other, k] {
                for on in [true, false] {
                    assert_eq!(set(c, w.bob, k, target, on)?, Err(Refused::No(TARGET_GONE)));
                }
            }
            assert_eq!(titles(c, w.anna, k), ["Privat"]);
            // Auch an der Prüfung vorbei hängt keine Karte an einer Karte.
            assert!(
                c.execute("INSERT INTO card_links VALUES (?1, ?2)", [k, other])
                    .is_err()
            );
            set(c, w.bob, k, n, true)?.unwrap();
            set(c, w.anna, k, n, false)?.unwrap();
            assert_eq!(titles(c, w.anna, k), ["Privat"]);
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn links_are_limited() {
        with_board(|c, w| {
            let k = card(c, &w, 0, "Karte");
            let all: Vec<i64> = (0..=MAX_LINKS)
                .map(|i| note(c, w.anna, w.space, &format!("N{i}")))
                .collect();
            let (last, fit) = all.split_last().unwrap();
            for n in fit {
                set(c, w.anna, k, *n, true)?.unwrap();
            }
            assert_eq!(set(c, w.anna, k, *last, true)?, Err(Refused::No(TOO_MANY)));
            // Bob sieht Annas private Notizen nicht, sie nehmen ihm keinen Platz.
            let own = private(c, w.anna);
            c.execute(
                "UPDATE entries SET space_id = ?1 WHERE kind = 'note'",
                [own],
            )?;
            spaces::change_member(c, w.space, Change::SetRole(w.bob, Role::Write))?.unwrap();
            let n = note(c, w.bob, w.space, "Bobs");
            set(c, w.bob, k, n, true)?.unwrap();
            set(c, w.bob, k, n, false)?.unwrap();
            // Schon Verknüpftes geht weiter, und nach dem Lösen ist wieder Platz.
            set(c, w.anna, k, all[0], true)?.unwrap();
            set(c, w.anna, k, all[0], false)?.unwrap();
            set(c, w.anna, k, *last, true)?.unwrap();
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn links_go_with_either_side_and_open_pages_notice() {
        with_board(|c, w| {
            let (k, k2) = (card(c, &w, 0, "Karte"), card(c, &w, 1, "Zweite"));
            let n = note(c, w.anna, w.space, "Notiz");
            let start = revisions(c, &w, k);
            set(c, w.anna, k, n, true)?.unwrap();
            set(c, w.anna, k2, n, true)?.unwrap();
            cards::set_done(c, w.anna, k2, true)?.unwrap();
            let linked = revisions(c, &w, k);
            assert!(linked.0 > start.0 && linked.1 > start.1);
            // Offene Karten zuerst.
            assert_eq!(using(c, w.anna, n), [k, k2]);
            cards::delete(c, w.anna, k2)?.unwrap();
            assert_eq!(using(c, w.anna, n), [k]);

            let before = revisions(c, &w, k);
            notes::delete(c, w.anna, n)?.unwrap();
            let after = revisions(c, &w, k);
            assert!(after.0 > before.0 && after.1 > before.1);
            assert!(of_card(c, w.anna, k)?.is_empty());

            let n = note(c, w.anna, w.space, "Neu");
            set(c, w.anna, k, n, true)?.unwrap();
            boards::delete(c, w.anna, w.board)?.unwrap();
            let left: i64 = c.query_row("SELECT count(*) FROM card_links", [], |r| r.get(0))?;
            assert_eq!(left, 0);
            assert!(notes::get(c, w.anna, n, Role::Read)?.is_ok());
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn open_pages_notice_only_what_every_reader_may_see() {
        with_board(|c, w| {
            let k = card(c, &w, 0, "Karte");
            let own = private(c, w.anna);
            let (hidden, n) = (
                note(c, w.anna, own, "Privat"),
                note(c, w.anna, w.space, "Notiz"),
            );
            // Private Notiz: nichts davon bewegt den Zähler.
            let quiet = revisions(c, &w, k);
            set(c, w.anna, k, hidden, true)?.unwrap();
            notes::update(c, w.anna, hidden, 1, "Umbenannt", "Text")?.unwrap();
            set(c, w.anna, k, hidden, false)?.unwrap();
            set(c, w.anna, k, hidden, true)?.unwrap();
            notes::delete(c, w.anna, hidden)?.unwrap();
            assert_eq!(revisions(c, &w, k), quiet);
            // Im Bereich der Karte: jeder Schritt.
            let mut last = quiet;
            let mut moved = |c: &Connection| {
                let now = revisions(c, &w, k);
                assert!(now.0 > last.0 && now.1 > last.1);
                last = now;
            };
            set(c, w.anna, k, n, true)?.unwrap();
            moved(c);
            notes::update(c, w.anna, n, 1, "Neu", "Text")?.unwrap();
            moved(c);
            let to = |c: &Connection, space: i64| {
                c.execute("UPDATE entries SET space_id = ?2 WHERE id = ?1", [n, space])
            };
            to(c, own)?;
            moved(c);
            to(c, w.space)?;
            moved(c);
            set(c, w.anna, k, n, false)?.unwrap();
            moved(c);
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn search_offers_only_what_can_still_be_linked() {
        with_board(|c, w| {
            let k = card(c, &w, 0, "Beet Karte");
            let (a, b) = (
                note(c, w.anna, w.space, "Beet A"),
                note(c, w.anna, w.space, "Beet B"),
            );
            let own = private(c, w.anna);
            let mine = note(c, w.anna, own, "Beet privat");
            let offer = |c: &Connection, who, q: &str| {
                let filter = Filter {
                    linkable_to: Some(k),
                    ..Filter::default()
                };
                let found = search::run(c, who, &search::parse(q).unwrap(), &filter, 0).unwrap();
                let mut ids: Vec<i64> = found.hits.iter().map(|h| h.id).collect();
                ids.sort_unstable();
                ids
            };
            // Ohne Suchwort: alles Lesbare, aber keine Karten.
            assert_eq!(offer(c, w.anna, ""), [a, b, mine]);
            set(c, w.anna, k, a, true)?.unwrap();
            assert_eq!(offer(c, w.anna, "beet"), [b, mine]);
            assert_eq!(offer(c, w.bob, "beet"), [b]);
            assert!(offer(c, w.eve, "beet").is_empty());
            Ok(())
        })
        .await;
    }
}
