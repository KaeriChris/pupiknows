//! Anbindung des isolierten Hilfsprozesses `kb-extract`.
//!
//! Jede Datei wird in einem eigenen, kurzlebigen Prozess verarbeitet. Er bekommt
//! keine Umgebungsvariablen, nur stdin/stdout/stderr als Pipes, ein Zeitlimit
//! und wird bei Abbruch hart beendet.

use std::{
    fmt,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

/// Wanduhr-Zeitlimit pro Datei (CPU-Limit setzt der Hilfsprozess selbst).
const WALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Zeitlimit für einen regulären Ausdruck auf einem Text.
const REGEX_TIMEOUT: Duration = Duration::from_secs(3);
/// Höchstgröße der Ausgabe.
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;
/// Höchstgröße der Fehlermeldung.
const MAX_STDERR: u64 = 4 * 1024;
/// SIGSYS: vom Seccomp-Filter beendet.
const SIGSYS: i32 = 31;

/// SIGKILL: Der Kernel brauchte Speicher (das CPU-Limit meldet sich mit SIGXCPU).
const SIGKILL: i32 = 9;

/// Art der Text-Extraktion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Klartext.
    Text,
    /// JSON.
    Json,
    /// PDF.
    Pdf,
    /// Outlook-Nachricht (.msg).
    Msg,
}

impl Kind {
    fn arg(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::Pdf => "pdf",
            Self::Msg => "msg",
        }
    }
}

/// Vom Benutzer gewählter quadratischer Ausschnitt (Pixel im gedrehten Original),
/// dazu die Bildgröße, wie der Browser sie gesehen hat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    /// Linke Kante.
    pub x: u32,
    /// Obere Kante.
    pub y: u32,
    /// Kantenlänge.
    pub size: u32,
    /// Bildbreite laut Browser.
    pub width: u32,
    /// Bildhöhe laut Browser.
    pub height: u32,
}

/// Exit-Code des Hilfsprozesses: Ausschnitt passt nicht zum Bild.
const EXIT_BAD_CROP: i32 = 6;

/// Zielform beim Neu-Kodieren eines Bildes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageShape {
    /// Profilbild, quadratisch 256 × 256: gewählter Ausschnitt oder die Mitte.
    Avatar(Option<Crop>),
    /// Logo, höchstens 512 × 512.
    Logo,
    /// Vorschaubild eines abgelegten Bildes.
    Preview(Preview),
}

/// Größen der Vorschaubilder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preview {
    /// Für Galerie und Listen, höchstens 320 × 320.
    Thumb,
    /// Für die Bildansicht, höchstens 1600 × 1600.
    View,
}

impl Preview {
    /// Kantenlänge in Pixeln.
    pub fn side(self) -> u32 {
        match self {
            Self::Thumb => 320,
            Self::View => 1600,
        }
    }
}

/// Höchstgröße eines neu kodierten Bildes (Profilbild, Logo, kleine Vorschau).
pub const MAX_IMAGE_OUTPUT: usize = 2 * 1024 * 1024;
/// Höchstgröße der großen Vorschau.
const MAX_VIEW_OUTPUT: usize = 16 * 1024 * 1024;

/// Höchstgröße aller Anhänge einer Nachricht (wie im Hilfsprozess).
pub const MAX_PARTS_BYTES: usize = 64 * 1024 * 1024;
/// Höchstzahl Anhänge je Nachricht (wie im Hilfsprozess).
pub const MAX_PARTS: usize = 64;
/// Ausgabe für Anhänge: Daten plus Rahmen (Namen höchstens 200 Zeichen).
const MAX_PARTS_OUTPUT: u64 = (MAX_PARTS_BYTES + MAX_PARTS * 1024 + 64) as u64;

/// Ein Anhang aus einer Nachricht.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsgPart {
    /// Dateiname (bereinigt vom Hilfsprozess, hier nochmals geprüft).
    pub name: String,
    /// Inhalt.
    pub data: Vec<u8>,
}

