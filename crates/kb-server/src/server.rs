//! Eigene Accept-Schleife: TCP-Filter nach Netz, Verbindungs-Limits (insgesamt
//! und je Adresse), Zeitlimits, sauberes Herunterfahren.

use std::{
    collections::HashMap,
    convert::Infallible,
    io,
    net::{IpAddr, SocketAddr},
    pin::{Pin, pin},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::ConnectInfo,
};
use http_body::{Frame, SizeHint};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::{conn::auto::Builder, graceful::GracefulConnection},
    service::TowerToHyperService,
};
use ipnet::IpNet;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    sync::{Semaphore, watch},
    time::{Instant, Sleep},
};
use tower::ServiceExt;

use crate::{net::SharedPolicy, tls::SharedAcceptor};

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// So lange darf ein Client gesendete Daten nicht abnehmen, bevor die
/// Verbindung endet und ihren Platz frei gibt. Gilt für die Leitung und für die
/// Antworten darauf: Bei HTTP/2 kann der Client sie anhalten, während die Leitung
/// selbst weiterläuft. Eine angehaltene Antwort stört nicht, solange nebenher noch
/// etwas anderes läuft, etwa ein Upload.
const WRITE_TIMEOUT: Duration = Duration::from_secs(90);
/// Nach so langer Zeit ohne Anfrage endet eine Verbindung.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// So lange darf eine untätige Verbindung brauchen, um sich zu verabschieden.
const CLOSE_GRACE: Duration = Duration::from_secs(10);
/// Größtes Stück einer Antwort auf einmal. Hyper nimmt Stücke ganz an, bevor
/// sie gesendet sind; eine Antwort am Stück gälte sofort als fertig.
const MAX_CHUNK: usize = 32 * 1024;
/// So viel einer HTTP/2-Antwort darf gepuffert sein.
const MAX_SEND_BUF: usize = 128 * 1024;
/// Abgewiesene Verbindungen kommen höchstens so oft ins Log.
const REFUSED_LOG: Duration = Duration::from_secs(60);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);
const MAX_HEADER_BUF: usize = 64 * 1024;
/// Dasselbe als `u32` für HTTP/2 (passt sicher).
const MAX_HEADER_LIST: u32 = 64 * 1024;

/// Bedient Verbindungen, bis `shutdown` fertig ist.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    policy: SharedPolicy,
    tls: Option<SharedAcceptor>,
    max_connections: usize,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let limit = Arc::new(Semaphore::new(max_connections));
    let peers = Peers::new(per_peer(max_connections));
    let mut refused = Refused::default();
    // Der Wert sagt den Verbindungen, dass Schluss ist; sind alle Empfänger
    // weg, sind alle Verbindungen zu Ende.
    let (stop, stopped) = watch::channel(false);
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
        .max_send_buf_size(MAX_SEND_BUF)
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
        // Ein einzelner Rechner darf nicht alle Plätze belegen. Hinter einem
        // eingetragenen Proxy stehen viele, dort zählt nur die Gesamtzahl.
        let place = if policy.shared_peer(peer.ip()) {
            None
        } else {
            let Some(p) = peers.enter(peer.ip()) else {
                if let Some(n) = refused.count() {
                    tracing::warn!(peer = %peer.ip(), abgewiesen = n, "Zu viele Verbindungen von einer Adresse, getrennt");
                }
                drop(stream);
                continue;
            };
            Some(p)
        };
        let _ = stream.set_nodelay(true);
        let stream = WriteTimeout::new(stream, WRITE_TIMEOUT);

        let activity = Activity::default();
        let watched = activity.clone();
        let router = router.clone();
        let svc = tower::service_fn(move |mut req: hyper::Request<Incoming>| {
            req.extensions_mut().insert(ConnectInfo::<SocketAddr>(peer));
            let busy = activity.begin();
            let answer = router.clone().oneshot(req);
            async move {
                let res = answer.await?;
                Ok::<_, Infallible>(res.map(|inner| Body::new(BusyBody::new(inner, busy))))
            }
        });
        let svc = TowerToHyperService::new(svc);
        let builder = builder.clone();
        let tls = tls.as_ref().map(SharedAcceptor::current);
        let stopped = stopped.clone();
        tokio::spawn(async move {
            let result = match tls {
                None => {
                    let conn = builder.serve_connection_with_upgrades(TokioIo::new(stream), svc);
                    drive(conn, watched, LIMITS, stopped).await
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
                    drive(conn, watched, LIMITS, stopped).await
                }
            };
            if let Err(e) = result {
                tracing::debug!(peer = %peer.ip(), error = %e, "Verbindung beendet mit Fehler");
            }
            drop(place);
            drop(permit);
        });
    }

    drop(listener);
    tracing::info!("Fahre herunter, warte auf offene Verbindungen");
    drop(stopped);
    let _ = stop.send(true);
    if tokio::time::timeout(SHUTDOWN_GRACE, stop.closed())
        .await
        .is_err()
    {
        tracing::warn!("Nicht alle Verbindungen rechtzeitig beendet");
    }
    Ok(())
}

