//! Dateien ausliefern, ohne sie ganz in den Speicher zu laden.
//!
//! Eine Datei wird zuerst vollständig geprüft und dann blockweise
//! entschlüsselt gesendet; je Download liegen nur wenige Blöcke im Speicher.
//! Ein Platz bleibt belegt, bis der letzte Block abgeholt ist. Damit langsame
//! oder stehende Verbindungen niemanden aussperren, gibt es eine Grenze je
//! Konto, ein Zeitlimit ohne Fortschritt und eine Mindestrate.

use std::{
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::body::Bytes;
use http_body::{Frame, SizeHint};
use tokio::{sync::mpsc, time::Instant};

use crate::{
    blobs::{BlobError, Reader},
    slots::{Slot, Slots},
};

/// Gleichzeitige Downloads insgesamt.
const MAX_TOTAL: usize = 32;
/// Gleichzeitige Downloads je Konto.
const MAX_PER_USER: usize = 6;
/// So lange wartet eine Anfrage auf einen freien Platz.
const WAIT: Duration = Duration::from_secs(10);
/// So lange darf ein Client keinen Block abholen, bevor der Download endet.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Langsamer (Byte je Sekunde, im Mittel) darf ein Download nicht sein.
const MIN_RATE: u64 = 16 * 1024;

static SLOTS: Slots = Slots::new(MAX_TOTAL, MAX_PER_USER);

/// Woraus ein Download seine Blöcke holt. Blockierend.
pub trait Blocks: Send + 'static {
    /// Nächster Block; `None` am Ende.
    fn next_block(&mut self) -> Result<Option<Vec<u8>>, BlobError>;
}

impl Blocks for Reader {
    fn next_block(&mut self) -> Result<Option<Vec<u8>>, BlobError> {
        Self::next_block(self)
    }
}

/// Wartet auf einen Platz; `None`, wenn nach [`WAIT`] keiner frei ist.
pub async fn slot(user: i64) -> Option<Slot> {
    SLOTS.take(user, WAIT).await
}

/// Antwortkörper aus einer geprüften Datei mit `size` Byte.
pub fn body(reader: impl Blocks, size: u64, slot: Slot) -> FileBody {
    body_with(reader, size, slot, STALL_TIMEOUT)
}

fn body_with(reader: impl Blocks, size: u64, slot: Slot, stall: Duration) -> FileBody {
    let (tx, rx) = mpsc::channel(1);
    let deadline = Instant::now() + STALL_TIMEOUT + Duration::from_secs(size / MIN_RATE);
    tokio::spawn(send(reader, tx, slot, stall, deadline));
    FileBody { rx, left: size }
}

/// Liest und sendet Block für Block. Endet bei Fehler, Abbruch oder
/// Stillstand; der Platz wird dann frei.
async fn send(
    mut reader: impl Blocks,
    tx: mpsc::Sender<Bytes>,
    _slot: Slot,
    stall: Duration,
    deadline: Instant,
) {
    loop {
        let read = tokio::task::spawn_blocking(move || {
            let block = reader.next_block();
            (reader, block)
        })
        .await;
        let block = match read {
            Ok((r, Ok(Some(b)))) => {
                reader = r;
                b
            }
            Ok((_, Ok(None))) => return,
            Ok((_, Err(e))) => {
                tracing::error!(error = %e, "Download: Datei während des Sendens nicht lesbar");
                return;
            }
            Err(e) => {
                tracing::error!(error = %e, "Download: Lesen abgebrochen");
                return;
            }
        };
        match tokio::time::timeout_at(deadline.min(Instant::now() + stall), tx.send(block.into()))
            .await
        {
            Ok(Ok(())) => {}
            // Client hat die Verbindung beendet.
            Ok(Err(_)) => return,
            Err(_) => {
                tracing::info!("Download: Client zu langsam, beendet");
                return;
            }
        }
    }
}

/// Der Download endete vor dem letzten Byte; die Verbindung wird abgebrochen,
/// damit der Browser die Datei nicht für vollständig hält.
#[derive(Debug)]
pub struct Incomplete;

impl std::fmt::Display for Incomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Download unvollständig")
    }
}

impl std::error::Error for Incomplete {}

/// Antwortkörper eines Downloads.
#[derive(Debug)]
pub struct FileBody {
    rx: mpsc::Receiver<Bytes>,
    left: u64,
}

impl http_body::Body for FileBody {
    type Data = Bytes;
    type Error = Incomplete;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Incomplete>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        Poll::Ready(match ready!(self.rx.poll_recv(cx)) {
            Some(block) => {
                self.left = self.left.saturating_sub(block.len() as u64);
                Some(Ok(Frame::data(block)))
            }
            None => {
                self.left = 0;
                Some(Err(Incomplete))
            }
        })
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blobs::{BlobStore, Stored},
        keys::MasterKey,
    };

    async fn store(len: usize) -> (tempfile::TempDir, BlobStore, Stored, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let s = BlobStore::open(dir.path(), &MasterKey::from_derived(&[6; 32])).unwrap();
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let p = s.write(&data[..], u64::MAX).await.unwrap();
        let g = s.lock().await;
        let st = s.finish(&g, p).await.unwrap().0;
        drop(g);
        (dir, s, st, data)
    }

    async fn collect(b: FileBody) -> Result<Vec<u8>, axum::Error> {
        axum::body::to_bytes(axum::body::Body::new(b), usize::MAX)
            .await
            .map(|b| b.to_vec())
    }

    #[tokio::test]
    async fn sends_everything() {
        for len in [0, 1, 200_000] {
            let (_d, s, st, data) = store(len).await;
            let slot = slot(-1).await.unwrap();
            let (r, slot) = s.open_checked(&st, slot).await.unwrap();
            let b = body(r, st.size, slot);
            assert_eq!(collect(b).await.unwrap(), data, "len {len}");
        }
    }

    /// Stehende Downloads belegen nur die Plätze ihres Kontos.
    #[tokio::test]
    async fn stalled_downloads_block_only_their_account() {
        let (_d, s, st, data) = store(300_000).await;
        let mut stalled = Vec::new();
        for _ in 0..MAX_PER_USER {
            let slot = slot(-2).await.unwrap();
            let (r, slot) = s.open_checked(&st, slot).await.unwrap();
            stalled.push(body(r, st.size, slot));
        }
        let short = Duration::from_millis(100);
        assert!(tokio::time::timeout(short, slot(-2)).await.is_err());
        // Ein anderes Konto lädt trotzdem.
        let other = slot(-3).await.unwrap();
        let (r, other) = s.open_checked(&st, other).await.unwrap();
        assert_eq!(collect(body(r, st.size, other)).await.unwrap(), data);
        // Verbindung weg: Platz sofort wieder frei.
        stalled.pop();
        assert!(slot(-2).await.is_some());
    }

    /// Nach dem Zeitlimit wird der Platz frei, und der Download endet mit
    /// einem Fehler statt mit einer scheinbar ganzen Datei.
    #[tokio::test]
    async fn stalled_download_ends_after_the_limit() {
        let (_d, s, st, _) = store(300_000).await;
        // Alle übrigen Plätze des Kontos sind belegt.
        let mut held = Vec::new();
        for _ in 1..MAX_PER_USER {
            held.push(slot(-4).await.unwrap());
        }
        let last = slot(-4).await.unwrap();
        let (r, last) = s.open_checked(&st, last).await.unwrap();
        let b = body_with(r, st.size, last, Duration::from_millis(200));
        assert!(slot(-4).await.is_some());
        assert!(collect(b).await.is_err());
    }
}