/// Anhänge einer Nachricht.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MsgParts {
    /// Als Datei angehängt.
    pub files: Vec<MsgPart>,
    /// Ausgelassen (eingebettete Nachrichten, zu groß, zu viele).
    pub skipped: u32,
}

/// Liest die Ausgabe von `kb-extract msg-parts` streng: jede Länge wird gegen
/// den Rest und die Grenzen geprüft, am Ende darf nichts übrig sein.
pub fn decode_parts(out: &[u8]) -> Option<MsgParts> {
    fn take<'a>(rest: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (head, tail) = rest.split_at_checked(n)?;
        *rest = tail;
        Some(head)
    }
    let mut rest = out.strip_prefix(b"KBA1")?;
    let mut parts = MsgParts::default();
    let mut total = 0usize;
    loop {
        let n = u32::from_le_bytes(take(&mut rest, 4)?.try_into().ok()?);
        if n == u32::MAX {
            parts.skipped = u32::from_le_bytes(take(&mut rest, 4)?.try_into().ok()?);
            return rest.is_empty().then_some(parts);
        }
        if parts.files.len() >= MAX_PARTS || n > 1024 {
            return None;
        }
        let name = std::str::from_utf8(take(&mut rest, usize::try_from(n).ok()?)?).ok()?;
        let len = usize::try_from(u64::from_le_bytes(take(&mut rest, 8)?.try_into().ok()?)).ok()?;
        total = total.checked_add(len)?;
        if total > MAX_PARTS_BYTES {
            return None;
        }
        let data = take(&mut rest, len)?.to_vec();
        parts.files.push(MsgPart {
            name: name.to_owned(),
            data,
        });
    }
}

/// Fehler bei der Verarbeitung.
#[derive(Debug)]
pub enum ExtractError {
    /// Prozess konnte nicht gestartet werden.
    Spawn(std::io::Error),
    /// Zeitlimit überschritten.
    Timeout,
    /// Vom System beendet, weil der Speicher knapp war. Liegt nicht an der Datei.
    Killed,
    /// Ausgabe zu groß.
    OutputTooLarge,
    /// Prozess endete mit Fehler oder Signal.
    Failed(String),
    /// Der gewählte Ausschnitt passt nicht zum Bild.
    BadCrop,
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "Hilfsprozess nicht startbar: {e}"),
            Self::Timeout => f.write_str("Hilfsprozess: Zeitlimit überschritten"),
            Self::Killed => f.write_str("Hilfsprozess: beendet, Speicher knapp"),
            Self::OutputTooLarge => f.write_str("Hilfsprozess: Ausgabe zu groß"),
            Self::Failed(s) => write!(f, "Hilfsprozess fehlgeschlagen: {s}"),
            Self::BadCrop => f.write_str("Ausschnitt passt nicht zum Bild"),
        }
    }
}

impl std::error::Error for ExtractError {}

/// Startet `kb-extract` aus demselben Verzeichnis wie der Server.
#[derive(Debug, Clone)]
pub struct Extractor {
    bin: PathBuf,
}

/// Ergebnis eines Laufs.
#[derive(Debug)]
struct RunOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: String,
}