/// Bedient eine Verbindung bis zum Ende. Ist sie untätig oder fährt der Server
/// herunter, nimmt sie nichts Neues mehr an; Laufendes geht zu Ende. `stopped`
/// lebt bis zum Schluss, darauf wartet der Server beim Herunterfahren.
async fn drive<C: GracefulConnection>(
    conn: C,
    activity: Activity,
    limits: Limits,
    mut stopped: watch::Receiver<bool>,
) -> Result<(), C::Error> {
    let mut conn = pin!(conn);
    let mut stalled = pin!(stalled(&activity, limits.stall));
    let stop = tokio::select! {
        r = conn.as_mut() => return r,
        () = stalled.as_mut() => return Ok(()),
        () = idle(activity.subscribe(), limits.idle) => false,
        _ = stopped.wait_for(|s| *s) => true,
    };
    conn.as_mut().graceful_shutdown();
    if stop {
        // Wie lange das dauern darf, begrenzt der Server für alle zusammen.
        return conn.await;
    }
    // HTTP/2 wartet dabei auf eine Antwort des Clients. Bleibt sie aus, wird
    // die Verbindung getrennt.
    tokio::select! {
        r = conn => r,
        () = stalled => Ok(()),
        () = idle(activity.subscribe(), limits.idle.min(CLOSE_GRACE)) => Ok(()),
    }
}

/// Wann eine Verbindung von selbst endet.
#[derive(Clone, Copy)]
struct Limits {
    /// So lange ohne Anfrage.
    idle: Duration,
    /// So lange nimmt der Client nichts ab ([`stalled`]).
    stall: Duration,
}

const LIMITS: Limits = Limits {
    idle: IDLE_TIMEOUT,
    stall: WRITE_TIMEOUT,
};

/// Höchstzahl je Adresse: ein Viertel aller Plätze, aber genug für einen Browser.
fn per_peer(max_connections: usize) -> usize {
    (max_connections / 4).max(8).min(max_connections)
}

/// Offene Verbindungen je Adresse, bei IPv6 zusätzlich je /64: Dort hat ein
/// Rechner beliebig viele Adressen. Das /64 darf doppelt so viele haben, weil
/// sich meist ein ganzes Heimnetz eines teilt.
#[derive(Clone)]
struct Peers {
    open: Arc<Mutex<HashMap<IpNet, usize>>>,
    max: usize,
}

impl Peers {
    fn new(max: usize) -> Self {
        Self {
            open: Arc::default(),
            max,
        }
    }

    /// Belegt einen Platz; `None`, wenn die Adresse schon alle hat.
    fn enter(&self, ip: IpAddr) -> Option<PeerPlace> {
        let ip = ip.to_canonical();
        let mut nets = vec![(IpNet::from(ip), self.max)];
        if ip.is_ipv6()
            && let Ok(net) = IpNet::new(ip, 64)
        {
            nets.push((net.trunc(), self.max * 2));
        }
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if nets
            .iter()
            .any(|(net, max)| open.get(net).is_some_and(|n| n >= max))
        {
            return None;
        }
        let nets: Vec<IpNet> = nets.into_iter().map(|(net, _)| net).collect();
        for net in &nets {
            *open.entry(*net).or_default() += 1;
        }
        Some(PeerPlace {
            peers: self.clone(),
            nets,
        })
    }
}

/// Platz einer Verbindung, frei beim Verwerfen.
struct PeerPlace {
    peers: Peers,
    nets: Vec<IpNet>,
}

impl Drop for PeerPlace {
    fn drop(&mut self) {
        let mut open = self
            .peers
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for net in &self.nets {
            if let Some(n) = open.get_mut(net) {
                *n -= 1;
                if *n == 0 {
                    open.remove(net);
                }
            }
        }
    }
}

