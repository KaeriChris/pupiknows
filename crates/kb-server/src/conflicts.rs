//! Widersprüche zwischen Regeln: Setzen mehrere Regeln für einen Eintrag
//! verschiedene Dokumentarten, entscheidet ein Mensch.
//!
//! Drei Stellen zeigen offene Fragen: die Eintragsseite (Rolle „Schreiben“),
//! die Ablage (eigene Uploads) und die Regelseite des Bereichs („Verwalten“).
//! Dazu gibt es für Admins einen Bericht über geteilte Bereiche. Admins haben
//! dort sonst keine Rechte; deshalb zeigt der Bericht ohne „Schreiben“ im
//! Bereich weder Dateien noch Regelnamen, und wählen lässt sich nur unter den
//! Dokumentarten, die Regeln des Bereichs selbst vorschlagen. Private Bereiche
//! erscheinen nur als Gesamtzahl.

use rusqlite::{Connection, params};

use crate::{
    db::DbError,
    entries, rules,
    spaces::{self, Denied, Role},
};

/// So viele Fragen zeigt eine Liste.
pub const MAX_LISTED: usize = 20;
/// So viele Gruppen zeigt der Bericht.
const MAX_GROUPS: i64 = 100;
/// So viele Dateien ordnet ein Klick im Bericht höchstens ein, damit die
/// Datenbank nicht lange belegt ist.
const MAX_BATCH: usize = 500;

/// Einträge mit offener Frage (`e`), ohne Anhänge, die mit ihrer Nachricht am
/// selben Ort auf dieselbe Entscheidung warten: Sie folgen ihr.
const LEADING_SQL: &str = "FROM entries e \
     WHERE EXISTS (SELECT 1 FROM rule_conflicts WHERE entry_id = e.id) \
     AND NOT EXISTS (SELECT 1 FROM entries p JOIN rule_conflicts pc ON pc.entry_id = p.id \
       WHERE p.id = e.parent_id AND p.space_id = e.space_id AND p.folder_id IS e.folder_id)";

/// Mögliche Dokumentart mit den Regeln, die sie setzen würden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// Dokumentart.
    pub doc_type: i64,
    /// Name der Dokumentart.
    pub name: String,
    /// Namen der Regeln.
    pub rules: Vec<String>,
}

/// Eintrag mit offener Frage.
#[derive(Debug, Clone)]
pub struct Question {
    /// Eintrag.
    pub entry: i64,
    /// Titel.
    pub title: String,
    /// Auswahl.
    pub choices: Vec<Choice>,
}

/// Liste offener Fragen.
#[derive(Debug, Clone, Default)]
pub struct Questions {
    /// Die ersten [`MAX_LISTED`].
    pub list: Vec<Question>,
    /// Alle.
    pub total: usize,
}

/// Merkt die widersprüchlichen Regeln eines Eintrags vor.
pub fn record(c: &Connection, entry: i64, rules: &[i64]) -> Result<(), DbError> {
    for r in rules {
        c.execute(
            "INSERT INTO rule_conflicts (entry_id, rule_id) VALUES (?1, ?2)",
            params![entry, r],
        )?;
    }
    Ok(())
}

/// Vergisst die offene Frage eines Eintrags.
pub fn clear(c: &Connection, entry: i64) -> Result<(), DbError> {
    c.execute("DELETE FROM rule_conflicts WHERE entry_id = ?1", [entry])?;
    Ok(())
}

/// Eine Regel ändert sich oder verschwindet: Ihre offenen Fragen gelten nicht
/// mehr, die Einträge werden neu ausgewertet.
pub fn reopen_for_rule(c: &Connection, rule: i64) -> Result<(), DbError> {
    c.execute(
        "UPDATE entries SET rules_done = 0 WHERE id IN \
         (SELECT entry_id FROM rule_conflicts WHERE rule_id = ?1)",
        [rule],
    )?;
    c.execute(
        "DELETE FROM rule_conflicts WHERE entry_id IN \
         (SELECT entry_id FROM rule_conflicts WHERE rule_id = ?1)",
        [rule],
    )?;
    Ok(())
}