impl Extractor {
    /// Sucht `kb-extract` neben der laufenden Programmdatei.
    pub fn locate() -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        Ok(Self::at(exe.with_file_name("kb-extract")))
    }

    /// Fester Pfad (für Tests).
    pub fn at(bin: impl AsRef<Path>) -> Self {
        Self {
            bin: bin.as_ref().to_owned(),
        }
    }

    async fn run(&self, args: &[String], input: Vec<u8>) -> Result<RunOutput, ExtractError> {
        self.run_limited(args, input, MAX_OUTPUT, WALL_TIMEOUT)
            .await
    }

    async fn run_limited(
        &self,
        args: &[String],
        input: Vec<u8>,
        max_output: u64,
        timeout: Duration,
    ) -> Result<RunOutput, ExtractError> {
        let mut child = Command::new(&self.bin)
            .args(args)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(ExtractError::Spawn)?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ExtractError::Failed("stdin".into()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| ExtractError::Failed("stdout".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| ExtractError::Failed("stderr".into()))?;

        let work = async {
            // Schreiben und Lesen gleichzeitig, sonst blockieren volle Pipes.
            let write = async move {
                // Bricht der Prozess vorher ab, ist ein Schreibfehler erwartbar.
                let _ = stdin.write_all(&input).await;
                drop(stdin);
                Ok(())
            };
            let read_out = async {
                let mut buf = Vec::new();
                (&mut stdout)
                    .take(max_output + 1)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(ExtractError::Spawn)?;
                // Sofort abbrechen: Auf das Ende zu warten hieße, bis zum
                // Zeitlimit zu warten, denn der Prozess hängt am vollen Puffer.
                if buf.len() as u64 > max_output {
                    return Err(ExtractError::OutputTooLarge);
                }
                Ok(buf)
            };
            let read_err = async {
                let mut buf = Vec::new();
                let _ = (&mut stderr).take(MAX_STDERR).read_to_end(&mut buf).await;
                // Der Rest interessiert nicht, darf den Prozess aber nicht aufhalten.
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
                Ok(buf)
            };
            let ((), stdout, stderr) = tokio::try_join!(write, read_out, read_err)?;
            let status = child.wait().await.map_err(ExtractError::Spawn)?;
            Ok((status, stdout, stderr))
        };

        // Bei jedem Fehler endet der Prozess mit `child` (`kill_on_drop`).
        let (status, stdout, stderr) = tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| ExtractError::Timeout)??;
        if status.signal() == Some(SIGKILL) {
            return Err(ExtractError::Killed);
        }
        let stderr = String::from_utf8_lossy(&stderr).into_owned();
        Ok(RunOutput {
            status,
            stdout,
            stderr,
        })
    }

    /// Verarbeitet eine Datei und liefert den extrahierten Text.
    pub async fn extract(&self, kind: Kind, input: Vec<u8>) -> Result<String, ExtractError> {
        let out = self.run(&[kind.arg().into()], input).await?;
        if !out.status.success() {
            return Err(ExtractError::Failed(describe(&out)));
        }
        String::from_utf8(out.stdout).map_err(|_| ExtractError::Failed("Ausgabe kein UTF-8".into()))
    }

    /// Löst die Anhänge (Dateien) aus einer Outlook-Nachricht.
    pub async fn msg_parts(&self, input: Vec<u8>) -> Result<MsgParts, ExtractError> {
        let out = self
            .run_limited(&["msg-parts".into()], input, MAX_PARTS_OUTPUT, WALL_TIMEOUT)
            .await?;
        if !out.status.success() {
            return Err(ExtractError::Failed(describe(&out)));
        }
        decode_parts(&out.stdout)
            .ok_or_else(|| ExtractError::Failed("Anhänge: Ausgabe ungültig".into()))
    }

    /// Prüft im Hilfsprozess, ob ein regulärer Ausdruck auf einen Text passt.
    /// Zu teure Ausdrücke enden nach [`REGEX_TIMEOUT`] mit `Timeout`.
    pub async fn regex_matches(&self, pattern: &str, text: &str) -> Result<bool, ExtractError> {
        let len = u32::try_from(pattern.len())
            .map_err(|_| ExtractError::Failed("Ausdruck zu lang".into()))?;
        let mut input = Vec::with_capacity(4 + pattern.len() + text.len());
        input.extend_from_slice(&len.to_le_bytes());
        input.extend_from_slice(pattern.as_bytes());
        input.extend_from_slice(text.as_bytes());
        let out = self
            .run_limited(&["regex".into()], input, 1, REGEX_TIMEOUT)
            .await?;
        if !out.status.success() {
            return Err(ExtractError::Failed(describe(&out)));
        }
        match out.stdout.as_slice() {
            b"1" => Ok(true),
            b"0" => Ok(false),
            _ => Err(ExtractError::Failed("Suche: Ausgabe ungültig".into())),
        }
    }

    /// Kodiert ein hochgeladenes Bild (PNG, JPEG, WebP) im Hilfsprozess neu und
    /// liefert ein PNG ohne Metadaten.
    pub async fn reencode_image(
        &self,
        shape: ImageShape,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, ExtractError> {
        // Nur Zahlen, die der Server selbst formatiert, gehen als Argumente mit.
        let args: Vec<String> = match shape {
            ImageShape::Avatar(None) => vec!["avatar".into()],
            ImageShape::Avatar(Some(c)) => vec![
                "avatar".into(),
                c.x.to_string(),
                c.y.to_string(),
                c.size.to_string(),
                c.width.to_string(),
                c.height.to_string(),
            ],
            ImageShape::Logo => vec!["logo".into()],
            ImageShape::Preview(p) => vec!["preview".into(), p.side().to_string()],
        };
        let max = match shape {
            ImageShape::Preview(Preview::View) => MAX_VIEW_OUTPUT,
            _ => MAX_IMAGE_OUTPUT,
        };
        let out = self.run(&args, input).await?;
        if out.status.code() == Some(EXIT_BAD_CROP) {
            return Err(ExtractError::BadCrop);
        }
        if !out.status.success() {
            return Err(ExtractError::Failed(describe(&out)));
        }
        // Dem Hilfsprozess wird nicht blind vertraut.
        if !out.stdout.starts_with(b"\x89PNG\r\n\x1a\n") || out.stdout.len() > max {
            return Err(ExtractError::Failed("Ausgabe ist kein gültiges PNG".into()));
        }
        Ok(out.stdout)
    }

    /// Prüft beim Start, dass die Sandbox greift: der Hilfsprozess versucht
    /// nach dem Einsperren eine Datei zu öffnen und muss dabei vom Kernel
    /// (Seccomp, SIGSYS) beendet werden. Gibt den Landlock-Status zurück.
    pub async fn self_check(&self) -> Result<String, ExtractError> {
        let out = self.run(&["selftest-open".into()], Vec::new()).await?;
        if out.status.signal() == Some(SIGSYS) {
            let line = out
                .stderr
                .lines()
                .find(|l| l.starts_with("sandbox:"))
                .unwrap_or("");
            Ok(line.to_owned())
        } else {
            Err(ExtractError::Failed(format!(
                "Sandbox greift nicht ({})",
                describe(&out)
            )))
        }
    }
}

