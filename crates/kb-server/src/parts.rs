//! Anhänge aus Outlook-Nachrichten als eigene, verknüpfte Einträge.
//!
//! Läuft im Hintergrund nach dem Hochladen, unabhängig von der Inhaltssuche:
//! Dateien mit Compound-File-Inhalt und Endung `.msg` werden im
//! Hilfsprozess geöffnet; ist es eine Nachricht, wird die Art bestätigt
//! (`application/vnd.ms-outlook`) und ihre Anhänge werden im selben Bereich und Ordner als
//! Einträge abgelegt, im Namen des Kontos, das die Nachricht hochgeladen hat
//! (mit dessen aktuellem Recht „Schreiben“). Nachrichten mit Haken „top
//! secret“ werden nie zerlegt. Anhänge von Anhängen werden nicht weiter
//! zerlegt (Tiefe 1).

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::{
    ablage::MAX_FILE,
    blobs,
    db::{Db, DbError},
    entries::{self, NewFile, OUTLOOK_MSG, StoreError},
    extract::{ExtractError, Extractor, MsgPart},
    quota::{self, Quota, Usage},
};

/// Es läuft höchstens ein Durchgang gleichzeitig.
static WORK: Semaphore = Semaphore::const_new(1);
/// Abstand bis zum nächsten Versuch nach einem Zeitlimit oder Lesefehler.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// Nachrichten, deren Anhänge gerade nicht abgelegt werden konnten. Steht nur im
/// Speicher; nach einem Neustart stellt der erste Durchgang es neu fest.
#[derive(Debug, Default)]
pub struct Waiting(Mutex<HashMap<i64, Wait>>);

#[derive(Debug, Clone, Copy)]
struct Wait {
    /// Datei der Nachricht: Eintragsnummern vergibt SQLite nach dem Löschen neu.
    blob: [u8; 32],
    why: Why,
}

/// Warum die Anhänge einer Nachricht noch fehlen.
#[derive(Debug, Clone, Copy)]
pub enum Why {
    /// Das Kontingent von `user` reicht nicht für `add`.
    Quota {
        /// Konto, das die Nachricht hochgeladen hat.
        user: i64,
        /// Was die Anhänge brauchen.
        add: Usage,
    },
    /// Vorübergehendes Problem: ab dann erneut versuchen.
    Until(Instant),
}

impl Waiting {
    fn lock(&self) -> MutexGuard<'_, HashMap<i64, Wait>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wartet die Nachricht `id` mit der Datei `blob`, und worauf?
    pub fn why(&self, id: i64, blob: &[u8; 32]) -> Option<Why> {
        self.lock()
            .get(&id)
            .filter(|w| w.blob == *blob)
            .map(|w| w.why)
    }

    /// „Regeln erneut anwenden“ für eine Nachricht: beim nächsten Durchgang versuchen.
    pub fn retry(&self, id: i64) {
        self.lock().remove(&id);
    }

    /// Dasselbe für alle Nachrichten eines Bereichs.
    pub fn retry_space(&self, c: &Connection, space: i64) -> Result<(), DbError> {
        for id in self.ids() {
            let here: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM entries WHERE id = ?1 AND space_id = ?2)",
                [id, space],
                |r| r.get(0),
            )?;
            if here {
                self.retry(id);
            }
        }
        Ok(())
    }

    fn put(&self, id: i64, blob: [u8; 32], why: Why) {
        self.lock().insert(id, Wait { blob, why });
    }

    /// Nimmt heraus, was wieder versucht werden kann oder nicht mehr offen ist.
    fn release(&self, c: &Connection, quota: Quota) -> Result<(), DbError> {
        let all = self.lock().clone();
        let mut used = HashMap::new();
        for (id, wait) in all {
            let open: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM entries e JOIN blobs b ON b.id = e.blob_id \
                 WHERE e.id = ?1 AND b.name = ?2 AND e.parts_done = 0)",
                params![id, wait.blob],
                |r| r.get(0),
            )?;
            let still = open
                && match wait.why {
                    Why::Until(t) => Instant::now() < t,
                    Why::Quota { user, add } => {
                        let used = match used.get(&user) {
                            Some(u) => *u,
                            None => *used.entry(user).or_insert(quota::usage(c, user)?),
                        };
                        quota::fits(used, quota, add).is_err()
                    }
                };
            if !still {
                self.retry(id);
            }
        }
        Ok(())
    }

    fn ids(&self) -> Vec<i64> {
        self.lock().keys().copied().collect()
    }
}