/// Auswahl für einen Eintrag, nach Dokumentart; leer ohne offene Frage. Die
/// Rechte prüft der Aufrufer.
pub fn choices(c: &Connection, entry: i64) -> Result<Vec<Choice>, DbError> {
    let mut stmt = c.prepare(
        "SELECT d.id, d.name, r.name FROM rule_conflicts x \
         JOIN rules r ON r.id = x.rule_id JOIN doc_types d ON d.id = r.doc_type_id \
         WHERE x.entry_id = ?1 ORDER BY d.name COLLATE NOCASE, d.id, r.id",
    )?;
    let rows = stmt.query_map([entry], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out: Vec<Choice> = Vec::new();
    for row in rows {
        let (doc_type, name, rule) = row?;
        match out.last_mut().filter(|l| l.doc_type == doc_type) {
            Some(l) => l.rules.push(rule),
            None => out.push(Choice {
                doc_type,
                name,
                rules: vec![rule],
            }),
        }
    }
    Ok(out)
}

fn questions(
    c: &Connection,
    cond: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Questions, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT e.id, e.title {LEADING_SQL} AND {cond} ORDER BY e.id DESC"
    ))?;
    let rows = stmt
        .query_map(args, |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<(i64, String)>, _>>()?;
    let total = rows.len();
    let mut list = Vec::new();
    for (entry, title) in rows.into_iter().take(MAX_LISTED) {
        list.push(Question {
            entry,
            title,
            choices: choices(c, entry)?,
        });
    }
    Ok(Questions { list, total })
}

/// Offene Fragen zu eigenen Uploads und im eigenen privaten Bereich, nur wo
/// `user` schreiben darf.
pub fn mine(c: &Connection, user: i64) -> Result<Questions, DbError> {
    questions(
        c,
        &format!(
            "e.space_id IN ({}) AND (e.created_by = ?1 OR e.space_id IN \
             (SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1))",
            spaces::WRITABLE_IDS_SQL
        ),
        &[&user],
    )
}

/// Offene Fragen in einem Bereich; die Rechte prüft der Aufrufer.
pub fn in_space(c: &Connection, space: i64) -> Result<Questions, DbError> {
    questions(c, "e.space_id = ?1", &[&space])
}

/// Entscheidet eine Frage: Dokumentart aus der Auswahl setzen oder (`None`)
/// alles lassen, wie es ist. Wartende Anhänge am selben Ort folgen. `false`,
/// wenn die Frage nicht mehr offen ist oder die Dokumentart nicht zur Auswahl
/// steht.
fn settle(c: &Connection, entry: i64, doc_type: Option<i64>) -> Result<bool, DbError> {
    let choices = choices(c, entry)?;
    match doc_type {
        _ if choices.is_empty() => Ok(false),
        Some(t) if choices.iter().any(|o| o.doc_type == t) => rules::file_as(c, entry, t),
        Some(_) => Ok(false),
        None => {
            c.execute(
                "DELETE FROM rule_conflicts WHERE entry_id IN \
                 (SELECT k.id FROM entries k JOIN entries e ON e.id = ?1 \
                  WHERE k.id = e.id OR (k.parent_id = e.id AND k.space_id = e.space_id \
                    AND k.folder_id IS e.folder_id))",
                [entry],
            )?;
            Ok(true)
        }
    }
}

/// Entscheidet die Frage zu einem Eintrag (braucht „Schreiben“).
pub fn resolve(
    c: &mut Connection,
    user: i64,
    entry: i64,
    doc_type: Option<i64>,
) -> Result<Result<bool, Denied>, DbError> {
    let tx = c.transaction()?;
    if let Err(d) = entries::get(&tx, user, entry, Role::Write)? {
        return Ok(Err(d));
    }
    let done = settle(&tx, entry, doc_type)?;
    tx.commit()?;
    Ok(Ok(done))
}

// ---------------------------------------------------------------------------
// Bericht für Admins

