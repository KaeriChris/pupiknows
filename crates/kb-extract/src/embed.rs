//! Berechnet Vektoren für die Ähnlichkeitssuche.
//!
//! Anders als die übrigen Aufgaben bleibt der Prozess für mehrere Texte bestehen,
//! weil das Laden des Sprachmodells dauert. Das Modell liest er, bevor er sich
//! einsperrt, die Texte erst danach. Er merkt sich zwischen zwei Texten nichts.
//!
//! Anfrage: 1 Byte Rolle, 4 Byte Länge, Text. Antwort: [`network::WIDTH`]
//! Kommazahlen zu je 4 Byte, zusammen ein Vektor der Länge 1.

mod network;
mod tensors;
mod tokens;

use std::{
    io::{Read, Write},
    path::Path,
};

use network::{MAX_TOKENS, Network, VOCABULARY, WIDTH};
use tokens::Tokens;

/// Längster Text in Byte.
const MAX_TEXT: u32 = 64 * 1024;

/// Wozu ein Text dient. Das Modell wurde mit diesen Vorsätzen trainiert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Passage,
    Query,
}

impl Role {
    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Passage),
            1 => Some(Self::Query),
            _ => None,
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Passage => "passage: ",
            Self::Query => "query: ",
        }
    }

    /// Alltägliche Beispiele, siehe [`Embedder::load`].
    fn samples(self) -> &'static [&'static str] {
        match self {
            Self::Passage => &[
                "Protokoll der Sitzung\nAnwesend waren alle Mitglieder, die Tagesordnung wurde angenommen.",
                "Rechnung Nr. 1234\nBetrag 59,90 Euro, zahlbar innerhalb von 14 Tagen.",
                "Einkaufsliste\nMilch, Eier, Butter, Käse",
                "Gebrauchsanleitung\nVor der ersten Benutzung bitte sorgfältig lesen.",
                "Brief an die Bank",
                "Foto vom Ausflug",
                "Idee: neue Website\nStartseite einfacher machen, weniger Text.",
                "Kontakt\nTelefon, Anschrift und Öffnungszeiten",
                "Vertrag\nZwischen den Parteien wird Folgendes vereinbart.",
                "Lebenslauf",
                "Notiz\nAnrufen und nach dem Preis fragen",
                "Meeting notes\nWe agreed to ship the new version next week.",
                "Rezept\nZutaten mischen und eine halbe Stunde ruhen lassen.",
                "Kalender 2025",
                "Bericht\nDie Ergebnisse des letzten Quartals im Überblick.",
                "Buch\nZusammenfassung des ersten Kapitels",
            ],
            Self::Query => &[
                "Rechnung vom Mai",
                "wo ist der Vertrag",
                "Rezept",
                "wann war die Sitzung",
                "Telefonnummer",
                "Anleitung",
                "Fotos",
                "was wurde beschlossen",
                "Bericht",
                "Termin",
                "meeting notes",
                "wie funktioniert das",
                "Preis",
                "offene Aufgaben",
                "Brief",
                "Adresse",
            ],
        }
    }
}

/// Geladenes Modell mit Wortschatz.
pub struct Embedder {
    network: Network,
    tokens: Tokens,
    /// Durchschnitt der Beispiele je Rolle.
    usual: [Vec<f32>; 2],
}

impl Embedder {
    /// Lädt `model.onnx` und `tokenizer.json` aus einem Ordner.
    ///
    /// Das Modell legt alle Texte dicht beieinander ab: Auch Fremdes erreicht eine
    /// Ähnlichkeit von 0,8. Wird abgezogen, was alltägliche Texte gemeinsam haben,
    /// liegt Fremdes nahe 0 und eine Mindestähnlichkeit wird brauchbar.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let read = |name: &str| {
            std::fs::read(dir.join(name)).map_err(|e| format!("Modell nicht lesbar ({name}): {e}"))
        };
        let tokens = Tokens::parse(&read("tokenizer.json")?)?;
        if tokens.max_id() as usize >= VOCABULARY {
            return Err("Wortschatz passt nicht zum Modell".into());
        }
        let mut this = Self {
            network: Network::load(read("model.onnx")?)?,
            tokens,
            usual: [vec![0.0; WIDTH], vec![0.0; WIDTH]],
        };
        this.usual = [Role::Passage, Role::Query].map(|role| {
            let mut mean = vec![0f32; WIDTH];
            let samples = role.samples();
            for text in samples {
                let v = this.raw(role, text);
                mean.iter_mut().zip(v).for_each(|(m, v)| *m += v);
            }
            mean.iter_mut().for_each(|m| *m /= samples.len() as f32);
            mean
        });
        Ok(this)
    }

    fn raw(&self, role: Role, text: &str) -> Vec<f32> {
        let text = format!("{}{text}", role.prefix());
        unit(self.network.run(&self.tokens.encode(&text, MAX_TOKENS)))
    }

    fn vector(&self, role: Role, text: &str) -> Vec<f32> {
        let [passage, query] = &self.usual;
        let usual = match role {
            Role::Passage => passage,
            Role::Query => query,
        };
        let mut v = self.raw(role, text);
        v.iter_mut().zip(usual).for_each(|(v, u)| *v -= u);
        unit(v)
    }

    /// Beantwortet Anfragen, bis die Eingabe endet.
    pub fn serve(&self, mut input: impl Read, mut output: impl Write) -> Result<(), String> {
        loop {
            let mut role = [0u8; 1];
            if input.read(&mut role).map_err(|e| e.to_string())? == 0 {
                return Ok(());
            }
            let role = Role::from_byte(role[0]).ok_or("Anfrage ungültig")?;
            let mut len = [0u8; 4];
            input.read_exact(&mut len).map_err(|e| e.to_string())?;
            let len = u32::from_le_bytes(len);
            if len > MAX_TEXT {
                return Err("Anfrage zu lang".into());
            }
            let mut text = vec![0u8; len as usize];
            input.read_exact(&mut text).map_err(|e| e.to_string())?;
            let text = std::str::from_utf8(&text).map_err(|_| "Anfrage kein UTF-8")?;
            let answer: Vec<u8> = self
                .vector(role, text)
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            output
                .write_all(&answer)
                .and_then(|()| output.flush())
                .map_err(|e| e.to_string())?;
        }
    }
}

/// Bringt einen Vektor auf Länge 1.
fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let length = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    v.iter_mut().for_each(|x| *x /= length);
    v
}
