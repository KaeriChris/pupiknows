//! Zerlegt Text in die Wortteile, die das Sprachmodell kennt (Unigram-Verfahren
//! von SentencePiece): Unter allen Zerlegungen gewinnt die mit der höchsten Summe
//! der Bewertungen.

use std::collections::HashMap;

use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

/// Kennzeichen für Leerzeichen im Wortschatz.
const SPACE: char = '\u{2581}';
/// Anfang und Ende eines Textes.
const START: u32 = 0;
const END: u32 = 2;
/// Platzhalter aus dem Training.
const MASK: &str = "<mask>";
/// Abzug für Zeichen, die im Wortschatz fehlen (wie im Original).
const UNKNOWN_PENALTY: f32 = 10.0;

#[derive(Deserialize)]
struct File {
    model: Model,
}

#[derive(Deserialize)]
struct Model {
    unk_id: u32,
    vocab: Vec<(String, f32)>,
}

/// Wortschatz des Modells.
pub struct Tokens {
    pieces: HashMap<Box<str>, (u32, f32)>,
    unknown: u32,
    unknown_score: f32,
    /// Längster Wortteil in Zeichen.
    longest: usize,
}

impl Tokens {
    /// Liest `tokenizer.json`.
    pub fn parse(json: &[u8]) -> Result<Self, String> {
        let File { model } =
            serde_json::from_slice(json).map_err(|e| format!("Wortschatz nicht lesbar: {e}"))?;
        let mut pieces = HashMap::with_capacity(model.vocab.len());
        let (mut lowest, mut longest) = (0f32, 1);
        for (id, (piece, score)) in (0u32..).zip(model.vocab) {
            // Steuerzeichen des Modells (`<s>` usw.) sind in einem Text nur Text.
            if id <= model.unk_id || piece == MASK {
                continue;
            }
            lowest = lowest.min(score);
            longest = longest.max(piece.chars().count());
            pieces.insert(piece.into_boxed_str(), (id, score));
        }
        Ok(Self {
            pieces,
            unknown: model.unk_id,
            unknown_score: lowest - UNKNOWN_PENALTY,
            longest,
        })
    }

    /// Größte vergebene Nummer.
    pub fn max_id(&self) -> u32 {
        self.pieces.values().map(|(id, _)| *id).max().unwrap_or(0)
    }

    /// Nummern der Wortteile mit Anfangs- und Endezeichen, höchstens `max` Stück.
    pub fn encode(&self, text: &str, max: usize) -> Vec<u32> {
        let text = normalize(text);
        let mut ids = vec![START];
        ids.extend(self.split(&text));
        ids.truncate(max.saturating_sub(1));
        ids.push(END);
        ids
    }

    fn split(&self, text: &str) -> Vec<u32> {
        let ends: Vec<usize> = text.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
        // Beste Zerlegung bis zu jeder Zeichengrenze: Bewertung, Anfang des
        // letzten Teils, seine Nummer.
        let mut best: Vec<(f32, usize, u32)> = Vec::with_capacity(ends.len() + 1);
        best.push((0.0, 0, self.unknown));
        for (last, end) in ends.iter().enumerate() {
            let mut winner = (f32::NEG_INFINITY, last, self.unknown);
            for first in (last + 1).saturating_sub(self.longest)..=last {
                let start = first.checked_sub(1).and_then(|p| ends.get(p)).copied();
                let piece = text.get(start.unwrap_or(0)..*end).unwrap_or_default();
                let before = best.get(first).map_or(f32::NEG_INFINITY, |b| b.0);
                let (id, score) = match self.pieces.get(piece) {
                    Some(known) => *known,
                    None if first == last => (self.unknown, self.unknown_score),
                    None => continue,
                };
                if before + score > winner.0 {
                    winner = (before + score, first, id);
                }
            }
            best.push(winner);
        }
        let mut ids = Vec::new();
        let mut at = ends.len();
        while at > 0 {
            let Some((_, first, id)) = best.get(at).copied() else {
                break;
            };
            // Unbekannte Zeichen hintereinander zählen als eines.
            if id != self.unknown || ids.last() != Some(&self.unknown) {
                ids.push(id);
            }
            at = first;
        }
        ids.reverse();
        ids
    }
}

/// Vereinheitlicht Schreibweisen (NFKC) und Leerraum und setzt das Kennzeichen
/// für Leerzeichen, auch vor das erste Wort.
fn normalize(text: &str) -> String {
    let clean: String = text
        .chars()
        .filter(|c| c.is_whitespace() || !(c.is_control() || is_invisible(*c)))
        .nfkc()
        .collect();
    let mut out = String::with_capacity(clean.len() + 8);
    for word in clean.split_whitespace() {
        out.push(SPACE);
        out.push_str(word);
    }
    out
}

/// Zeichen ohne Breite, die nur die Darstellung steuern.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}' | '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small() -> Tokens {
        Tokens::parse(
            r#"{"model":{"unk_id":3,"vocab":[["<s>",0],["<pad>",0],["</s>",0],["<unk>",0],
            ["▁",-5],["▁Haus",-6],["▁Haustür",-7],["tür",-6],["schlüssel",-6],["s",-4]]}}"#
                .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn best_split_wins() {
        let t = small();
        assert_eq!(t.encode("Haustürschlüssel", 100), [0, 6, 8, 2]);
        assert_eq!(t.encode("  Haus \n Haustür ", 100), [0, 5, 6, 2]);
        assert_eq!(t.encode("", 100), [0, 2]);
    }

    #[test]
    fn unknown_and_control_text() {
        let t = small();
        // „xyz“ zählt als ein unbekannter Teil, `<s>` ist gewöhnlicher Text.
        assert_eq!(t.encode("Haus xyz", 100), [0, 5, 4, 3, 2]);
        assert_eq!(t.encode("<s>", 100), [0, 4, 3, 9, 3, 2]);
        assert_eq!(t.encode("Ha\u{200b}us\u{0}", 100), [0, 5, 2]);
    }

    #[test]
    fn long_text_is_cut() {
        let ids = small().encode(&"Haus ".repeat(50), 10);
        assert_eq!(ids.len(), 10);
        assert_eq!(ids.last(), Some(&END));
    }
}