/// Dateien eines geteilten Bereichs, bei denen dieselben Regeln streiten.
#[derive(Debug, Clone)]
pub struct Group {
    /// Bereich.
    pub space: i64,
    /// Name des Bereichs.
    pub space_name: String,
    /// Beteiligte Regeln als Schlüssel für das Formular.
    pub key: String,
    /// Zahl der Dateien.
    pub count: i64,
    /// Auswahl; Regelnamen nur mit „Schreiben“ im Bereich.
    pub choices: Vec<Choice>,
    /// Einige Dateien (ID und Titel); nur mit „Schreiben“ im Bereich.
    pub examples: Vec<(i64, String)>,
}

/// Bericht.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Gruppen, größte zuerst.
    pub groups: Vec<Group>,
    /// Offene Fragen in privaten Bereichen (nur die Zahl).
    pub private: i64,
}

/// Offene Fragen in geteilten Bereichen mit dem Schlüssel ihrer Gruppe.
fn keyed_sql() -> String {
    format!(
        "SELECT e.id, e.title, e.space_id, \
           (SELECT group_concat(x.rule_id, ',' ORDER BY x.rule_id) FROM rule_conflicts x \
            WHERE x.entry_id = e.id) AS key \
         {LEADING_SQL} AND e.space_id IN (SELECT id FROM spaces WHERE kind = 'shared')"
    )
}