/// Zählt abgewiesene Verbindungen, damit sie das Log nicht füllen.
#[derive(Default)]
struct Refused {
    count: u64,
    logged: Option<Instant>,
}

impl Refused {
    /// Zählt eine; `Some` mit der Zahl seit der letzten Meldung, wenn wieder
    /// eine fällig ist.
    fn count(&mut self) -> Option<u64> {
        self.count += 1;
        if self.logged.is_some_and(|t| t.elapsed() < REFUSED_LOG) {
            return None;
        }
        self.logged = Some(Instant::now());
        Some(std::mem::take(&mut self.count))
    }
}

/// Die laufenden Anfragen einer Verbindung.
#[derive(Clone, Default)]
struct Activity(Arc<Running>);

#[derive(Default)]
struct Running {
    count: watch::Sender<usize>,
    turns: Mutex<Turns>,
}

/// Wer bei den laufenden Anfragen am Zug ist.
#[derive(Default)]
struct Turns {
    next: u64,
    of: HashMap<u64, Turn>,
    /// Wann zuletzt etwas voranging, egal bei welcher Anfrage.
    moved: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// Die Anfrage kommt noch an oder wird bearbeitet.
    Request,
    /// Der Server hat gerade nichts zu senden (Live-Aktualisierung ohne Neues).
    Server,
    /// Ein Stück der Antwort liegt für den Client bereit.
    Client,
}

impl Activity {
    fn subscribe(&self) -> watch::Receiver<usize> {
        self.0.count.subscribe()
    }

    fn turns(&self) -> MutexGuard<'_, Turns> {
        self.0.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Eine Anfrage läuft, bis der Rückgabewert verworfen wird.
    fn begin(&self) -> Busy {
        self.0.count.send_modify(|n| *n += 1);
        let mut turns = self.turns();
        turns.next += 1;
        let id = turns.next;
        turns.of.insert(id, Turn::Request);
        Busy {
            id,
            activity: self.clone(),
        }
    }

    /// Seit wann der Client gar nichts mehr abnimmt, obwohl etwas bereitliegt.
    /// `None`, solange er noch etwas anfragt oder sendet.
    fn waiting_since(&self) -> Option<Instant> {
        let turns = self.turns();
        let any = |t| turns.of.values().any(|turn| *turn == t);
        if any(Turn::Request) || !any(Turn::Client) {
            return None;
        }
        turns.moved
    }
}

struct Busy {
    id: u64,
    activity: Activity,
}

impl Busy {
    /// Ein Stück der Antwort liegt bereit, jetzt ist der Client am Zug.
    fn offer(&self) {
        self.set(Turn::Client);
    }

    /// Der Server hat gerade selbst nichts zu senden.
    fn pause(&self) {
        self.set(Turn::Server);
    }

    fn set(&self, turn: Turn) {
        let mut turns = self.activity.turns();
        turns.of.insert(self.id, turn);
        turns.moved = Some(Instant::now());
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        {
            let mut turns = self.activity.turns();
            turns.of.remove(&self.id);
            turns.moved = Some(Instant::now());
        }
        self.activity.0.count.send_modify(|n| *n -= 1);
    }
}

/// Fertig, sobald der Client `limit` lang nichts abnimmt.
async fn stalled(activity: &Activity, limit: Duration) {
    loop {
        let since = activity.waiting_since();
        if since.is_some_and(|t| t.elapsed() >= limit) {
            return;
        }
        tokio::time::sleep_until(since.unwrap_or_else(Instant::now) + limit).await;
    }
}