fn describe(out: &RunOutput) -> String {
    let reason = out
        .stderr
        .lines()
        .find_map(|l| l.strip_prefix("error: "))
        .unwrap_or("ohne Meldung");
    match (out.status.code(), out.status.signal()) {
        (Some(c), _) => format!("Exit {c}: {reason}"),
        (None, Some(s)) => format!("Signal {s}"),
        _ => "unbekannt".into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 1×1-PNG, rot (auch für Tests anderer Module).
    pub(crate) const RED_PIXEL: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    pub(crate) fn extractor() -> Extractor {
        // Tests laufen aus target/<profil>/deps; kb-extract liegt eine Ebene höher.
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap().parent().unwrap();
        let bin = dir.join("kb-extract");
        assert!(
            bin.exists(),
            "kb-extract fehlt, vorher `cargo build` ausführen: {bin:?}"
        );
        Extractor::at(bin)
    }

    #[tokio::test]
    async fn sandbox_self_check_passes() {
        let line = extractor().self_check().await.unwrap();
        assert!(line.contains("seccomp=on"), "{line}");
    }

    #[tokio::test]
    async fn killed_is_not_the_fault_of_the_file() {
        let sh = Extractor::at("/bin/sh");
        let run = async |sig: &str| {
            let args = ["-c".into(), format!("kill -{sig} $$")];
            sh.run(&args, Vec::new()).await
        };
        assert!(matches!(run("KILL").await, Err(ExtractError::Killed)));
        // Das CPU-Limit dagegen gilt als Fehler der Datei.
        assert_eq!(run("XCPU").await.unwrap().status.signal(), Some(24));
    }

    #[tokio::test]
    async fn too_much_output_ends_at_once() {
        let sh = Extractor::at("/bin/sh");
        let run = async |script: &str| {
            let args = ["-c".into(), script.into()];
            let start = std::time::Instant::now();
            let res = sh
                .run_limited(&args, Vec::new(), 1000, Duration::from_secs(20))
                .await;
            assert!(start.elapsed() < Duration::from_secs(10), "{script}");
            res
        };
        let zeros = "head -c 1000000 /dev/zero";
        let res = run(zeros).await;
        assert!(matches!(res, Err(ExtractError::OutputTooLarge)), "{res:?}");
        // Viele Fehlermeldungen halten den Prozess nicht auf.
        let out = run(&format!("{zeros} >&2; echo ok")).await.unwrap();
        assert_eq!(out.stdout, b"ok\n");
        assert_eq!(out.stderr.len() as u64, MAX_STDERR);
    }

    #[tokio::test]
    async fn extracts_text_through_sandbox() {
        let text = extractor()
            .extract(Kind::Text, b"Hallo \xffWelt".to_vec())
            .await
            .unwrap();
        assert_eq!(text, "Hallo ÿWelt");
    }

    /// Kleinstes PDF mit einer Textzeile (Querverweise korrekt berechnet).
    pub(crate) fn minimal_pdf(text: &str) -> Vec<u8> {
        let content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                .to_owned(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[tokio::test]
    async fn extracts_json_and_pdf_through_sandbox() {
        let x = extractor();
        let json = x
            .extract(
                Kind::Json,
                r#"{"kunde":"Müller","summe":12.5}"#.as_bytes().to_vec(),
            )
            .await
            .unwrap();
        assert_eq!(json, "kunde\nMüller\nsumme\n12.5\n");
        let pdf = x
            .extract(Kind::Pdf, minimal_pdf("Rechnung Nummer 4711"))
            .await
            .unwrap();
        assert!(pdf.contains("Rechnung Nummer 4711"), "{pdf:?}");
        assert!(matches!(
            x.extract(Kind::Pdf, b"%PDF-1.4 kaputt".to_vec()).await,
            Err(ExtractError::Failed(_))
        ));
        assert!(matches!(
            x.extract(Kind::Text, b"\x00\x01binary".to_vec()).await,
            Err(ExtractError::Failed(_))
        ));
    }

    #[tokio::test]
    async fn reencodes_images_through_sandbox() {
        let png = RED_PIXEL;
        let x = extractor();
        let out = x
            .reencode_image(ImageShape::Avatar(None), png.to_vec())
            .await
            .unwrap();
        assert!(out.starts_with(b"\x89PNG"));
        assert!(
            x.reencode_image(ImageShape::Logo, png.to_vec())
                .await
                .is_ok()
        );
        assert!(
            x.reencode_image(ImageShape::Avatar(None), b"<svg/>".to_vec())
                .await
                .is_err()
        );
        // Der Ausschnitt kommt im Hilfsprozess an und wird geprüft.
        let crop = |width| Crop {
            x: 0,
            y: 0,
            size: 1,
            width,
            height: 1,
        };
        assert!(
            x.reencode_image(ImageShape::Avatar(Some(crop(1))), png.to_vec())
                .await
                .is_ok()
        );
        assert!(matches!(
            x.reencode_image(ImageShape::Avatar(Some(crop(2))), png.to_vec())
                .await,
            Err(ExtractError::BadCrop)
        ));
    }

    #[tokio::test]
    async fn large_input_is_streamed() {
        // 8 MiB hinein (größer als jeder Pipe-Puffer), Text wird auf 4 MiB gekürzt.
        let input = vec![b'a'; 8 * 1024 * 1024];
        let text = extractor().extract(Kind::Text, input).await.unwrap();
        assert_eq!(text.len(), 4 * 1024 * 1024);
    }
}
