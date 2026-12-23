//! Text aus Dateien: TXT, JSON, PDF und Outlook-Nachrichten (.msg).
//!
//! Gespeichert wird der Text nur bei aktivierter Inhaltssuche;
//! im Standard und bei „top secret“ nie.
//!
//! Wie die Vorschaubilder gehört der Text zum Blob und entsteht im Hintergrund
//! im isolierten Hilfsprozess. Welche Art ausgelesen wird, entscheiden Inhalt
//! und Endung zusammen: PDF nur, wenn die Typ-Erkennung am Inhalt „PDF“ sagt;
//! TXT und JSON nur bei passender Endung und ohne erkannten Binär-Typ, und der
//! Hilfsprozess lehnt ab, was dann doch kein Text bzw. kein JSON ist. .msg nur
//! bei Compound-File-Inhalt und Endung `.msg`.

use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Semaphore;

use crate::{
    blobs::Stored,
    db::{Db, DbError},
    entries,
    extract::{ExtractError, Extractor, Kind},
    spaces::{Denied, Role},
    token,
};

/// Endungen, die als Klartext gelesen werden.
const TEXT_EXTENSIONS: [&str; 12] = [
    "txt", "md", "markdown", "csv", "tsv", "log", "ini", "conf", "toml", "yaml", "yml", "xml",
];
/// So viele Zeichen zeigt die Eintragsseite.
pub const EXCERPT_CHARS: i64 = 3000;

/// Es läuft höchstens ein Durchgang gleichzeitig.
static WORK: Semaphore = Semaphore::const_new(1);
/// Blobs, die in diesem Lauf des Dienstes übersprungen werden (vorübergehende
/// Fehler; nach einem Neustart neuer Versuch).
static SKIPPED: std::sync::Mutex<Vec<i64>> = std::sync::Mutex::new(Vec::new());

/// Welche Extraktion zu einer Datei passt.
pub fn kind_for(media_type: Option<&str>, file_name: Option<&str>) -> Option<Kind> {
    let ext = file_name
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase());
    match (media_type, ext.as_deref()) {
        (Some("application/pdf"), _) => Some(Kind::Pdf),
        (Some(entries::CFB), Some("msg")) | (Some(entries::OUTLOOK_MSG), _) => Some(Kind::Msg),
        // Ein am Inhalt erkannter anderer Typ (Bild, ZIP …) wird nie als Text gelesen.
        (Some("text/plain" | "application/json") | None, Some("json")) => Some(Kind::Json),
        (Some("text/plain") | None, Some(e)) if TEXT_EXTENSIONS.contains(&e) => Some(Kind::Text),
        _ => None,
    }
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Text => "text",
        Kind::Json => "json",
        Kind::Pdf => "pdf",
        Kind::Msg => "msg",
    }
}

/// Stand des Textes für die Eintragsseite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Diese Datei hat keinen Text (Bild, unbekannte Art).
    NotApplicable,
    /// „Manuelle Eingabe / top secret“: wird nicht maschinell gelesen.
    Secret,
    /// Inhaltssuche aus (Standard): kein Text gespeichert.
    Off,
    /// Wird noch ausgelesen.
    Pending,
    /// Ließ sich nicht lesen.
    Failed,
    /// Anfang des Textes und ob er länger ist.
    Ready {
        /// Die ersten [`EXCERPT_CHARS`] Zeichen.
        excerpt: String,
        /// Text ist länger als der Auszug.
        more: bool,
    },
}

