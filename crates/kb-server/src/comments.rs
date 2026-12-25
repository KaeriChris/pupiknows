//! Kommentare an Karten.
//!
//! Lesen darf, wer die Karte lesen darf; schreiben braucht „Schreiben“. Ändern
//! kann einen Kommentar nur, wer ihn verfasst hat, löschen auch, wer den Bereich
//! verwaltet.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    boards::{Outcome, Refused},
    cards::{self, Card, PERSON_COLS, Person, person},
    db::{self, DbError},
    notes,
    quota::Usage,
    spaces::{Denied, Role},
    token,
};

/// Längster Kommentar in Zeichen.
pub const MAX_BODY: usize = 5000;
/// Höchstzahl Kommentare je Karte.
pub const MAX_COMMENTS: i64 = 200;

pub const BAD_BODY: &str = "Ein Kommentar braucht 1 bis 5000 Zeichen.";
pub const TOO_MANY: &str = "Mehr als 200 Kommentare je Karte gehen nicht.";
pub const NOT_YOURS: &str = "Ändern kann einen Kommentar nur, wer ihn geschrieben hat.";
pub const NOT_ALLOWED: &str =
    "Löschen kann einen Kommentar nur, wer ihn geschrieben hat oder den Bereich verwaltet.";

/// Ein Kommentar.
#[derive(Debug, Clone)]
pub struct Comment {
    /// ID.
    pub id: i64,
    /// Wer ihn geschrieben hat; `None`: Das Konto gibt es nicht mehr.
    pub author: Option<Person>,
    /// Geschrieben (Unix-Sekunden).
    pub created_at: i64,
    /// Zuletzt geändert.
    pub edited_at: Option<i64>,
    /// Markdown.
    pub body: String,
}