/// Nachricht, deren Anhänge noch fehlen.
struct Mail {
    id: i64,
    space: i64,
    user: Option<i64>,
    nested: bool,
    stored: blobs::Stored,
}

fn next(c: &Connection, skip: &[i64]) -> Result<Option<Mail>, DbError> {
    let skip = skip
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let row = c
        .query_row(
            &format!(
                "SELECT e.id, e.space_id, e.created_by, e.parent_id IS NOT NULL, \
                 b.name, b.sha256, b.size \
                 FROM entries e JOIN blobs b ON b.id = e.blob_id \
                 WHERE e.secret = 0 AND e.auto_paused = 0 AND e.parts_done = 0 \
                 AND (e.media_type = ?1 OR (e.media_type = ?2 AND lower(e.file_name) LIKE '%.msg')) \
                 AND e.id NOT IN ({skip}) ORDER BY e.id LIMIT 1"
            ),
            [OUTLOOK_MSG, entries::CFB],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, bool>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                    r.get::<_, Vec<u8>>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, space, user, nested, name, sha, size)) = row else {
        return Ok(None);
    };
    let (Ok(name), Ok(sha256), Ok(size)) = (name.try_into(), sha.try_into(), u64::try_from(size))
    else {
        // Kaputte Zeile: nicht wieder anfassen.
        done(c, id)?;
        return Ok(Some(Mail {
            id,
            space,
            user: None,
            nested: true,
            stored: blobs::Stored {
                name: [0; 32],
                sha256: [0; 32],
                size: 0,
            },
        }));
    };
    Ok(Some(Mail {
        id,
        space,
        user,
        nested,
        stored: blobs::Stored { name, sha256, size },
    }))
}

/// Der Hilfsprozess hat die Datei als Nachricht gelesen: Art bestätigen.
fn confirm(c: &Connection, id: i64) -> Result<(), DbError> {
    c.execute(
        "UPDATE entries SET media_type = ?2 WHERE id = ?1 AND secret = 0 AND media_type = ?3",
        params![id, OUTLOOK_MSG, entries::CFB],
    )?;
    Ok(())
}

fn done(c: &Connection, id: i64) -> Result<(), DbError> {
    c.execute("UPDATE entries SET parts_done = 1 WHERE id = ?1", [id])?;
    Ok(())
}

/// Startet einen Durchgang im Hintergrund.
pub fn fill_later(db: Db, x: Extractor) {
    tokio::spawn(async move {
        if fill(&db, &x).await > 0 {
            // Neue Einträge: Texte und Vorschauen nachholen (danach wieder hier).
            crate::texts::fill_later(db.clone(), x.clone());
            crate::previews::fill_later(db, x);
        } else {
            // Alles zerlegt: jetzt die Regeln (auch für die Anhänge).
            crate::rules::apply_later(db, x);
        }
    });
}

