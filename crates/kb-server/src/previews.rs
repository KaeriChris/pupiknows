//! Vorschaubilder für abgelegte Bilder.
//!
//! Die Vorschau gehört zum Blob: gleiche Dateien teilen sie sich. Erzeugt wird
//! sie im Hintergrund, eine nach der anderen, im isolierten Hilfsprozess: das
//! Original wird dort dekodiert und als neues PNG ohne Metadaten kodiert, in
//! zwei Größen. Ausgeliefert wird nur diese Vorschau, nie das Original.
//! Gelingt das nicht, wird das vermerkt und nicht wieder versucht.

use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Semaphore;

use crate::{
    blobs::Stored,
    db::{Db, DbError},
    entries::{self, PREVIEW_TYPES},
    extract::{ExtractError, Extractor, ImageShape, Preview},
    spaces::{Denied, Role},
    token,
};

/// Es läuft höchstens ein Durchgang gleichzeitig.
static WORK: Semaphore = Semaphore::const_new(1);

/// Vorschau eines Eintrags, wenn `user` ihn lesen darf. `Ok(Ok(None))`: keine
/// Vorschau (noch nicht fertig oder nicht möglich).
pub fn for_entry(
    c: &Connection,
    user: i64,
    id: i64,
    size: Preview,
) -> Result<Result<Option<Vec<u8>>, Denied>, DbError> {
    if let Err(d) = entries::get(c, user, id, Role::Read)? {
        return Ok(Err(d));
    }
    let col = match size {
        Preview::Thumb => "thumb",
        Preview::View => "view",
    };
    let png: Option<Option<Vec<u8>>> = c
        .query_row(
            &format!(
                "SELECT p.{col} FROM previews p JOIN entries e ON e.blob_id = p.blob_id \
                 WHERE e.id = ?1"
            ),
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(Ok(png.flatten()))
}

/// Nächster Blob mit Bild-Eintrag, aber ohne Vorschau.
fn next_missing(c: &Connection, skip: &[i64]) -> Result<Option<(i64, Stored)>, DbError> {
    // IDs sind Zahlen aus der DB selbst, kein Text von außen.
    let skip = skip
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let types = PREVIEW_TYPES
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let row = c
        .query_row(
            &format!(
                "SELECT b.id, b.name, b.sha256, b.size FROM blobs b \
                 WHERE NOT EXISTS (SELECT 1 FROM previews p WHERE p.blob_id = b.id) \
                 AND b.id NOT IN ({skip}) \
                 AND EXISTS (SELECT 1 FROM entries e WHERE e.blob_id = b.id \
                             AND e.media_type IN ({types})) \
                 ORDER BY b.id DESC LIMIT 1"
            ),
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(row.and_then(|(id, name, sha, size)| {
        Some((
            id,
            Stored {
                name: name.try_into().ok()?,
                sha256: sha.try_into().ok()?,
                size: u64::try_from(size).ok()?,
            },
        ))
    }))
}

/// Ergebnis eines Versuchs.
enum Rendered {
    /// Beide Größen.
    Done(Vec<u8>, Vec<u8>),
    /// Kein lesbares Bild: vermerken, nicht erneut versuchen.
    Impossible,
    /// Hilfsprozess nicht startbar: Durchgang abbrechen, später erneut.
    Retry,
    /// Vorübergehendes Problem (Lesefehler, Zeitlimit): in diesem Lauf des
    /// Dienstes überspringen, nach einem Neustart erneut versuchen.
    Skip,
}

/// Blobs, die in diesem Lauf des Dienstes übersprungen werden.
static SKIPPED: std::sync::Mutex<Vec<i64>> = std::sync::Mutex::new(Vec::new());

fn skipped() -> Vec<i64> {
    SKIPPED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Erzeugt beide Größen.
async fn render(db: &Db, x: &Extractor, stored: &Stored) -> Rendered {
    let data = match db.blobs().read_all(stored).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "Vorschau: Datei nicht lesbar");
            return Rendered::Skip;
        }
    };
    let mut out = Vec::with_capacity(2);
    for size in [Preview::Thumb, Preview::View] {
        match x
            .reencode_image(ImageShape::Preview(size), data.clone())
            .await
        {
            Ok(png) => out.push(png),
            Err(ExtractError::Spawn(e)) => {
                tracing::error!(error = %e, "Vorschau: Hilfsprozess nicht startbar");
                return Rendered::Retry;
            }
            Err(e @ (ExtractError::Timeout | ExtractError::Killed)) => {
                tracing::warn!(error = %e, "Vorschau: später erneut");
                return Rendered::Skip;
            }
            Err(e) => {
                tracing::info!(error = %e, "Vorschau: kein lesbares Bild");
                return Rendered::Impossible;
            }
        }
    }
    match (out.pop(), out.pop()) {
        (Some(view), Some(thumb)) => Rendered::Done(thumb, view),
        _ => Rendered::Impossible,
    }
}