/// Text eines Eintrags, wenn `user` ihn lesen darf.
pub fn for_entry(c: &Connection, user: i64, id: i64) -> Result<Result<State, Denied>, DbError> {
    let entry = match entries::get(c, user, id, Role::Read)? {
        Ok(e) => e,
        Err(d) => return Ok(Err(d)),
    };
    // „Top secret“: nie gelesen und nie angezeigt, auch wenn dieselbe Datei
    // anderswo ohne den Haken liegt.
    if entry.secret {
        return Ok(Ok(State::Secret));
    }
    let readable = kind_for(entry.media_type.as_deref(), entry.file_name.as_deref()).is_some();
    if !entry.content_search {
        return Ok(Ok(if readable {
            State::Off
        } else {
            State::NotApplicable
        }));
    }
    let row: Option<(Option<String>, Option<i64>)> = c
        .query_row(
            "SELECT substr(t.body, 1, ?2), length(t.body) FROM texts t \
             JOIN entries e ON e.blob_id = t.blob_id WHERE e.id = ?1",
            params![id, EXCERPT_CHARS],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(Ok(match row {
        Some((Some(excerpt), len)) => State::Ready {
            excerpt,
            more: len.unwrap_or(0) > EXCERPT_CHARS,
        },
        Some((None, _)) => State::Failed,
        None if readable => State::Pending,
        None => State::NotApplicable,
    }))
}

/// Nächster Blob, dessen Text fehlt, mit der passenden Art.
fn next_missing(c: &Connection, skip: &[i64]) -> Result<Option<(i64, Stored, Kind)>, DbError> {
    // Alles hier sind Konstanten bzw. Zahlen aus der DB, kein Text von außen.
    let skip = skip
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let exts = TEXT_EXTENSIONS
        .iter()
        .chain(&["json"])
        .map(|e| format!("lower(e.file_name) LIKE '%.{e}'"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut stmt = c.prepare(&format!(
        "SELECT b.id, b.name, b.sha256, b.size, e.media_type, e.file_name \
         FROM blobs b JOIN entries e ON e.blob_id = b.id \
         WHERE NOT EXISTS (SELECT 1 FROM texts t WHERE t.blob_id = b.id) \
         AND b.id NOT IN ({skip}) AND e.secret = 0 AND e.content_search = 1 \
         AND (e.media_type = 'application/pdf' \
              OR e.media_type = 'application/vnd.ms-outlook' \
              OR (e.media_type = 'application/x-cfb' AND lower(e.file_name) LIKE '%.msg') \
              OR ((e.media_type IS NULL OR e.media_type IN ('text/plain', 'application/json')) \
                  AND ({exts}))) \
         ORDER BY b.id DESC"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Vec<u8>>(1)?,
            r.get::<_, Vec<u8>>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    })?;
    for row in rows {
        let (id, name, sha, size, media, file) = row?;
        let Some(kind) = kind_for(media.as_deref(), file.as_deref()) else {
            continue;
        };
        let (Ok(name), Ok(sha256), Ok(size)) =
            (name.try_into(), sha.try_into(), u64::try_from(size))
        else {
            continue;
        };
        return Ok(Some((id, Stored { name, sha256, size }, kind)));
    }
    Ok(None)
}

/// Ergebnis eines Versuchs.
pub(crate) enum Extracted {
    /// Text.
    Done(String),
    /// Kein lesbarer Text: vermerken, nicht erneut versuchen.
    Impossible,
    /// Hilfsprozess nicht startbar: Durchgang abbrechen.
    Retry,
    /// Vorübergehend (Lesefehler, Zeitlimit): in diesem Lauf überspringen.
    Skip,
}

pub(crate) async fn run(db: &Db, x: &Extractor, stored: &Stored, kind: Kind) -> Extracted {
    let data = match db.blobs().read_all(stored).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "Text: Datei nicht lesbar");
            return Extracted::Skip;
        }
    };
    match x.extract(kind, data).await {
        Ok(t) => Extracted::Done(t),
        Err(ExtractError::Spawn(e)) => {
            tracing::error!(error = %e, "Text: Hilfsprozess nicht startbar");
            Extracted::Retry
        }
        Err(e @ (ExtractError::Timeout | ExtractError::Killed)) => {
            tracing::warn!(error = %e, "Text: später erneut");
            Extracted::Skip
        }
        Err(e) => {
            tracing::info!(error = %e, "Text: nicht lesbar");
            Extracted::Impossible
        }
    }
}