/// Bericht für `admin` (dass es ein Admin ist, prüft die Route).
pub fn report(c: &Connection, admin: i64) -> Result<Report, DbError> {
    let mut stmt = c.prepare(&format!(
        "SELECT k.space_id, s.name, k.key, count(*), min(k.id) FROM ({}) k \
         JOIN spaces s ON s.id = k.space_id GROUP BY k.space_id, k.key \
         ORDER BY count(*) DESC, s.name COLLATE NOCASE, k.space_id, k.key LIMIT ?1",
        keyed_sql()
    ))?;
    let rows = stmt
        .query_map([MAX_GROUPS], |r| {
            Ok((
                Group {
                    space: r.get(0)?,
                    space_name: r.get(1)?,
                    key: r.get(2)?,
                    count: r.get(3)?,
                    choices: Vec::new(),
                    examples: Vec::new(),
                },
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut examples = c.prepare(&format!(
        "SELECT k.id, k.title FROM ({}) k WHERE k.space_id = ?1 AND k.key = ?2 \
         ORDER BY k.id DESC LIMIT 5",
        keyed_sql()
    ))?;
    let mut groups = Vec::new();
    for (mut g, sample) in rows {
        g.choices = choices(c, sample)?;
        if spaces::require(c, admin, g.space, Role::Write)?.is_ok() {
            g.examples = examples
                .query_map(params![g.space, g.key], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
        } else {
            for o in &mut g.choices {
                o.rules.clear();
            }
        }
        groups.push(g);
    }
    let private = c.query_row(
        &format!(
            "SELECT count(*) {LEADING_SQL} \
             AND e.space_id IN (SELECT id FROM spaces WHERE kind = 'private')"
        ),
        [],
        |r| r.get(0),
    )?;
    Ok(Report { groups, private })
}

/// Entscheidet eine Gruppe aus dem Bericht, höchstens [`MAX_BATCH`] Dateien auf
/// einmal. Liefert die Zahl der erledigten Dateien. Nur geteilte Bereiche; dass
/// es ein Admin ist, prüft die Route.
pub fn resolve_group(
    c: &mut Connection,
    space: i64,
    key: &str,
    doc_type: Option<i64>,
) -> Result<usize, DbError> {
    let tx = c.transaction()?;
    let ids = {
        let mut stmt = tx.prepare(&format!(
            "SELECT k.id FROM ({}) k WHERE k.space_id = ?1 AND k.key = ?2 ORDER BY k.id LIMIT ?3",
            keyed_sql()
        ))?;
        stmt.query_map(
            params![space, key, i64::try_from(MAX_BATCH).unwrap_or(i64::MAX)],
            |r| r.get::<_, i64>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?
    };
    let mut done = 0;
    for id in ids {
        done += usize::from(settle(&tx, id, doc_type)?);
    }
    tx.commit()?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::Db,
        entries::{Details, NewFile, classify, move_to, store_file},
        folders,
        keys::MasterKey,
        rules::{Draft, Raw, apply, create, delete, reapply_entry, sets_doc_type, update},
        tags, users,
    };

    struct World {
        _dir: tempfile::TempDir,
        db: Db,
        /// Verwaltet den Bereich.
        anna: i64,
        /// Darf schreiben.
        bob: i64,
        /// Darf lesen.
        rita: i64,
        /// Kein Mitglied (die Verwaltungsperson).
        eve: i64,
        space: i64,
        private: i64,
        invoice: i64,
        contract: i64,
    }

    async fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        let (ids, space, private, invoice, contract) = db
            .call(|c| {
                let mut ids = Vec::new();
                for n in ["anna", "bob", "rita", "eve"] {
                    ids.push(users::create(c, n, n, "$argon2id$dummy-hash-xx", false)?);
                }
                let space = spaces::create_shared(c, ids[0], "Haus")?.unwrap();
                for (u, r) in [(ids[1], Role::Write), (ids[2], Role::Read)] {
                    spaces::change_member(c, space, spaces::Change::Add(u, r))?.unwrap();
                }
                let private = c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [ids[0]],
                    |r| r.get(0),
                )?;
                let ty = |n: &str| {
                    c.query_row("SELECT id FROM doc_types WHERE name = ?1", [n], |r| {
                        r.get::<_, i64>(0)
                    })
                };
                Ok((ids.clone(), space, private, ty("Rechnung")?, ty("Vertrag")?))
            })
            .await
            .unwrap();
        World {
            _dir: dir,
            db,
            anna: ids[0],
            bob: ids[1],
            rita: ids[2],
            eve: ids[3],
            space,
            private,
            invoice,
            contract,
        }
    }

    fn by_name(name: &str, has: &str, doc_type: i64) -> Draft {
        let ty = doc_type.to_string();
        Draft::check(&Raw {
            name,
            enabled: true,
            match_kind: "none",
            name_has: has,
            add_tags: name,
            doc_type: &ty,
            ..Raw::default()
        })
        .unwrap()
    }

    impl World {
        async fn rule(&self, space: i64, d: Draft) -> i64 {
            let anna = self.anna;
            self.db
                .call(move |c| create(c, anna, space, &d))
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        }

        /// Zwei Regeln, die bei „strom“ verschiedene Dokumentarten wollen.
        async fn quarrel(&self, space: i64) -> (i64, i64) {
            (
                self.rule(space, by_name("A", "strom", self.invoice)).await,
                self.rule(space, by_name("B", "strom", self.contract)).await,
            )
        }

        async fn file(&self, user: i64, space: i64, name: &str, place: Details) -> i64 {
            let f = NewFile {
                space_id: space,
                title: name.into(),
                file_name: Some(name.into()),
                media_type: None,
                place: Some(place),
                parent: None,
            };
            store_file(&self.db, user, f, name.as_bytes(), 1000)
                .await
                .unwrap()
                .unwrap()
                .id
        }

        async fn attachment(&self, mail: i64, name: &str) -> i64 {
            let f = NewFile {
                space_id: self.space,
                title: name.into(),
                file_name: Some(name.into()),
                media_type: None,
                place: None,
                parent: Some(mail),
            };
            store_file(&self.db, self.bob, f, name.as_bytes(), 1000)
                .await
                .unwrap()
                .unwrap()
                .id
        }

        async fn apply(&self) -> usize {
            apply(&self.db, &crate::extract::tests::extractor()).await
        }

        /// Dokumentart, Ordner und Zahl der offenen Möglichkeiten.
        async fn state(&self, id: i64) -> (Option<i64>, Option<i64>, usize) {
            self.db
                .call(move |c| {
                    let (t, f) = c.query_row(
                        "SELECT doc_type_id, folder_id FROM entries WHERE id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    Ok((t, f, choices(c, id)?.len()))
                })
                .await
                .unwrap()
        }

        async fn answer(&self, user: i64, id: i64, t: Option<i64>) -> Result<bool, Denied> {
            self.db
                .call(move |c| resolve(c, user, id, t))
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn asks_instead_of_guessing() {
        let w = world().await;
        w.quarrel(w.space).await;
        let id = w
            .file(w.bob, w.space, "strom.txt", Details::default())
            .await;
        assert_eq!(w.apply().await, 1);
        let (t, folder, open) = w.state(id).await;
        assert_eq!((t, open), (None, 2));
        let (bob, anna, space, invoice) = (w.bob, w.anna, w.space, w.invoice);
        let (tags, mine, others, managed, other_type) =
            w.db.call(move |c| {
                let brief: i64 = c.query_row(
                    "SELECT id FROM doc_types WHERE name NOT IN ('Rechnung', 'Vertrag') LIMIT 1",
                    [],
                    |r| r.get(0),
                )?;
                Ok((
                    tags::of_entry(c, id)?,
                    mine(c, bob)?,
                    mine(c, anna)?,
                    in_space(c, space)?,
                    brief,
                ))
            })
            .await
            .unwrap();
        assert_eq!(tags, vec!["A", "B"], "Tags kommen trotzdem");
        assert_eq!((mine.total, others.total, managed.total), (1, 0, 1));
        assert_eq!(mine.list[0].choices[0].rules, vec!["A"]);

        // Nur mit „Schreiben“, nur aus der Auswahl.
        assert_eq!(
            w.answer(w.rita, id, Some(invoice)).await,
            Err(Denied::Forbidden)
        );
        assert_eq!(
            w.answer(w.eve, id, Some(invoice)).await,
            Err(Denied::NotFound)
        );
        assert_eq!(w.answer(w.bob, id, Some(other_type)).await, Ok(false));
        assert_eq!(w.answer(w.bob, id, Some(invoice)).await, Ok(true));
        let (t, moved, open) = w.state(id).await;
        assert_eq!((t, open), (Some(invoice), 0));
        assert_ne!(moved, folder);
        // Schon entschieden.
        assert_eq!(w.answer(w.bob, id, Some(w.contract)).await, Ok(false));
        assert_eq!(w.state(id).await.0, Some(invoice));
    }

    #[tokio::test]
    async fn attachments_follow_the_mail() {
        let w = world().await;
        w.quarrel(w.space).await;
        let mail = w
            .file(w.bob, w.space, "strom-mail.txt", Details::default())
            .await;
        let near = w.attachment(mail, "strom-anlage.txt").await;
        let plain = w.attachment(mail, "foto.txt").await;
        let away = w.attachment(mail, "extra.txt").await;
        let dated = w.attachment(mail, "alt.txt").await;
        // Liegt am selben Ort, hat aber ein eigenes Datum.
        w.db.call(move |c| {
            c.execute(
                "UPDATE entries SET doc_date = '2023-05-01' WHERE id = ?1",
                [dated],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let (bob, contract) = (w.bob, w.contract);
        // Einen Anhang hat jemand schon woanders hingelegt.
        w.db.call(move |c| {
            classify(
                c,
                bob,
                away,
                &Details {
                    doc_type: Some(contract),
                    ..Details::default()
                },
            )
        })
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        w.apply().await;
        assert_eq!(w.state(near).await.2, 2);
        let mine = w.db.call(move |c| mine(c, bob)).await.unwrap();
        assert_eq!(mine.total, 1, "der Anhang fragt nicht extra");
        assert_eq!(w.answer(w.bob, mail, Some(w.invoice)).await, Ok(true));
        let target = w.state(mail).await;
        assert_eq!(target.0, Some(w.invoice));
        assert_eq!(w.state(near).await, target);
        assert_eq!(w.state(plain).await, target);
        assert_eq!(w.state(away).await.0, Some(w.contract));
        let (t, folder, _) = w.state(dated).await;
        assert_eq!(t, Some(w.invoice));
        let label =
            w.db.call(move |c| Ok(folders::path(c, folder.unwrap())?.pop().unwrap().label))
                .await
                .unwrap();
        assert_eq!(label, "2023");

        // „Keine davon“ erledigt auch die Fragen der Anhänge.
        let mail = w
            .file(w.bob, w.space, "strom-zwei.txt", Details::default())
            .await;
        let near = w.attachment(mail, "strom-zwei-anlage.txt").await;
        w.apply().await;
        assert_eq!(w.answer(w.bob, mail, None).await, Ok(true));
        assert_eq!(w.state(mail).await.2 + w.state(near).await.2, 0);
        assert_eq!(w.state(near).await.0, None);
    }

    #[tokio::test]
    async fn sender_of_the_mail_counts_for_attachments() {
        let w = world().await;
        let mut d = by_name("S", "", w.invoice);
        d.sender_has = Some("stadtwerke".into());
        w.rule(w.space, d).await;
        let mail = w
            .file(
                w.bob,
                w.space,
                "a.txt",
                Details {
                    sender: Some("Stadtwerke".into()),
                    ..Details::default()
                },
            )
            .await;
        let part = w.attachment(mail, "b.txt").await;
        w.apply().await;
        assert_eq!(w.state(mail).await.0, Some(w.invoice));
        assert_eq!(w.state(part).await, w.state(mail).await);
        let tags = w.db.call(move |c| tags::of_entry(c, part)).await.unwrap();
        assert_eq!(tags, vec!["S"]);
    }

    #[tokio::test]
    async fn changed_rules_are_asked_again() {
        let w = world().await;
        let (_, b) = w.quarrel(w.space).await;
        let id = w
            .file(w.bob, w.space, "strom.txt", Details::default())
            .await;
        w.apply().await;
        let (anna, contract) = (w.anna, w.contract);
        // Nur umbenannt: Die Frage bleibt.
        w.db.call(move |c| {
            update(
                c,
                anna,
                b,
                &Draft {
                    name: "Neu".into(),
                    ..by_name("B", "strom", contract)
                },
            )
        })
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(w.state(id).await.2, 2);
        // Gelöscht: Übrig bleibt eine Regel, sie gilt.
        w.db.call(move |c| delete(c, anna, b))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(w.state(id).await.2, 0);
        assert_eq!(w.apply().await, 1);
        assert_eq!(w.state(id).await.0, Some(w.invoice));
    }

    #[tokio::test]
    async fn own_decisions_end_the_question() {
        let w = world().await;
        w.quarrel(w.space).await;
        let moved = w
            .file(w.anna, w.space, "strom-1.txt", Details::default())
            .await;
        let secret = w
            .file(w.anna, w.space, "strom-2.txt", Details::default())
            .await;
        w.apply().await;
        let (anna, private) = (w.anna, w.private);
        w.db.call(move |c| {
            move_to(c, anna, moved, private)?.unwrap();
            let d = Details {
                secret: true,
                ..Details::default()
            };
            classify(c, anna, secret, &d)?.unwrap().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(w.state(moved).await.2 + w.state(secret).await.2, 0);
        // Selbst gewählter Ordner: nur Tags, keine Frage.
        let folder =
            w.db.call(move |c| {
                let leaf = c.query_row(
                    "SELECT folder_id FROM entries WHERE id = ?1",
                    [secret],
                    |r| r.get::<_, i64>(0),
                )?;
                let space =
                    c.query_row("SELECT space_id FROM folders WHERE id = ?1", [leaf], |r| {
                        r.get(0)
                    })?;
                folders::create_free(c, anna, space, Some(leaf), "Eigenes")
            })
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let chosen = w
            .file(
                w.anna,
                w.space,
                "strom-3.txt",
                Details {
                    folder: Some(folder),
                    ..Details::default()
                },
            )
            .await;
        w.apply().await;
        assert_eq!(w.state(chosen).await, (None, Some(folder), 0));
        assert!(!w.db.call(move |c| sets_doc_type(c, chosen)).await.unwrap());
        let tags = w.db.call(move |c| tags::of_entry(c, chosen)).await.unwrap();
        assert_eq!(tags, vec!["A", "B"]);
    }

    #[tokio::test]
    async fn nothing_runs_after_top_secret_until_asked() {
        let w = world().await;
        w.rule(w.space, by_name("A", "strom", w.invoice)).await;
        let id = w
            .file(
                w.bob,
                w.space,
                "strom.txt",
                Details {
                    secret: true,
                    ..Details::default()
                },
            )
            .await;
        let bob = w.bob;
        w.db.call(move |c| classify(c, bob, id, &Details::default()))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(w.apply().await, 0);
        assert_eq!(w.state(id).await.0, None);
        assert_eq!(
            w.db.call(move |c| reapply_entry(c, bob, id)).await.unwrap(),
            Ok(true)
        );
        assert_eq!(w.apply().await, 1);
        assert_eq!(w.state(id).await.0, Some(w.invoice));
    }

    #[tokio::test]
    async fn files_unfiled_entries_and_those_of_deleted_accounts() {
        let w = world().await;
        w.rule(w.space, by_name("A", "strom", w.invoice)).await;
        let id = w
            .file(w.bob, w.space, "strom.txt", Details::default())
            .await;
        w.db.call(move |c| {
            c.execute(
                "UPDATE entries SET filed_at = NULL, folder_id = NULL, created_by = NULL WHERE id = ?1",
                [id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        w.apply().await;
        let (t, folder, _) = w.state(id).await;
        assert_eq!(t, Some(w.invoice));
        assert!(folder.is_some());
        // Die Regel nutzt die Dokumentart: Löschen geht nicht.
        let invoice = w.invoice;
        let refused =
            w.db.call(move |c| {
                c.execute("DELETE FROM entries", [])?;
                c.execute("DELETE FROM folders WHERE parent_id IS NOT NULL", [])?;
                c.execute("DELETE FROM folders", [])?;
                folders::delete_doc_type(c, invoice)
            })
            .await
            .unwrap();
        assert_eq!(refused, Err(folders::Refusal::InUse));
    }

    #[tokio::test]
    async fn admin_report_shows_no_names_without_access() {
        let w = world().await;
        w.quarrel(w.space).await;
        w.quarrel(w.private).await;
        for n in 0..3 {
            w.file(
                w.bob,
                w.space,
                &format!("strom-{n}.txt"),
                Details::default(),
            )
            .await;
        }
        let own = w
            .file(w.anna, w.private, "strom-privat.txt", Details::default())
            .await;
        w.apply().await;
        let (eve, bob, private, contract) = (w.eve, w.bob, w.private, w.contract);
        let (blind, seeing) =
            w.db.call(move |c| Ok((report(c, eve)?, report(c, bob)?)))
                .await
                .unwrap();
        assert_eq!((blind.groups.len(), blind.private), (1, 1));
        let g = blind.groups[0].clone();
        assert_eq!((g.space_name.as_str(), g.count), ("Haus", 3));
        assert!(g.examples.is_empty());
        assert!(g.choices.iter().all(|o| o.rules.is_empty()));
        assert_eq!(seeing.groups[0].examples.len(), 3);
        assert_eq!(seeing.groups[0].choices[0].rules, vec!["A"]);

        let private_key =
            w.db.call(|c| {
                Ok(c.query_row(
                    "SELECT group_concat(rule_id, ',' ORDER BY rule_id) FROM rule_conflicts \
                     GROUP BY entry_id ORDER BY entry_id DESC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .await
            .unwrap();
        let (none, done, again) =
            w.db.call(move |c| {
                Ok((
                    // Private Bereiche sind auch mit richtigem Schlüssel tabu.
                    resolve_group(c, private, &private_key, Some(contract))?,
                    resolve_group(c, g.space, &g.key, Some(contract))?,
                    resolve_group(c, g.space, &g.key, Some(contract))?,
                ))
            })
            .await
            .unwrap();
        assert_eq!((none, done, again), (0, 3, 0));
        assert_eq!(w.state(own).await.2, 2);
    }
}
