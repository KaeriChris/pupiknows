//! Anbindung des Sprachmodells: ein eingesperrter Hilfsprozess (`kb-extract embed`),
//! der Texte in Vektoren umrechnet.
//!
//! Das Laden des Modells dauert, deshalb bleibt der Prozess bestehen, solange er
//! gebraucht wird. Er rechnet einen Text nach dem anderen und merkt sich keinen.

use std::{
    fmt,
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

/// Zahlen je Vektor.
pub const WIDTH: usize = 384;
/// Zeitlimit für einen Text, einschließlich Laden des Modells.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Ohne Arbeit endet der Prozess nach dieser Zeit und gibt den Speicher frei.
const IDLE: Duration = Duration::from_secs(5 * 60);

/// Vektor eines Textes. Verglichen wird nur die Richtung, deshalb reichen kleine
/// ganze Zahlen; die größte wird auf 127 gebracht.
#[derive(Clone, PartialEq, Eq)]
pub struct Vector(pub [i8; WIDTH]);

impl fmt::Debug for Vector {
    // Ein Vektor verrät etwas über den Text und gehört in kein Protokoll.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Vector")
    }
}

impl Vector {
    /// Liest die Antwort des Hilfsprozesses. Ihm wird nicht blind vertraut.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut out = [0i8; WIDTH];
        let (cells, rest) = bytes.as_chunks::<4>();
        if cells.len() != WIDTH || !rest.is_empty() {
            return None;
        }
        let values = || cells.iter().map(|c| f32::from_le_bytes(*c));
        let top = values().fold(0f32, |t, v| t.max(v.abs()));
        if !values().all(f32::is_finite) || top <= 0.0 {
            return None;
        }
        for (o, v) in out.iter_mut().zip(values()) {
            #[expect(clippy::cast_possible_truncation, reason = "liegt in -127..=127")]
            let small = (v / top * 127.0).round() as i8;
            *o = small;
        }
        Some(Self(out))
    }
}

/// Wozu ein Text dient; das Modell behandelt beide verschieden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Gespeicherter Text.
    Passage,
    /// Suchanfrage.
    Query,
}

/// Fehler beim Umrechnen.
#[derive(Debug)]
pub enum EmbedError {
    /// Prozess nicht startbar oder Modell nicht lesbar.
    Start(std::io::Error),
    /// Prozess beendet oder Antwort ungültig.
    Failed,
    /// Zeitlimit überschritten.
    Timeout,
}

impl fmt::Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(e) => write!(f, "Sprachmodell nicht startbar: {e}"),
            Self::Failed => f.write_str("Sprachmodell: Hilfsprozess fehlgeschlagen"),
            Self::Timeout => f.write_str("Sprachmodell: Zeitlimit überschritten"),
        }
    }
}

#[derive(Debug)]
struct Process {
    // Endet mit `Process` (`kill_on_drop`).
    _child: Child,
    input: ChildStdin,
    output: ChildStdout,
    used: Instant,
}

#[derive(Debug)]
struct Inner {
    bin: PathBuf,
    model: PathBuf,
    process: Mutex<Option<Process>>,
}

/// Rechnet Texte in Vektoren um.
#[derive(Debug, Clone)]
pub struct Embedder(Arc<Inner>);

impl Embedder {
    /// Sucht Hilfsprozess und Modell neben der laufenden Programmdatei.
    pub fn locate() -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        Ok(Self::at(
            exe.with_file_name("kb-extract"),
            exe.with_file_name("kb-model"),
        ))
    }

    /// Feste Pfade (für Tests).
    pub fn at(bin: PathBuf, model: PathBuf) -> Self {
        Self(Arc::new(Inner {
            bin,
            model,
            process: Mutex::new(None),
        }))
    }

    /// Liegt das Modell bei? Ohne geht alles außer der Ähnlichkeitssuche.
    pub fn available(&self) -> bool {
        self.0.model.join("model.onnx").is_file()
    }

    /// Vektor eines Textes. Wird der Aufruf abgebrochen, endet auch der Prozess,
    /// denn seine halbe Antwort passt zu keiner Anfrage mehr.
    pub async fn embed(&self, role: Role, text: &str) -> Result<Vector, EmbedError> {
        self.0.embed(role, text).await
    }

    /// Beendet den Prozess, wenn ihn länger niemand gebraucht hat.
    pub async fn rest(&self) {
        let mut slot = self.0.process.lock().await;
        if slot.as_ref().is_some_and(|p| p.used.elapsed() >= IDLE) {
            *slot = None;
        }
    }
}