/// Liest im Hintergrund alle fehlenden Texte aus.
pub fn fill_later(db: Db, x: Extractor) {
    tokio::spawn(async move {
        fill(&db, &x).await;
        // Erst gelesene Nachrichten sind bestätigt: dann ihre Anhänge lösen.
        crate::parts::fill_later(db, x);
    });
}

/// Liest alle fehlenden Texte aus, einen nach dem anderen.
pub(crate) async fn fill(db: &Db, x: &Extractor) {
    let Ok(_turn) = WORK.acquire().await else {
        return;
    };
    loop {
        let skip = SKIPPED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (blob_id, stored, kind) = match db.call(move |c| next_missing(c, &skip)).await {
            Ok(Some(n)) => n,
            Ok(None) => break,
            Err(e) => {
                tracing::error!(error = %e, "Text: DB-Fehler");
                break;
            }
        };
        let body = match run(db, x, &stored, kind).await {
            Extracted::Done(t) => Some(t),
            Extracted::Impossible => None,
            Extracted::Retry => break,
            Extracted::Skip => {
                SKIPPED
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(blob_id);
                continue;
            }
        };
        let saved = db
            .call(move |c| {
                let tx = c.transaction()?;
                // Der Blob kann inzwischen gelöscht sein, oder kein Eintrag mit
                // ihm will den Text mehr (Inhaltssuche aus, „top secret“).
                let n = tx.execute(
                    "INSERT INTO texts (blob_id, kind, body, created_at) \
                     SELECT id, ?2, ?3, ?4 FROM blobs WHERE id = ?1 \
                     AND EXISTS (SELECT 1 FROM entries WHERE blob_id = ?1 \
                                 AND secret = 0 AND content_search = 1) \
                     ON CONFLICT (blob_id) DO NOTHING",
                    params![blob_id, kind_name(kind), body, token::now()],
                )?;
                // Gelesener Text bestätigt die Art: Einträge ohne Typ bekommen ihn.
                let media = match kind {
                    Kind::Text => Some("text/plain"),
                    Kind::Json => Some("application/json"),
                    Kind::Msg => Some(entries::OUTLOOK_MSG),
                    Kind::Pdf => None,
                };
                if let (1, true, Some(m)) = (n, body.is_some(), media) {
                    tx.execute(
                        "UPDATE entries SET media_type = ?2 \
                         WHERE blob_id = ?1 AND secret = 0 \
                         AND (media_type IS NULL OR media_type = 'application/x-cfb')",
                        params![blob_id, m],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await;
        if let Err(e) = saved {
            tracing::error!(error = %e, "Text: Speichern fehlgeschlagen");
            break;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        entries::{Details, NewFile, classify, store_file},
        extract::tests::{extractor, minimal_pdf},
        keys::MasterKey,
        spaces::{self, Denied},
        users,
    };

    #[test]
    fn kind_needs_content_and_extension() {
        assert_eq!(
            kind_for(Some("application/pdf"), Some("x.txt")),
            Some(Kind::Pdf)
        );
        assert_eq!(kind_for(None, Some("Notiz.TXT")), Some(Kind::Text));
        assert_eq!(kind_for(None, Some("daten.json")), Some(Kind::Json));
        // Am Inhalt erkanntes Bild mit Text-Endung: nie als Text lesen.
        assert_eq!(kind_for(Some("image/png"), Some("tarnung.txt")), None);
        assert_eq!(kind_for(None, Some("bericht.pdf")), None);
        assert_eq!(
            kind_for(Some(entries::CFB), Some("Post.MSG")),
            Some(Kind::Msg)
        );
        assert_eq!(kind_for(Some(entries::CFB), Some("alt.doc")), None);
        assert_eq!(kind_for(None, Some("post.msg")), None);
        assert_eq!(kind_for(None, Some("ohne")), None);
        assert_eq!(kind_for(None, None), None);
    }

    #[tokio::test]
    async fn msg_in_sandbox() {
        let out = extractor().extract(Kind::Msg, minimal_msg()).await;
        assert_eq!(
            out.unwrap(),
            "Betreff: Hallo\nVon: Bob <bob@example.org>\n\nText der Mail"
        );
    }

    #[tokio::test]
    async fn texts_are_extracted_once_and_need_rights() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        let (anna, eve, space) = db
            .call(|c| {
                let anna = users::create(c, "anna", "anna", "$argon2id$dummy-hash-xx", false)?;
                let eve = users::create(c, "eve", "eve", "$argon2id$dummy-hash-xx", false)?;
                let space: i64 = c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [anna],
                    |r| r.get(0),
                )?;
                Ok((anna, eve, space))
            })
            .await
            .unwrap();
        let add = |name: &str, media: Option<&str>, data: Vec<u8>| {
            let db = db.clone();
            let f = NewFile {
                space_id: space,
                title: name.into(),
                file_name: Some(name.into()),
                media_type: media.map(str::to_owned),
                place: Some(Details {
                    content_search: true,
                    ..Details::default()
                }),
                parent: None,
            };
            async move {
                store_file(&db, anna, f, &data[..], 100_000)
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }
        };
        let txt = add("notiz.txt", None, b"Einkaufsliste: Milch".to_vec()).await;
        let pdf = add(
            "r.pdf",
            Some("application/pdf"),
            minimal_pdf("Rechnung 4711"),
        )
        .await;
        let bad = add("kaputt.json", None, b"{kein json".to_vec()).await;
        let img = add("bild.txt", Some("image/png"), b"\x89PNG....".to_vec()).await;
        let mail = add("post.msg", Some(entries::CFB), minimal_msg()).await;
        let state = |user, id| {
            let db = db.clone();
            async move { db.call(move |c| for_entry(c, user, id)).await.unwrap() }
        };
        assert_eq!(state(anna, txt).await.unwrap(), State::Pending);
        fill(&db, &extractor()).await;
        let State::Ready { excerpt, more } = state(anna, txt).await.unwrap() else {
            panic!("kein Text");
        };
        assert_eq!((excerpt.as_str(), more), ("Einkaufsliste: Milch", false));
        let State::Ready { excerpt, .. } = state(anna, pdf).await.unwrap() else {
            panic!("kein PDF-Text");
        };
        assert!(excerpt.contains("Rechnung 4711"));
        assert_eq!(state(anna, bad).await.unwrap(), State::Failed);
        let State::Ready { excerpt, .. } = state(anna, mail).await.unwrap() else {
            panic!("kein Text aus .msg");
        };
        assert_eq!(
            excerpt,
            "Betreff: Hallo\nVon: Bob <bob@example.org>\n\nText der Mail"
        );
        assert_eq!(state(anna, img).await.unwrap(), State::NotApplicable);
        assert_eq!(state(eve, txt).await.unwrap_err(), Denied::NotFound);
        // Gelesener Text bestätigt den Typ.
        let media: Option<String> = db
            .call(move |c| {
                Ok(
                    c.query_row("SELECT media_type FROM entries WHERE id = ?1", [txt], |r| {
                        r.get(0)
                    })?,
                )
            })
            .await
            .unwrap();
        assert_eq!(media.as_deref(), Some("text/plain"));
        let media: Option<String> = db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT media_type FROM entries WHERE id = ?1",
                    [mail],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(media.as_deref(), Some(entries::OUTLOOK_MSG));

        // Geheim und wieder offen: die Inhaltssuche bleibt aus, bis sie wieder
        // eingeschaltet wird; dann wird die bestätigte Nachricht neu gelesen.
        for secret in [true, false] {
            let d = Details {
                secret,
                ..Details::default()
            };
            db.call(move |c| {
                classify(c, anna, mail, &d)?.unwrap().unwrap();
                Ok(())
            })
            .await
            .unwrap();
        }
        assert_eq!(state(anna, mail).await.unwrap(), State::Off);
        db.call(move |c| {
            assert_eq!(entries::set_content_search(c, anna, mail, true)?, Ok(true));
            Ok(())
        })
        .await
        .unwrap();
        fill(&db, &extractor()).await;
        assert!(matches!(
            state(anna, mail).await.unwrap(),
            State::Ready { .. }
        ));
    }

    /// Kleine Outlook-Nachricht (Compound File mit den nötigen Streams).
    pub(crate) fn minimal_msg() -> Vec<u8> {
        use std::io::{Cursor, Write};
        let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let mut f = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        f.create_stream("/__properties_version1.0")
            .unwrap()
            .write_all(&[0; 32])
            .unwrap();
        for (name, value) in [
            ("/__substg1.0_0037001F", "Hallo"),
            ("/__substg1.0_0C1A001F", "Bob"),
            ("/__substg1.0_5D01001F", "bob@example.org"),
            ("/__substg1.0_1000001F", "Text der Mail"),
        ] {
            f.create_stream(name)
                .unwrap()
                .write_all(&utf16(value))
                .unwrap();
        }
        f.flush().unwrap();
        f.into_inner().into_inner()
    }

    #[tokio::test]
    async fn secret_files_are_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        let (anna, space) = db
            .call(|c| {
                let anna = users::create(c, "anna", "anna", "$argon2id$dummy-hash-xx", false)?;
                let space: i64 = c.query_row(
                    "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                    [anna],
                    |r| r.get(0),
                )?;
                Ok((anna, space))
            })
            .await
            .unwrap();
        let add = |data: &'static [u8], secret: bool| {
            let db = db.clone();
            let f = NewFile {
                space_id: space,
                title: "t".into(),
                file_name: Some("t.txt".into()),
                media_type: None,
                place: Some(Details {
                    secret,
                    content_search: true,
                    ..Details::default()
                }),
                parent: None,
            };
            async move {
                let a = store_file(&db, anna, f, data, 100_000)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!a.unfiled);
                a.id
            }
        };
        let count = || {
            let db = db.clone();
            async move {
                db.call(|c| {
                    Ok(c.query_row("SELECT count(*) FROM texts", [], |r| r.get::<_, i64>(0))?)
                })
                .await
                .unwrap()
            }
        };
        let state = |id| {
            let db = db.clone();
            async move {
                db.call(move |c| for_entry(c, anna, id))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };

        // Geheim hochgeladen: nie gelesen.
        let secret = add(b"Kontonummer 123", true).await;
        fill(&db, &extractor()).await;
        assert_eq!(state(secret).await, State::Secret);
        assert_eq!(count().await, 0);

        // Dieselbe Datei offen abgelegt: jetzt darf sie gelesen werden, der
        // geheime Eintrag zeigt trotzdem keinen Text.
        let open = add(b"Kontonummer 123", false).await;
        fill(&db, &extractor()).await;
        assert!(matches!(state(open).await, State::Ready { .. }));
        assert_eq!(state(secret).await, State::Secret);
        assert_eq!(count().await, 1);

        // Wird auch der offene Eintrag geheim, verschwindet der Text.
        let hide = Details {
            secret: true,
            ..Details::default()
        };
        db.call(move |c| {
            classify(c, anna, open, &hide)?.unwrap().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(state(open).await, State::Secret);
        assert_eq!(count().await, 0);
        fill(&db, &extractor()).await;
        assert_eq!(count().await, 0);

        // Wieder offen und Inhaltssuche wieder an: wird erneut gelesen.
        db.call(move |c| {
            classify(c, anna, open, &Details::default())?
                .unwrap()
                .unwrap();
            assert_eq!(entries::set_content_search(c, anna, open, true)?, Ok(true));
            Ok(())
        })
        .await
        .unwrap();
        fill(&db, &extractor()).await;
        assert_eq!(count().await, 1);

        // Fällt der offene Eintrag über eine Kaskade weg (Bereich gelöscht),
        // geht der Text mit.
        db.call(move |c| {
            let other = users::create(c, "otto", "otto", "$argon2id$dummy-hash-xx", false)?;
            let space: i64 = c.query_row(
                "SELECT id FROM spaces WHERE kind = 'private' AND owner_id = ?1",
                [other],
                |r| r.get(0),
            )?;
            c.execute(
                "UPDATE entries SET space_id = ?1, secret = 0 WHERE id = ?2",
                [space, open],
            )?;
            c.execute("DELETE FROM spaces WHERE id = ?1", [space])?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(count().await, 0);
    }

    #[tokio::test]
    async fn content_search_off_by_default_and_toggles() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[7; 32])).unwrap();
        let (anna, bob, space) = db
            .call(|c| {
                let anna = users::create(c, "anna", "anna", "$argon2id$dummy-hash-xx", false)?;
                let bob = users::create(c, "bob", "bob", "$argon2id$dummy-hash-xx", false)?;
                let space = spaces::create_shared(c, anna, "Post")?.unwrap();
                spaces::change_member(c, space, spaces::Change::Add(bob, Role::Read))?.unwrap();
                Ok((anna, bob, space))
            })
            .await
            .unwrap();
        let add = |content_search: bool, secret: bool| {
            let db = db.clone();
            let f = NewFile {
                space_id: space,
                title: "t".into(),
                file_name: Some("t.txt".into()),
                media_type: None,
                place: Some(Details {
                    content_search,
                    secret,
                    ..Details::default()
                }),
                parent: None,
            };
            async move {
                store_file(&db, anna, f, &b"Zaehlerstand 4711"[..], 100_000)
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }
        };
        let count = || {
            let db = db.clone();
            async move {
                db.call(|c| {
                    Ok(c.query_row("SELECT count(*) FROM texts", [], |r| r.get::<_, i64>(0))?)
                })
                .await
                .unwrap()
            }
        };
        let state = |id| {
            let db = db.clone();
            async move {
                db.call(move |c| for_entry(c, anna, id))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let set = |user, id, on| {
            let db = db.clone();
            async move {
                db.call(move |c| entries::set_content_search(c, user, id, on))
                    .await
                    .unwrap()
            }
        };

        // Standard: nicht gelesen, nichts gespeichert.
        let plain = add(false, false).await;
        fill(&db, &extractor()).await;
        assert_eq!(state(plain).await, State::Off);
        assert_eq!(count().await, 0);

        // Nur mit Schreibrecht umschaltbar.
        assert_eq!(set(bob, plain, true).await, Err(Denied::Forbidden));

        // Nachträglich an: jetzt gelesen.
        assert_eq!(set(anna, plain, true).await, Ok(true));
        fill(&db, &extractor()).await;
        assert!(matches!(state(plain).await, State::Ready { .. }));
        assert_eq!(count().await, 1);

        // Ein zweiter Eintrag derselben Datei ohne Inhaltssuche zeigt nichts.
        let twin = add(false, false).await;
        assert_eq!(state(twin).await, State::Off);

        // Wieder aus: der Text wird gelöscht.
        assert_eq!(set(anna, plain, false).await, Ok(true));
        assert_eq!(state(plain).await, State::Off);
        assert_eq!(count().await, 0);

        // Top secret: Inhaltssuche lässt sich weder beim Hochladen noch später einschalten.
        let secret = add(true, true).await;
        fill(&db, &extractor()).await;
        assert_eq!(state(secret).await, State::Secret);
        assert_eq!(set(anna, secret, true).await, Ok(false));
        assert_eq!(count().await, 0);
    }
}
