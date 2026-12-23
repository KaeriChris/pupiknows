//! Eigene Accept-Schleife: TCP-Filter nach Netz, Verbindungs-Limit, Zeitlimits,
//! sauberes Herunterfahren.

use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::{Router, extract::ConnectInfo};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::{conn::auto::Builder, graceful::GracefulShutdown},
    service::TowerToHyperService,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    sync::Semaphore,
    time::Sleep,
};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use crate::net::SharedPolicy;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// So lange darf ein Client gesendete Daten nicht abnehmen, bevor die
/// Verbindung endet und ihren Platz frei gibt.
const WRITE_TIMEOUT: Duration = Duration::from_secs(90);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);
const MAX_HEADER_BUF: usize = 64 * 1024;
/// Dasselbe als `u32` für HTTP/2 (passt sicher).
const MAX_HEADER_LIST: u32 = 64 * 1024;

/// Bedient Verbindungen, bis `shutdown` fertig ist.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    policy: SharedPolicy,
    tls: Option<TlsAcceptor>,
    max_connections: usize,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let limit = Arc::new(Semaphore::new(max_connections));
    let graceful = GracefulShutdown::new();
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .max_buf_size(MAX_HEADER_BUF);
    builder
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(64)
        .max_header_list_size(MAX_HEADER_LIST)
        .keep_alive_interval(Some(Duration::from_secs(30)));

    tokio::pin!(shutdown);
    loop {
        let permit = tokio::select! {
            () = &mut shutdown => break,
            p = limit.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
        };
        let (stream, peer) = tokio::select! {
            () = &mut shutdown => break,
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    // z. B. zu viele offene Dateien: kurz warten statt Schleife ohne Pause.
                    tracing::warn!(error = %e, "accept fehlgeschlagen");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };

        // Fremde Netze bekommen nicht einmal eine HTTP-Antwort.
        if !policy.accept_peer(peer.ip()) {
            tracing::warn!(peer = %peer.ip(), "Verbindung aus nicht erlaubtem Netz getrennt");
            drop(stream);
            continue;
        }
        let _ = stream.set_nodelay(true);
        let stream = WriteTimeout::new(stream, WRITE_TIMEOUT);

        let svc = router
            .clone()
            .map_request(move |mut req: hyper::Request<Incoming>| {
                req.extensions_mut().insert(ConnectInfo::<SocketAddr>(peer));
                req
            });
        let svc = TowerToHyperService::new(svc);
        let builder = builder.clone();
        let tls = tls.clone();
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let result = match tls {
                None => {
                    let conn = builder.serve_connection_with_upgrades(TokioIo::new(stream), svc);
                    watcher.watch(conn.into_owned()).await
                }
                Some(acceptor) => {
                    // Handshake im eigenen Task mit Zeitlimit: langsame Clients blockieren nichts.
                    let handshake =
                        tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream));
                    let tls_stream = match handshake.await {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            tracing::debug!(peer = %peer.ip(), error = %e, "TLS-Handshake fehlgeschlagen");
                            return;
                        }
                        Err(_) => {
                            tracing::debug!(peer = %peer.ip(), "TLS-Handshake Zeitüberschreitung");
                            return;
                        }
                    };
                    let conn =
                        builder.serve_connection_with_upgrades(TokioIo::new(tls_stream), svc);
                    watcher.watch(conn.into_owned()).await
                }
            };
            if let Err(e) = result {
                tracing::debug!(peer = %peer.ip(), error = %e, "Verbindung beendet mit Fehler");
            }
            drop(permit);
        });
    }

    drop(listener);
    tracing::info!("Fahre herunter, warte auf offene Verbindungen");
    if tokio::time::timeout(SHUTDOWN_GRACE, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("Nicht alle Verbindungen rechtzeitig beendet");
    }
    Ok(())
}

/// Verbindung, die mit einem Fehler endet, wenn der Client so lange nichts
/// abnimmt. Hyper kennt so ein Zeitlimit nicht.
struct WriteTimeout<S> {
    inner: S,
    limit: Duration,
    /// Läuft, solange ein Schreibvorgang wartet.
    timer: Option<Pin<Box<Sleep>>>,
}

impl<S> WriteTimeout<S> {
    fn new(inner: S, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            timer: None,
        }
    }

    fn guard<T>(&mut self, cx: &mut Context<'_>, p: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if p.is_ready() {
            self.timer = None;
            return p;
        }
        let limit = self.limit;
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        ready!(timer.as_mut().poll(cx));
        Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteTimeout<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WriteTimeout<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let p = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.guard(cx, p)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let p = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.guard(cx, p)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Wartet auf SIGTERM oder SIGINT.
pub async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let term = async {
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "SIGTERM-Handler nicht verfügbar");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = term => {},
        r = tokio::signal::ctrl_c() => { if let Err(e) = r { tracing::error!(error = %e, "SIGINT-Handler"); } }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn writes_end_when_nobody_reads() {
        let limit = Duration::from_millis(200);
        let (server, mut client) = tokio::io::duplex(1024);
        let mut server = WriteTimeout::new(server, limit);
        // Solange gelesen wird, läuft kein Zeitlimit ab.
        let read = tokio::spawn(async move {
            let mut buf = [0; 512];
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                client.read_exact(&mut buf).await.unwrap();
            }
            client
        });
        server.write_all(&[1; 4096]).await.unwrap();
        let _client = read.await.unwrap();
        let e = server.write_all(&[1; 4096]).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }
}