/// Kommentare einer Karte, älteste zuerst. Rechte prüft der Aufrufer mit
/// [`cards::get`].
pub fn of_card(c: &Connection, card: i64) -> Result<Vec<Comment>, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT {PERSON_COLS}, m.id, m.created_at, m.edited_at, m.body \
         FROM card_comments m LEFT JOIN users u ON u.id = m.author \
         WHERE m.card_id = ?1 ORDER BY m.id"
    ))?;
    let rows = stmt.query_map([card], |r| {
        let known = r.get::<_, Option<i64>>(0)?.is_some();
        Ok(Comment {
            author: known.then(|| person(r)).transpose()?,
            id: r.get(3)?,
            created_at: r.get(4)?,
            edited_at: r.get(5)?,
            body: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn normalize(raw: &str) -> Option<String> {
    let body = notes::normalize_body(raw)?.trim().to_owned();
    (1..=MAX_BODY)
        .contains(&body.chars().count())
        .then_some(body)
}

/// Verfasser und Text eines Kommentars der Karte `card`; Kommentare anderer
/// Karten gibt es hier nicht.
fn find(c: &Connection, card: i64, id: i64) -> Result<Option<(Option<i64>, String)>, DbError> {
    Ok(c.query_row(
        "SELECT author, body FROM card_comments WHERE id = ?1 AND card_id = ?2",
        [id, card],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?)
}

/// Schreibt einen Kommentar.
pub fn add(c: &mut Connection, user: i64, card: i64, raw: &str) -> Outcome<()> {
    cards::change(c, user, card, |c, _| {
        let Some(body) = normalize(raw) else {
            return Ok(Err(Refused::No(BAD_BODY)));
        };
        let have: i64 = c.query_row(
            "SELECT count(*) FROM card_comments WHERE card_id = ?1",
            [card],
            |r| r.get(0),
        )?;
        if have >= MAX_COMMENTS {
            return Ok(Err(Refused::No(TOO_MANY)));
        }
        c.execute(
            "INSERT INTO card_comments (id, card_id, author, created_at, body) \
             VALUES ((SELECT id + 1 FROM last_ids WHERE name = 'card_comments'), \
             ?1, ?2, ?3, ?4)",
            params![card, user, token::now(), body],
        )?;
        Ok(Ok(()))
    })
}

/// Was [`edit`] mit `raw` beim Kontingent von `user` dazulegt.
pub fn growth(c: &Connection, user: i64, card: i64, id: i64, raw: &str) -> Result<Usage, DbError> {
    let mut add = Usage::default();
    if cards::get(c, user, card, Role::Write)?.is_ok()
        && let Some((author, old)) = find(c, card, id)?
        && author == Some(user)
        && let Some(new) = normalize(raw)
    {
        add.bytes = new.len().saturating_sub(old.len()) as u64;
    }
    Ok(add)
}

/// Ändert einen eigenen Kommentar.
pub fn edit(c: &mut Connection, user: i64, card: i64, id: i64, raw: &str) -> Outcome<()> {
    let res = cards::change(c, user, card, |c, _| {
        let Some((author, _)) = find(c, card, id)? else {
            return Ok(Err(Denied::NotFound.into()));
        };
        if author != Some(user) {
            return Ok(Err(Refused::No(NOT_YOURS)));
        }
        let Some(body) = normalize(raw) else {
            return Ok(Err(Refused::No(BAD_BODY)));
        };
        c.execute(
            "UPDATE card_comments SET body = ?2, edited_at = ?3 WHERE id = ?1 AND body <> ?2",
            params![id, body, token::now()],
        )?;
        Ok(Ok(()))
    })?;
    if res.is_ok() {
        db::flush_deleted(c);
    }
    Ok(res)
}

/// Darf `user` diesen Kommentar löschen? Setzt „Schreiben“ voraus.
pub fn may_delete(card: &Card, author: Option<i64>, user: i64) -> bool {
    author == Some(user) || card.board.space.role >= Role::Manage
}

/// Löscht einen Kommentar.
pub fn delete(c: &mut Connection, user: i64, card: i64, id: i64) -> Outcome<()> {
    let res = cards::change(c, user, card, |c, k| {
        let Some((author, _)) = find(c, card, id)? else {
            return Ok(Err(Denied::NotFound.into()));
        };
        if !may_delete(k, author, user) {
            return Ok(Err(Refused::No(NOT_ALLOWED)));
        }
        c.execute("DELETE FROM card_comments WHERE id = ?1", [id])?;
        Ok(Ok(()))
    })?;
    if res.is_ok() {
        db::flush_deleted(c);
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        boards,
        cards::tests::{card, with_board},
        quota::usage,
        search::{self, Filter},
        spaces::{self, Change},
        users,
    };

    fn bodies(c: &Connection, card: i64) -> Vec<String> {
        let all = of_card(c, card).unwrap();
        all.into_iter().map(|m| m.body).collect()
    }

    #[tokio::test]
    async fn only_the_author_edits_and_managers_may_delete() {
        with_board(|c, w| {
            let (k, other) = (card(c, &w, 0, "Karte"), card(c, &w, 0, "Andere"));
            let no = |m| Err(Refused::No(m));
            let forbidden = Err(Refused::Denied(Denied::Forbidden));
            let missing = Err(Refused::Denied(Denied::NotFound));
            // Lesen allein reicht nicht, ohne Zugriff gibt es die Karte nicht.
            assert_eq!(add(c, w.bob, k, "x")?, forbidden);
            assert_eq!(add(c, w.eve, k, "x")?, missing);
            add(c, w.anna, k, "von Anna")?.unwrap();
            let id = of_card(c, k)?[0].id;
            assert_eq!(edit(c, w.bob, k, id, "x")?, forbidden);
            assert_eq!(delete(c, w.eve, k, id)?, missing);
            // Über eine andere Karte ist der Kommentar nicht zu erreichen.
            assert_eq!(edit(c, w.anna, other, id, "x")?, missing);
            assert_eq!(delete(c, w.anna, other, id)?, missing);

            spaces::change_member(c, w.space, Change::SetRole(w.bob, Role::Write))?.unwrap();
            assert_eq!(edit(c, w.bob, k, id, "x")?, no(NOT_YOURS));
            assert_eq!(delete(c, w.bob, k, id)?, no(NOT_ALLOWED));
            edit(c, w.anna, k, id, "  geändert\r\nzwei ")?.unwrap();
            add(c, w.bob, k, "von Bob")?.unwrap();
            assert_eq!(bodies(c, k), ["geändert\nzwei", "von Bob"]);
            let bobs = of_card(c, k)?[1].id;
            // Anna verwaltet den Bereich: löschen ja, umschreiben nein.
            assert_eq!(edit(c, w.anna, k, bobs, "x")?, no(NOT_YOURS));
            delete(c, w.anna, k, bobs)?.unwrap();
            assert_eq!(bodies(c, k), ["geändert\nzwei"]);
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn limits_and_deleted_accounts() {
        with_board(|c, w| {
            spaces::change_member(c, w.space, Change::SetRole(w.bob, Role::Write))?.unwrap();
            let k = card(c, &w, 0, "Karte");
            for bad in ["", " \n ", &"ä".repeat(MAX_BODY + 1)] {
                assert_eq!(add(c, w.bob, k, bad)?, Err(Refused::No(BAD_BODY)));
            }
            add(c, w.bob, k, &"ä".repeat(MAX_BODY))?.unwrap();
            assert_eq!(usage(c, w.bob)?.bytes, 2 * MAX_BODY as u64);
            let id = of_card(c, k)?[0].id;
            let grow = |c: &Connection, who, body: &str| growth(c, who, k, id, body).unwrap();
            assert_eq!(grow(c, w.bob, "kurz").bytes, 0);
            assert_eq!(grow(c, w.anna, "kurz").bytes, 0);
            edit(c, w.bob, k, id, "abc")?.unwrap();
            assert_eq!(grow(c, w.bob, "abcde").bytes, 2);
            for _ in 1..MAX_COMMENTS {
                add(c, w.anna, k, "x")?.unwrap();
            }
            assert_eq!(add(c, w.anna, k, "x")?, Err(Refused::No(TOO_MANY)));
            assert_eq!(
                cards::on_board(c, w.anna, w.board)?[0].comments,
                MAX_COMMENTS
            );
            // Ohne Konto bleibt der Kommentar stehen und gehört niemandem mehr.
            users::delete(c, w.bob)?;
            assert!(of_card(c, k)?[0].author.is_none());
            assert_eq!(edit(c, w.anna, k, id, "x")?, Err(Refused::No(NOT_YOURS)));
            delete(c, w.anna, k, id)?.unwrap();
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn comments_are_searchable_and_count_as_a_change() {
        with_board(|c, w| {
            let k = card(c, &w, 0, "Karte");
            let hits = |c: &Connection, who, q: &str| -> usize {
                search::run(c, who, &search::parse(q).unwrap(), &Filter::default(), 0)
                    .unwrap()
                    .hits
                    .len()
            };
            let rev = |c: &Connection| {
                let card = cards::get(c, w.anna, k, Role::Read).unwrap().unwrap();
                (card.revision, card.board.revision)
            };
            cards::update(c, w.anna, k, 1, "Karte", "Beschreibung")?.unwrap();
            let before = rev(c);
            add(c, w.anna, k, "Gießkanne")?.unwrap();
            let after = rev(c);
            assert!(after.0 > before.0 && after.1 > before.1);
            assert_eq!(hits(c, w.anna, "giesskanne beschreibung"), 1);
            assert_eq!(hits(c, w.eve, "giesskanne"), 0);
            // Eine neue Beschreibung verdrängt die Kommentare nicht.
            cards::update(c, w.anna, k, 2, "Karte", "Anders")?.unwrap();
            assert_eq!(hits(c, w.anna, "giesskanne anders"), 1);
            let id = of_card(c, k)?[0].id;
            edit(c, w.anna, k, id, "Schlauch")?.unwrap();
            assert_eq!(
                (hits(c, w.anna, "giesskanne"), hits(c, w.anna, "schlauch")),
                (0, 1)
            );
            delete(c, w.anna, k, id)?.unwrap();
            assert_eq!(
                (hits(c, w.anna, "schlauch"), hits(c, w.anna, "anders")),
                (0, 1)
            );
            // Auch Tags und Änderungen an Listen zählen, beim Lesen passiert nichts.
            let before = rev(c);
            assert_eq!(rev(c), before);
            crate::tags::add(c, w.anna, k, &["Holz".into()])?.unwrap();
            let tagged = rev(c);
            assert!(tagged.0 > before.0 && tagged.1 > before.1);
            boards::rename_list(c, w.anna, w.lists[1], "Neu")?.unwrap();
            assert!(rev(c).1 > tagged.1);
            assert_eq!(rev(c).0, tagged.0);
            // Wer den Bereich verlässt, verschwindet auch von offenen Boards.
            cards::assign(c, w.anna, k, w.bob, true)?.unwrap();
            let before = rev(c);
            spaces::change_member(c, w.space, Change::Remove(w.bob))?.unwrap();
            let left = rev(c);
            assert!(left.0 > before.0 && left.1 > before.1);
            Ok(())
        })
        .await;
    }
}