/// Zerlegt alle offenen Nachrichten; liefert die Zahl neuer Einträge.
pub async fn fill(db: &Db, x: &Extractor) -> usize {
    let Ok(_turn) = WORK.acquire().await else {
        return 0;
    };
    let mut created = 0;
    // Nur einmal je Durchgang: Was hier wieder drankommt und erneut scheitert,
    // wartet bis zum nächsten.
    let again = db.clone();
    let released = db
        .call(move |c| again.waiting_parts().release(c, again.quota()))
        .await;
    if let Err(e) = released {
        tracing::error!(error = %e, "Anhänge: DB-Fehler");
        return 0;
    }
    loop {
        let skip = db.waiting_parts().ids();
        let mail = match db.call(move |c| next(c, &skip)).await {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => {
                tracing::error!(error = %e, "Anhänge: DB-Fehler");
                break;
            }
        };
        let space = mail.space;
        let wait = |id: i64, why: Why| db.waiting_parts().put(id, mail.stored.name, why);
        let later = || Why::Until(Instant::now() + RETRY_AFTER);
        let (id, user) = match (mail.user, mail.nested) {
            (Some(u), false) => (mail.id, u),
            // Konto gelöscht oder selbst ein Anhang: nicht zerlegen.
            _ => {
                let id = mail.id;
                if db.call(move |c| done(c, id)).await.is_err() {
                    break;
                }
                continue;
            }
        };
        let data = match db.blobs().read_all(&mail.stored).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "Anhänge: Datei nicht lesbar");
                wait(id, later());
                continue;
            }
        };
        let parts = match x.msg_parts(data).await {
            Ok(p) => {
                if db.call(move |c| confirm(c, id)).await.is_err() {
                    break;
                }
                p
            }
            Err(ExtractError::Spawn(e)) => {
                tracing::error!(error = %e, "Anhänge: Hilfsprozess nicht startbar");
                break;
            }
            Err(ExtractError::Timeout | ExtractError::Killed) => {
                wait(id, later());
                continue;
            }
            Err(e) => {
                tracing::info!(error = %e, "Anhänge: nicht lesbar");
                if db.call(move |c| done(c, id)).await.is_err() {
                    break;
                }
                continue;
            }
        };
        if parts.skipped > 0 {
            tracing::info!(
                ausgelassen = parts.skipped,
                "Anhänge: eingebettete oder zu große Teile nicht übernommen"
            );
        }
        match store_parts(db, id, space, user, parts.files).await {
            Ok(Stored::All(n)) => created += n,
            Ok(Stored::Stopped(n)) => {
                created += n;
                // Nachricht verschoben oder „Ohne Auslesen“: offen lassen; ein
                // späterer Durchgang legt die Anhänge im neuen Bereich ab bzw.
                // gar nicht. Sonst (Recht weg, Nachricht gelöscht) erledigt.
                let moved = db
                    .call(move |c| {
                        Ok(c.query_row(
                            "SELECT EXISTS (SELECT 1 FROM entries WHERE id = ?1 \
                             AND (space_id != ?2 OR secret = 1))",
                            params![id, space],
                            |r| r.get::<_, bool>(0),
                        )?)
                    })
                    .await;
                match moved {
                    Ok(true) => {
                        wait(id, Why::Until(Instant::now()));
                        continue;
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
            Ok(Stored::NoRoom { created: n, add }) => {
                created += n;
                tracing::info!("Anhänge: Kontingent des Kontos reicht nicht");
                wait(id, Why::Quota { user, add });
                continue;
            }
            Err(e) => {
                tracing::error!(error = %e, "Anhänge: Ablegen fehlgeschlagen");
                wait(id, later());
                continue;
            }
        }
        if db.call(move |c| done(c, id)).await.is_err() {
            break;
        }
    }
    created
}

/// Ergebnis von [`store_parts`].
enum Stored {
    /// Alle Anhänge liegen ab (Zahl neuer Einträge).
    All(usize),
    /// Abgebrochen, weil ein Eintrag nicht angelegt werden durfte.
    Stopped(usize),
    /// Kontingent reicht nicht für die übrigen, die `add` brauchen. Angelegt
    /// ist nur dann schon etwas, wenn der Platz währenddessen ausging.
    NoRoom { created: usize, add: Usage },
}

/// Anhänge, die unter der Nachricht noch fehlen, jeder Inhalt nur einmal.
async fn missing(db: &Db, mail: i64, files: Vec<MsgPart>) -> Result<Vec<MsgPart>, DbError> {
    db.call(move |c| {
        let mut seen: HashSet<Vec<u8>> = c
            .prepare(
                "SELECT b.sha256 FROM entries e JOIN blobs b ON b.id = e.blob_id \
                 WHERE e.parent_id = ?1",
            )?
            .query_map([mail], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(files
            .into_iter()
            .filter(|p| !p.data.is_empty() && seen.insert(Sha256::digest(&p.data).to_vec()))
            .collect())
    })
    .await
}

/// Legt die Anhänge ab, jeden gleich mit der Nachricht verknüpft. Schon vorhandene (gleicher Inhalt
/// unter derselben Nachricht, z. B. nach einem Abbruch) werden übersprungen.
async fn store_parts(
    db: &Db,
    mail: i64,
    space: i64,
    user: i64,
    files: Vec<MsgPart>,
) -> Result<Stored, StoreError> {
    let files = missing(db, mail, files).await?;
    // Alle oder keiner: Halb abgelegt kämen Anhänge wieder, die jemand gelöscht
    // hat, um Platz für den Rest zu machen.
    let mut add = Usage {
        bytes: files.iter().map(|p| p.data.len() as u64).sum(),
        entries: files.len() as u64,
    };
    let quota = db.quota();
    if db
        .call(move |c| quota::check(c, user, quota, add))
        .await?
        .is_err()
    {
        return Ok(Stored::NoRoom { created: 0, add });
    }
    let mut created = 0;
    for part in files {
        let file_name = entries::normalize_file_name(&part.name).unwrap_or_else(|| "Anhang".into());
        let title = entries::normalize_title(
            &file_name
                .chars()
                .take(entries::MAX_TITLE)
                .collect::<String>(),
        )
        .unwrap_or_else(|| "Anhang".into());
        let head = part.data.get(..16).unwrap_or(&part.data);
        let new = NewFile {
            space_id: space,
            title,
            file_name: Some(file_name),
            media_type: entries::sniff(head).map(str::to_owned),
            place: None,
            parent: Some(mail),
        };
        match entries::store_file(db, user, new, &part.data[..], MAX_FILE).await {
            Ok(Ok(_)) => {
                created += 1;
                add.bytes = add.bytes.saturating_sub(part.data.len() as u64);
                add.entries = add.entries.saturating_sub(1);
            }
            // Recht „Schreiben“ weg, oder die Nachricht ist inzwischen weg,
            // „Ohne Auslesen“ oder verschoben: nichts weiter ablegen.
            Ok(Err(_)) => return Ok(Stored::Stopped(created)),
            Err(StoreError::Full(_)) => return Ok(Stored::NoRoom { created, add }),
            Err(e) => return Err(e),
        }
    }
    Ok(Stored::All(created))
}

/// Anhänge einer Nachricht bzw. die Nachricht zu einem Anhang, für die
/// Eintragsseite. Nur Einträge im selben Bereich (den `user` lesen darf, weil
/// er den Eintrag selbst sieht).
#[derive(Debug, Clone, Default)]
pub struct Related {
    /// Nachricht, zu der dieser Eintrag gehört.
    pub parent: Option<(i64, String)>,
    /// Anhänge dieser Nachricht.
    pub children: Vec<(i64, String)>,
}

/// Lädt die Verknüpfungen eines Eintrags.
pub fn related(c: &Connection, entry: i64) -> Result<Related, DbError> {
    let parent = c
        .query_row(
            "SELECT p.id, p.title FROM entries e JOIN entries p ON p.id = e.parent_id \
             WHERE e.id = ?1 AND p.space_id = e.space_id",
            [entry],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut stmt = c.prepare(
        "SELECT k.id, k.title FROM entries k JOIN entries e ON e.id = k.parent_id \
         WHERE e.id = ?1 AND k.space_id = e.space_id ORDER BY k.id LIMIT 100",
    )?;
    let children = stmt
        .query_map([entry], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Related { parent, children })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{Cursor, Write};

    use super::*;
    use crate::{
        entries::{Details, classify, store_file},
        extract::{decode_parts, tests::extractor, tests::minimal_pdf},
        folders,
        keys::MasterKey,
        spaces, users,
    };

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// Nachricht mit Datei-Anhängen.
    pub(crate) fn mail(parts: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut f = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        f.create_stream("/__properties_version1.0")
            .unwrap()
            .write_all(&[0; 32])
            .unwrap();
        f.create_stream("/__substg1.0_0037001F")
            .unwrap()
            .write_all(&utf16("Mit Anhang"))
            .unwrap();
        for (i, (name, data)) in parts.iter().enumerate() {
            let st = format!("/__attach_version1.0_#{i:08X}");
            f.create_storage(&st).unwrap();
            f.create_stream(format!("{st}/__substg1.0_3707001F"))
                .unwrap()
                .write_all(&utf16(name))
                .unwrap();
            f.create_stream(format!("{st}/__substg1.0_37010102"))
                .unwrap()
                .write_all(data)
                .unwrap();
        }
        f.flush().unwrap();
        f.into_inner().into_inner()
    }

    #[test]
    fn decoder_is_strict() {
        let mut ok = b"KBA1".to_vec();
        ok.extend_from_slice(&3u32.to_le_bytes());
        ok.extend_from_slice(b"a.b");
        ok.extend_from_slice(&2u64.to_le_bytes());
        ok.extend_from_slice(b"xy");
        ok.extend_from_slice(&u32::MAX.to_le_bytes());
        ok.extend_from_slice(&5u32.to_le_bytes());
        let p = decode_parts(&ok).unwrap();
        assert_eq!((p.files.len(), p.skipped), (1, 5));
        assert_eq!(p.files[0].data, b"xy");
        // Abgeschnitten, Rest übrig, falsche Kennung, Länge über das Ende.
        for bad in [
            &ok[..ok.len() - 1],
            &[ok.as_slice(), b"!"].concat()[..],
            &[b"KBA2", &ok[4..]].concat()[..],
        ] {
            assert!(decode_parts(bad).is_none());
        }
        let mut long = b"KBA1".to_vec();
        long.extend_from_slice(&1u32.to_le_bytes());
        long.extend_from_slice(b"a");
        long.extend_from_slice(&u64::MAX.to_le_bytes());
        assert!(decode_parts(&long).is_none());
    }

    #[tokio::test]
    async fn attachments_become_linked_entries() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[9; 32])).unwrap();
        let x = extractor();
        let (anna, bob, space, free) = db
            .call(|c| {
                let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
                let bob = users::create(c, "bob", "Bob", "$argon2id$dummy-hash-xx", false)?;
                let space = spaces::create_shared(c, anna, "Post")?.unwrap();
                spaces::change_member(c, space, spaces::Change::Add(bob, spaces::Role::Write))?
                    .unwrap();
                let leaf = folders::fixed_leaf(c, space, None, 2025, anna)?;
                let free = folders::create_free(c, anna, space, leaf, "Briefe")?
                    .unwrap()
                    .unwrap();
                Ok((anna, bob, space, free))
            })
            .await
            .unwrap();
        let upload = |user: i64, name: &str, data: Vec<u8>, secret: bool| {
            let db = db.clone();
            let f = NewFile {
                space_id: space,
                title: name.into(),
                file_name: Some(name.into()),
                media_type: entries::sniff(&data).map(str::to_owned),
                place: Some(Details {
                    folder: Some(free),
                    doc_date: Some("2025-04-01".into()),
                    secret,
                    content_search: true,
                    ..Details::default()
                }),
                parent: None,
            };
            async move {
                store_file(&db, user, f, &data[..], MAX_FILE)
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }
        };
        let pdf = minimal_pdf("Anhang Text");
        let m = upload(
            anna,
            "post.msg",
            mail(&[("../rechnung.pdf", pdf.clone()), ("leer.txt", Vec::new())]),
            false,
        )
        .await;
        let secret = upload(
            anna,
            "geheim.msg",
            mail(&[("a.txt", b"geheim".to_vec())]),
            true,
        )
        .await;
        // Bob lädt hoch und verliert danach das Recht „Schreiben“.
        let lost = upload(bob, "bob.msg", mail(&[("b.txt", b"bob".to_vec())]), false).await;
        db.call(move |c| {
            spaces::change_member(c, space, spaces::Change::SetRole(bob, spaces::Role::Read))?
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        crate::texts::fill(&db, &x).await;
        assert_eq!(fill(&db, &x).await, 1);
        // Zweiter Durchgang: nichts doppelt.
        assert_eq!(fill(&db, &x).await, 0);

        let (rel, child) = db
            .call(move |c| {
                let rel = related(c, m)?;
                let child = rel.children.first().map(|(id, _)| *id).unwrap();
                Ok((
                    rel,
                    entries::get(c, anna, child, spaces::Role::Read)?.unwrap(),
                ))
            })
            .await
            .unwrap();
        assert_eq!(rel.children.len(), 1, "leere Anhänge werden ausgelassen");
        assert_eq!(child.title, "rechnung.pdf");
        assert_eq!(child.file_name.as_deref(), Some("rechnung.pdf"));
        assert_eq!(child.media_type.as_deref(), Some("application/pdf"));
        assert_eq!(child.folder_id, Some(free));
        assert!(child.filed);
        let back = db.call(move |c| related(c, child.id)).await.unwrap();
        assert_eq!(back.parent.map(|p| p.0), Some(m));

        // Kontingent reicht nur für einen von zwei Anhängen: keiner kommt.
        let two = mail(&[("c.txt", b"c".to_vec()), ("d.txt", b"d".to_vec())]);
        let full = upload(anna, "voll.msg", two, false).await;
        let entries = db
            .call(move |c| Ok(quota::usage(c, anna)?.entries))
            .await
            .unwrap();
        let tight = db.clone().with_quota(Quota {
            bytes: MAX_FILE,
            entries: entries + 1,
        });
        assert_eq!(fill(&tight, &x).await, 0);
        let rel = db.call(move |c| related(c, full)).await.unwrap();
        assert!(rel.children.is_empty());
        // Sie wartet auch im nächsten Durchgang, bis der Platz für beide reicht.
        assert_eq!(fill(&tight, &x).await, 0);
        let blob: [u8; 32] = db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT b.name FROM entries e JOIN blobs b ON b.id = e.blob_id WHERE e.id = ?1",
                    [full],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        let why = tight.waiting_parts().why(full, &blob);
        assert!(matches!(why, Some(Why::Quota { user, .. }) if user == anna));
        assert_eq!(fill(&db, &x).await, 2);
        assert!(db.waiting_parts().why(full, &blob).is_none());

        // Geheime Nachricht: nie zerlegt; Bob ohne Schreibrecht: nichts abgelegt.
        let counts = db
            .call(move |c| {
                let n = |id: i64| {
                    c.query_row(
                        "SELECT count(*) FROM entries WHERE parent_id = ?1",
                        [id],
                        |r| r.get::<_, i64>(0),
                    )
                };
                Ok((n(secret)?, n(lost)?))
            })
            .await
            .unwrap();
        assert_eq!(counts, (0, 0));

        // Der Anhang bekommt seinen Text wie jede Datei.
        crate::texts::fill(&db, &x).await;
        let text = db
            .call(move |c| crate::texts::for_entry(c, anna, child.id))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(text, crate::texts::State::Ready { .. }));

        // Wird die Nachricht später geheim, bleiben vorhandene Anhänge; neue gibt es nicht.
        let hide = Details {
            secret: true,
            ..Details::default()
        };
        db.call(move |c| {
            classify(c, anna, m, &hide)?.unwrap().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(fill(&db, &x).await, 0);
    }

    #[tokio::test]
    async fn same_mail_again_and_parts_stay_flat() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[8; 32])).unwrap();
        let x = extractor();
        let (anna, own, shared) = db
            .call(|c| {
                let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
                let own: i64 = c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [anna],
                    |r| r.get(0),
                )?;
                let shared = spaces::create_shared(c, anna, "Post")?.unwrap();
                Ok((anna, own, shared))
            })
            .await
            .unwrap();
        // Eine Nachricht, deren Anhang selbst eine Nachricht ist.
        let inner = mail(&[("tief.txt", b"tief".to_vec())]);
        let outer = mail(&[("weiter.msg", inner)]);
        let upload = |space: i64| {
            let (db, data) = (db.clone(), outer.clone());
            async move {
                let f = NewFile {
                    space_id: space,
                    title: "post.msg".into(),
                    file_name: Some("post.msg".into()),
                    media_type: entries::sniff(&data).map(str::to_owned),
                    place: None,
                    parent: None,
                };
                store_file(&db, anna, f, &data[..], MAX_FILE)
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }
        };
        let first = upload(shared).await;
        crate::texts::fill(&db, &x).await;
        assert_eq!(fill(&db, &x).await, 1);

        // Dieselbe Datei noch einmal, anderer Bereich: Text liegt schon vor,
        // trotzdem bekommt auch dieser Eintrag seinen Anhang.
        let second = upload(own).await;
        crate::texts::fill(&db, &x).await;
        assert_eq!(fill(&db, &x).await, 1);

        // Nachricht löschen: der Anhang (selbst eine Nachricht) wird trotzdem
        // nie weiter zerlegt.
        db.call(move |c| {
            c.execute("DELETE FROM entries WHERE id IN (?1, ?2)", [first, second])?;
            Ok(())
        })
        .await
        .unwrap();
        crate::texts::fill(&db, &x).await;
        assert_eq!(fill(&db, &x).await, 0);
        let (msgs, total) = db
            .call(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FILTER (WHERE media_type IN (?1, ?2)), count(*) FROM entries",
                    [OUTLOOK_MSG, entries::CFB],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(
            (msgs, total),
            (2, 2),
            "nur die zwei Anhänge, nichts darunter"
        );
    }

    #[tokio::test]
    async fn waiting_mails_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        db.call(|c| {
            let anna = users::create(c, "anna", "Anna", "$argon2id$dummy-hash-xx", false)?;
            let space = spaces::create_shared(c, anna, "Post")?.unwrap();
            let other = spaces::create_shared(c, anna, "Rest")?.unwrap();
            for (id, space) in [(1, space), (2, space), (3, other), (4, space)] {
                let name = [u8::try_from(id).unwrap(); 32];
                c.execute(
                    "INSERT INTO blobs VALUES (?1, ?2, ?2, 1, 0)",
                    params![id, name],
                )?;
                c.execute(
                    "INSERT INTO entries (id, space_id, kind, title, blob_id, created_by, \
                     created_at, updated_at) VALUES (?1, ?2, 'file', 'x', ?1, ?3, 0, 0)",
                    [id, space, anna],
                )?;
            }
            let w = Waiting::default();
            let now = Instant::now();
            let ids = |w: &Waiting| {
                let mut ids = w.ids();
                ids.sort_unstable();
                ids
            };
            w.put(1, [1; 32], Why::Until(now));
            for id in 2..=3 {
                w.put(i64::from(id), [id; 32], Why::Until(now + RETRY_AFTER));
            }
            // Nummer neu vergeben, und Eintrag gibt es nicht mehr.
            w.put(4, [9; 32], Why::Until(now + RETRY_AFTER));
            w.put(99, [9; 32], Why::Until(now + RETRY_AFTER));
            assert!(w.why(4, &[9; 32]).is_some());
            assert!(w.why(4, &[4; 32]).is_none());
            w.release(c, Quota::default())?;
            assert_eq!(ids(&w), [2, 3]);
            // Es zählt der Bereich, in dem die Nachricht jetzt liegt.
            c.execute("UPDATE entries SET space_id = ?1 WHERE id = 2", [other])?;
            w.retry_space(c, space)?;
            assert_eq!(ids(&w), [2, 3]);
            w.retry_space(c, other)?;
            assert!(ids(&w).is_empty());
            Ok(())
        })
        .await
        .unwrap();
    }
}