/// Erzeugt alle fehlenden Vorschaubilder im Hintergrund.
pub fn fill_later(db: Db, x: Extractor) {
    tokio::spawn(async move { fill(&db, &x).await });
}

/// Erzeugt alle fehlenden Vorschaubilder, eines nach dem anderen.
async fn fill(db: &Db, x: &Extractor) {
    let Ok(_turn) = WORK.acquire().await else {
        return;
    };
    loop {
        let skip = skipped();
        let next = match db.call(move |c| next_missing(c, &skip)).await {
            Ok(Some(n)) => n,
            Ok(None) => break,
            Err(e) => {
                tracing::error!(error = %e, "Vorschau: DB-Fehler");
                break;
            }
        };
        let (blob_id, stored) = next;
        let (thumb, view) = match render(db, x, &stored).await {
            Rendered::Done(t, v) => (Some(t), Some(v)),
            Rendered::Impossible => (None, None),
            Rendered::Retry => break,
            Rendered::Skip => {
                SKIPPED
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(blob_id);
                continue;
            }
        };
        let saved = db
            .call(move |c| {
                // Der Blob kann inzwischen gelöscht sein: dann nichts tun.
                c.execute(
                    "INSERT INTO previews (blob_id, thumb, view, created_at) \
                     SELECT id, ?2, ?3, ?4 FROM blobs WHERE id = ?1 \
                     ON CONFLICT (blob_id) DO NOTHING",
                    params![blob_id, thumb, view, token::now()],
                )?;
                Ok(())
            })
            .await;
        if let Err(e) = saved {
            tracing::error!(error = %e, "Vorschau: Speichern fehlgeschlagen");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entries::{NewFile, store_file},
        extract::tests::{RED_PIXEL, extractor},
        keys::MasterKey,
        users,
    };

    #[tokio::test]
    async fn previews_for_images_only_and_only_with_rights() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &MasterKey::from_derived(&[9; 32])).unwrap();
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
        let add = |title: &str, media: &str, data: &'static [u8]| {
            let db = db.clone();
            let f = NewFile {
                space_id: space,
                title: title.into(),
                file_name: None,
                media_type: Some(media.into()),
                place: None,
                parent: None,
            };
            async move {
                store_file(&db, anna, f, data, 1000)
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }
        };
        let img = add("Bild", "image/png", RED_PIXEL).await;
        let fake = add("Kaputt", "image/png", b"\x89PNG nicht wirklich").await;
        let text = add("Text", "text/plain", b"hallo").await;
        fill(&db, &extractor()).await;
        let get = |user, id, size| {
            let db = db.clone();
            async move {
                db.call(move |c| for_entry(c, user, id, size))
                    .await
                    .unwrap()
            }
        };
        let thumb = get(anna, img, Preview::Thumb).await.unwrap().unwrap();
        assert!(thumb.starts_with(b"\x89PNG"));
        assert!(get(anna, img, Preview::View).await.unwrap().is_some());
        // Kaputtes Bild: vermerkt, ohne Vorschau; Text: gar nicht versucht.
        assert!(get(anna, fake, Preview::Thumb).await.unwrap().is_none());
        let rows: i64 = db
            .call(|c| Ok(c.query_row("SELECT count(*) FROM previews", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(rows, 2);
        assert!(get(anna, text, Preview::Thumb).await.unwrap().is_none());
        // Ohne Leserecht wie nicht vorhanden.
        assert_eq!(
            get(eve, img, Preview::Thumb).await.unwrap_err(),
            Denied::NotFound
        );
    }
}