/// Fertig, sobald `limit` lang keine Anfrage lief. PING-Rahmen und Ähnliches
/// zählen nicht, sonst ließe sich ein Platz damit beliebig lange halten.
async fn idle(mut running: watch::Receiver<usize>, limit: Duration) {
    loop {
        if running.wait_for(|n| *n == 0).await.is_err() {
            return;
        }
        // Jede Änderung heißt: Es kam eine Anfrage, also von vorn.
        if tokio::time::timeout(limit, running.changed())
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Antwortkörper, der die Anfrage bis zum letzten Stück als laufend zählt.
struct BusyBody {
    inner: Body,
    /// Rest eines großen Stücks.
    rest: Bytes,
    busy: Busy,
}

impl BusyBody {
    fn new(inner: Body, busy: Busy) -> Self {
        busy.offer();
        Self {
            inner,
            rest: Bytes::new(),
            busy,
        }
    }
}

impl http_body::Body for BusyBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if self.rest.is_empty() {
            let Poll::Ready(next) = Pin::new(&mut self.inner).poll_frame(cx) else {
                self.busy.pause();
                return Poll::Pending;
            };
            match next {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => self.rest = data,
                    Err(other) => return Poll::Ready(Some(Ok(other))),
                },
                end => return Poll::Ready(end),
            }
        }
        // Hyper fragt erst wieder, wenn Platz für das nächste Stück ist.
        self.busy.offer();
        let n = self.rest.len().min(MAX_CHUNK);
        Poll::Ready(Some(Ok(Frame::data(self.rest.split_to(n)))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let rest = self.rest.len() as u64;
        let inner = self.inner.size_hint();
        let mut all = SizeHint::new();
        all.set_lower(inner.lower().saturating_add(rest));
        if let Some(upper) = inner.upper() {
            all.set_upper(upper.saturating_add(rest));
        }
        all
    }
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

    #[test]
    fn places_per_address() {
        assert_eq!(per_peer(256), 64);
        assert_eq!(per_peer(16), 8);
        assert_eq!(per_peer(2), 2);
        let peers = Peers::new(2);
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let a = peers.enter(ip("192.168.1.2")).unwrap();
        // Dieselbe Adresse, als IPv6 geschrieben.
        let _b = peers.enter(ip("::ffff:192.168.1.2")).unwrap();
        assert!(peers.enter(ip("192.168.1.2")).is_none());
        let c = peers.enter(ip("192.168.1.3")).unwrap();
        drop(a);
        assert!(peers.enter(ip("192.168.1.2")).is_some());
        drop(c);
        assert_eq!(peers.open.lock().unwrap().len(), 1);
        // IPv6: Ein Rechner sperrt die anderen in seinem /64 nicht aus, das
        // ganze /64 hat aber auch eine Grenze.
        let _d = [(); 2].map(|()| peers.enter(ip("fd00::1")).unwrap());
        assert!(peers.enter(ip("fd00::1")).is_none());
        let _e = [(); 2].map(|()| peers.enter(ip("fd00::2")).unwrap());
        assert!(peers.enter(ip("fd00::3")).is_none());
        assert!(peers.enter(ip("fd00:0:0:1::3")).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn refused_connections_do_not_fill_the_log() {
        let mut refused = Refused::default();
        assert_eq!(refused.count(), Some(1));
        for _ in 0..1000 {
            assert_eq!(refused.count(), None);
        }
        tokio::time::sleep(REFUSED_LOG).await;
        assert_eq!(refused.count(), Some(1001));
    }

    /// Eine große Antwort am Stück zählt als laufend, bis der Rest abgeholt ist.
    #[tokio::test]
    async fn large_answers_stay_busy_until_taken() {
        use http_body::Body as _;

        let data = Bytes::from(vec![7; 3 * MAX_CHUNK + 5]);
        let activity = Activity::default();
        let running = activity.subscribe();
        let mut body = Box::pin(BusyBody::new(data.clone().into(), activity.begin()));
        let mut got = Vec::new();
        while !body.is_end_stream() {
            assert_eq!(*running.borrow(), 1);
            let left = (data.len() - got.len()) as u64;
            assert_eq!(body.size_hint().exact(), Some(left));
            let frame = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx)).await;
            let part = frame.unwrap().unwrap().into_data().unwrap();
            assert!(part.len() <= MAX_CHUNK);
            got.extend_from_slice(&part);
        }
        assert_eq!(got, data);
        drop(body);
        assert_eq!(*running.borrow(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_waits_for_running_requests() {
        let limit = Duration::from_secs(120);
        let activity = Activity::default();
        let start = Instant::now();
        let idle = tokio::spawn(idle(activity.subscribe(), limit));
        tokio::time::sleep(Duration::from_secs(100)).await;
        let long = activity.begin();
        tokio::time::sleep(Duration::from_secs(1000)).await;
        // Kurze Anfrage nebenher ändert nichts.
        drop(activity.begin());
        assert!(!idle.is_finished());
        drop(long);
        idle.await.unwrap();
        assert_eq!(start.elapsed().as_secs(), 1220);
    }

    /// Echte HTTP/2-Verbindung: läuft eine Anfrage, bleibt sie offen; danach
    /// endet sie von selbst, ohne dass der Client etwas tut.
    #[tokio::test]
    async fn idle_connection_is_closed_after_the_answer() {
        let (server, mut client) = tokio::io::duplex(64 * 1024);
        let activity = Activity::default();
        let busy = activity.begin();
        let svc = tower::service_fn(|_: hyper::Request<Incoming>| async {
            Ok::<_, Infallible>(hyper::Response::new(Body::empty()))
        });
        let (_stop, stopped) = watch::channel(false);
        let conn = tokio::spawn(async move {
            let builder = Builder::new(TokioExecutor::new());
            let conn = builder.serve_connection_with_upgrades(
                TokioIo::new(server),
                TowerToHyperService::new(svc),
            );
            let limits = Limits {
                idle: Duration::from_millis(100),
                stall: Duration::from_secs(60),
            };
            drive(conn, activity, limits, stopped).await.is_ok()
        });
        // Nur Vorspann und leere SETTINGS, keine Anfrage.
        client
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!conn.is_finished());
        drop(busy);
        let mut rest = Vec::new();
        let end = client.read_to_end(&mut rest);
        tokio::time::timeout(Duration::from_secs(10), end)
            .await
            .unwrap()
            .unwrap();
        drop(client);
        conn.await.unwrap();
    }

    /// HTTP/2-Client, der eine Anfrage stellt und je Antwort höchstens `window`
    /// Byte annimmt. Endet, wenn der Server die Verbindung trennt.
    async fn http2_client(body: fn() -> Body, window: u32, stall: Duration) {
        let (server, mut client) = tokio::io::duplex(64 * 1024);
        let activity = Activity::default();
        let watched = activity.clone();
        let svc = tower::service_fn(move |_: hyper::Request<Incoming>| {
            let body = Body::new(BusyBody::new(body(), activity.begin()));
            async { Ok::<_, Infallible>(hyper::Response::new(body)) }
        });
        let (_stop, stopped) = watch::channel(false);
        let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        // SETTINGS mit INITIAL_WINDOW_SIZE.
        hello.extend_from_slice(b"\0\0\x06\x04\0\0\0\0\0\0\x04");
        hello.extend_from_slice(&window.to_be_bytes());
        // HEADERS für „GET https /“, zugleich Ende der Anfrage.
        hello.extend_from_slice(b"\0\0\x03\x01\x05\0\0\0\x01\x82\x87\x84");
        client.write_all(&hello).await.unwrap();
        let read = async {
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).await
        };
        let builder = Builder::new(TokioExecutor::new());
        let conn = builder
            .serve_connection_with_upgrades(TokioIo::new(server), TowerToHyperService::new(svc));
        let limits = Limits {
            idle: Duration::from_secs(3600),
            stall,
        };
        let (_, _) = tokio::join!(drive(conn, watched, limits, stopped), read);
    }

    /// Antwort, die nie etwas liefert (wie eine Live-Aktualisierung ohne Neues).
    struct Quiet;

    impl http_body::Body for Quiet {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn an_answer_nobody_takes_ends_the_connection() {
        let stall = Duration::from_millis(300);
        let wait = Duration::from_secs(10);
        for window in [0, 10] {
            let big = || Body::from(vec![7; 100_000]);
            tokio::time::timeout(wait, http2_client(big, window, stall))
                .await
                .unwrap();
        }
        // Hat der Server nichts zu senden, ist der Client nicht schuld.
        let open = http2_client(|| Body::new(Quiet), 0, stall);
        assert!(tokio::time::timeout(stall * 5, open).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_answer_does_not_stop_the_others() {
        let limit = Duration::from_secs(90);
        let activity = Activity::default();
        let start = Instant::now();
        let sleep = |secs| tokio::time::sleep(Duration::from_secs(secs));
        let (paused, live, download) = (activity.begin(), activity.begin(), activity.begin());
        let upload = activity.begin();
        let watched = activity.clone();
        let end = tokio::spawn(async move { stalled(&watched, limit).await });
        paused.offer();
        live.pause();
        download.pause();
        // Der Upload kommt noch an.
        sleep(500).await;
        assert!(!end.is_finished());
        drop(upload);
        // Ein anderer Download geht voran.
        for _ in 0..50 {
            download.offer();
            // Der Server holt erst das nächste Stück.
            download.pause();
            sleep(10).await;
        }
        assert!(!end.is_finished());
        drop(download);
        // Übrig sind die angehaltene Antwort und eine, die nur auf Neues wartet.
        // Die Frist läuft ab dem Ende des Downloads.
        end.await.unwrap();
        assert_eq!(start.elapsed().as_secs(), 1000 + 90);
        drop((paused, live));
    }
}
