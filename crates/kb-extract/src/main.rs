//! kb-extract – isolierter Hilfsprozess für Datei-Parser.
//!
//! Aufruf: `kb-extract <art>`; die Datei kommt über stdin, der extrahierte Text
//! geht nach stdout. Der Prozess sperrt sich vor dem Lesen der Eingabe selbst ein
//! (siehe [`sandbox`]) und läuft pro Datei genau einmal. Nur `embed` bleibt für
//! mehrere Texte bestehen (siehe [`embed`]).
//!
//! Exit-Codes: 0 = ok, 2 = Aufruf falsch, 3 = Sandbox fehlgeschlagen,
//! 4 = Eingabe zu groß, 5 = Format nicht lesbar.

mod embed;
#[cfg(test)]
mod fuzz;
mod html;
mod msg;
mod picture;
mod rtf;
mod sandbox;
mod search;
mod text;

use std::{
    io::{Read, Write},
    path::Path,
    process::ExitCode,
};

/// Höchstgröße der Eingabe (der Hauptprozess begrenzt zusätzlich).
const MAX_INPUT: u64 = 100 * 1024 * 1024;

/// CPU-Zeit für alle Texte eines `embed`-Prozesses zusammen. Danach startet der
/// Server einen neuen.
const EMBED_CPU_SECONDS: u64 = 1800;

/// Was der Prozess tun soll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Klartext (TXT): UTF-8, UTF-16 mit Startmarke oder Windows-1252.
    Text,
    /// JSON: Schlüssel und Werte als Text.
    Json,
    /// PDF: Text aller Seiten.
    Pdf,
    /// Outlook-Nachricht (.msg): Kopf und Text.
    Msg,
    /// Outlook-Nachricht (.msg): Anhänge (binär, siehe `msg::parts`).
    MsgParts,
    /// Bild als Profilbild neu kodieren (PNG 256 × 256), optional mit Ausschnitt.
    Avatar(Option<picture::Crop>),
    /// Bild als Logo neu kodieren (PNG, höchstens 512 × 512).
    Logo,
    /// Vorschaubild (PNG, Seitenverhältnis bleibt, Kantenlänge 32 bis 2048).
    Preview(picture::Shape),
    /// Regulären Ausdruck einer Regel auf einen Text anwenden.
    Regex,
    /// Selbsttest: versucht nach dem Einsperren eine Datei zu öffnen. Muss vom
    /// Kernel beendet werden; der Hauptprozess prüft das beim Start.
    SelftestOpen,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    if let (Some("embed"), [dir]) = (args.first().map(String::as_str), rest) {
        return embed(Path::new(dir));
    }
    let mode = match args.first().map(String::as_str) {
        Some("text") => Mode::Text,
        Some("json") => Mode::Json,
        Some("pdf") => Mode::Pdf,
        Some("msg") => Mode::Msg,
        Some("msg-parts") => Mode::MsgParts,
        Some("avatar") if rest.is_empty() => Mode::Avatar(None),
        Some("avatar") => match picture::Crop::parse(rest) {
            Some(c) => Mode::Avatar(Some(c)),
            None => return report_error(2, "Aufruf: kb-extract avatar [x y größe breite höhe]"),
        },
        Some("logo") => Mode::Logo,
        Some("preview") => match rest {
            [n] => match picture::Shape::preview(n) {
                Some(shape) => Mode::Preview(shape),
                None => return report_error(2, "Aufruf: kb-extract preview <32..2048>"),
            },
            _ => return report_error(2, "Aufruf: kb-extract preview <32..2048>"),
        },
        Some("regex") => Mode::Regex,
        Some("selftest-open") => Mode::SelftestOpen,
        _ => {
            return report_error(
                2,
                "Aufruf: kb-extract <text|json|pdf|msg|msg-parts|avatar|logo|preview|regex|embed|selftest-open>",
            );
        }
    };

    report_panics();
    match sandbox::apply(sandbox::Limits::default()) {
        Ok(report) => {
            let _ = writeln!(std::io::stderr(), "{report}");
        }
        Err(e) => return report_error(3, &e.to_string()),
    }

    match mode {
        Mode::SelftestOpen => {
            // Darf nie zurückkehren: openat ist nicht erlaubt.
            let opened = std::fs::File::open("/etc/hostname").is_ok();
            report_error(
                3,
                if opened {
                    "Sandbox offen: Datei geöffnet"
                } else {
                    "Sandbox offen"
                },
            )
        }
        Mode::Text => run(text::plain),
        Mode::Json => run(text::json),
        Mode::Pdf => run(text::pdf),
        Mode::Msg => run(msg::read),
        Mode::MsgParts => run(msg::parts),
        Mode::Avatar(crop) => run(|input| picture::reencode(input, picture::Shape::Avatar(crop))),
        Mode::Logo => run(|input| picture::reencode(input, picture::Shape::Fit(512))),
        Mode::Regex => run(search::regex),
        Mode::Preview(shape) => run(|input| picture::reencode(input, shape)),
    }
}

/// Lädt das Sprachmodell, sperrt den Prozess ein und beantwortet dann Anfragen.
fn embed(dir: &Path) -> ExitCode {
    report_panics();
    let embedder = match embed::Embedder::load(dir) {
        Ok(e) => e,
        Err(e) => return report_error(5, &e),
    };
    let limits = sandbox::Limits {
        cpu_seconds: EMBED_CPU_SECONDS,
        ..sandbox::Limits::default()
    };
    if let Err(e) = sandbox::apply(limits) {
        return report_error(3, &e.to_string());
    }
    match embedder.serve(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => report_error(5, &e),
    }
}

/// Liest stdin, wendet `f` an und schreibt das Ergebnis nach stdout.
fn run(f: impl FnOnce(&[u8]) -> Result<Vec<u8>, String>) -> ExitCode {
    let mut input = Vec::new();
    if std::io::stdin()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut input)
        .is_err()
    {
        return report_error(5, "Eingabe nicht lesbar");
    }
    if input.len() as u64 > MAX_INPUT {
        return report_error(4, "Eingabe zu groß");
    }
    let result = match f(&input) {
        Ok(r) => r,
        // Eigener Code, damit der Server „Ausschnitt“ von „kein Bild“ unterscheiden kann.
        Err(e) if e == picture::BAD_CROP => return report_error(EXIT_BAD_CROP, &e),
        Err(e) => return report_error(5, &e),
    };
    let mut out = std::io::stdout().lock();
    if out.write_all(&result).and_then(|()| out.flush()).is_err() {
        return report_error(5, "Ausgabe fehlgeschlagen");
    }
    ExitCode::SUCCESS
}

/// Exit-Code: Ausschnitt passt nicht zum Bild.
const EXIT_BAD_CROP: u8 = 6;

/// Meldet Panics in Parsern (kaputte Dateien) sauber als „nicht lesbar“. Der
/// Standard-Hook bräuchte Systemaufrufe (z. B. gettid), die Seccomp verbietet.
/// Nur der Ort, nie die Meldung: sie kann Inhalte der Datei enthalten.
fn report_panics() {
    std::panic::set_hook(Box::new(|info| {
        let place = info
            .location()
            .map(|l| format!(" ({}:{})", l.file(), l.line()))
            .unwrap_or_default();
        let _ = writeln!(std::io::stderr(), "error: Parser-Fehler{place}");
        std::process::exit(5);
    }));
}

fn report_error(code: u8, msg: &str) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "error: {msg}");
    ExitCode::from(code)
}