impl Inner {
    async fn embed(&self, role: Role, text: &str) -> Result<Vector, EmbedError> {
        let mut slot = self.process.lock().await;
        if let Some(running) = slot.take() {
            // Er kann inzwischen beendet sein, etwa nach verbrauchter Rechenzeit.
            match ask(running, role, text).await {
                Ok((v, p)) => {
                    *slot = Some(p);
                    return Ok(v);
                }
                Err(EmbedError::Timeout) => return Err(EmbedError::Timeout),
                Err(_) => {}
            }
        }
        let (v, p) = ask(self.start().map_err(EmbedError::Start)?, role, text).await?;
        *slot = Some(p);
        Ok(v)
    }

    fn start(&self) -> std::io::Result<Process> {
        let mut child = Command::new(&self.bin)
            .arg("embed")
            .arg(&self.model)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Feste Meldungen ohne Inhalte, sie gehören ins Protokoll.
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let missing = || std::io::Error::other("ohne Ein- und Ausgabe");
        Ok(Process {
            input: child.stdin.take().ok_or_else(missing)?,
            output: child.stdout.take().ok_or_else(missing)?,
            _child: child,
            used: Instant::now(),
        })
    }
}

/// Stellt eine Anfrage. Nur nach einer vollständigen Antwort kommt der Prozess
/// zurück, sonst endet er.
async fn ask(mut p: Process, role: Role, text: &str) -> Result<(Vector, Process), EmbedError> {
    let work = async {
        let len = u32::try_from(text.len()).map_err(|_| EmbedError::Failed)?;
        let mut request = Vec::with_capacity(5 + text.len());
        request.push(match role {
            Role::Passage => 0,
            Role::Query => 1,
        });
        request.extend_from_slice(&len.to_le_bytes());
        request.extend_from_slice(text.as_bytes());
        let mut answer = [0u8; WIDTH * 4];
        let sent = p.input.write_all(&request).await;
        sent.map_err(|_| EmbedError::Failed)?;
        let read = p.output.read_exact(&mut answer).await;
        read.map_err(|_| EmbedError::Failed)?;
        Vector::decode(&answer).ok_or(EmbedError::Failed)
    };
    let vector = tokio::time::timeout(TIMEOUT, work)
        .await
        .map_err(|_| EmbedError::Timeout)??;
    p.used = Instant::now();
    Ok((vector, p))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn answers_are_checked() {
        let bytes = |v: f32| -> Vec<u8> { v.to_le_bytes().repeat(WIDTH) };
        assert_eq!(Vector::decode(&bytes(-0.5)).unwrap().0, [-127; WIDTH]);
        for bad in [
            bytes(0.0),
            bytes(f32::NAN),
            bytes(f32::INFINITY),
            vec![1; 7],
        ] {
            assert!(Vector::decode(&bad).is_none());
        }
    }

    /// Antwortet auf jeden Text mit demselben Vektor.
    pub(crate) fn constant(dir: &std::path::Path) -> Embedder {
        fake(dir, "/usr/bin/tr '\\0' '>' </dev/zero")
    }

    /// Hilfsprozess als Skript: `body` läuft statt `kb-extract`.
    fn fake(dir: &std::path::Path, body: &str) -> Embedder {
        let bin = dir.join("fake");
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        Embedder::at(bin, dir.to_owned())
    }

    #[tokio::test]
    async fn a_dead_process_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        // Beantwortet genau eine Anfrage (1 + 4 + 1 Byte) mit lauter gleichen Werten.
        let e = fake(
            dir.path(),
            "/usr/bin/head -c 6 >/dev/null; /usr/bin/head -c 1536 /dev/zero | /usr/bin/tr '\\0' '>'",
        );
        assert!(!e.available());
        for _ in 0..3 {
            let v = e.embed(Role::Query, "x").await.unwrap();
            assert_eq!(v.0, [127; WIDTH]);
        }
    }

    #[tokio::test]
    async fn failures_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let gone = Embedder::at(dir.path().join("fehlt"), dir.path().to_owned());
        let res = gone.embed(Role::Query, "x").await;
        assert!(matches!(res, Err(EmbedError::Start(_))));
        let dead = fake(dir.path(), "exit 5");
        let res = dead.embed(Role::Query, "x").await;
        assert!(matches!(res, Err(EmbedError::Failed)));
    }
}
