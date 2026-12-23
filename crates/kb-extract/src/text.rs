//! Text aus Dateien: Klartext, JSON und PDF.
//!
//! Ergebnis ist immer UTF-8-Text für Anzeige und Suche, höchstens
//! [`MAX_TEXT`] Byte. Steuerzeichen außer Zeilenumbruch und Tab werden zu
//! Leerzeichen. Was kein Text ist, wird abgelehnt statt geraten.

use std::borrow::Cow;

use encoding_rs::{Encoding, WINDOWS_1252};
use serde_json::Value;

/// Höchstlänge des Ergebnisses (danach wird abgeschnitten).
pub const MAX_TEXT: usize = 4 * 1024 * 1024;

/// Unsichtbare Zeichen, die die Anzeige verfälschen können (Richtungs- und
/// Formatzeichen). Dieselbe Liste wie `text::is_hidden` im Server.
pub(crate) fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}')
}

/// Zeichen ohne Breite, die mitten in einem Wort stehen können (weiches
/// Trennzeichen, Nullbreite). Ein Leerzeichen an ihrer Stelle zerrisse das Wort.
fn is_joint(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}'
    )
}

/// Entfernt Zeichen ohne Breite, ersetzt andere Steuer- und Formatzeichen und begrenzt die Länge (an einer
/// Zeichengrenze). Leerer Text gilt als „kein Text“ (z. B. eingescanntes PDF).
pub(crate) fn finish(text: &str) -> Result<Vec<u8>, String> {
    let mut out = String::with_capacity(text.len().min(MAX_TEXT));
    for c in text.chars().filter(|c| !is_joint(*c)) {
        let c = if is_hidden(c) && c != '\n' && c != '\t' {
            ' '
        } else {
            c
        };
        if out.len() + c.len_utf8() > MAX_TEXT {
            break;
        }
        out.push(c);
    }
    if out.trim().is_empty() {
        return Err("kein Text enthalten".into());
    }
    Ok(out.into_bytes())
}

/// Klartext, Zeichensatz siehe [`decode`]. Dateien mit Null-Bytes sind binär
/// und werden abgelehnt.
pub fn plain(input: &[u8]) -> Result<Vec<u8>, String> {
    let text = decode(input);
    if text.contains('\0') {
        return Err("kein Text (Null-Bytes)".into());
    }
    finish(&text)
}

/// Zeichensatz: laut Startmarke (BOM) UTF-8 oder UTF-16, sonst UTF-8. Ist das
/// ungültig, war es meist Windows-1252 (so speichert Excel CSV-Dateien). Eine
/// UTF-8-Datei mit einzelnen kaputten Stellen bleibt UTF-8, sonst würden alle
/// ihre Umlaute falsch.
fn decode(input: &[u8]) -> Cow<'_, str> {
    if let Some((encoding, bom)) = Encoding::for_bom(input) {
        let rest = input.get(bom..).unwrap_or_default();
        return encoding.decode_without_bom_handling(rest).0;
    }
    let (mut good, mut bad) = (0usize, 0usize);
    for chunk in input.utf8_chunks() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += usize::from(!chunk.invalid().is_empty());
    }
    if bad > good {
        WINDOWS_1252.decode_without_bom_handling(input).0
    } else {
        String::from_utf8_lossy(input)
    }
}

/// JSON: Schlüssel (alphabetisch je Objekt) und Werte, je Zeile einer. Die Verschachtelungstiefe
/// begrenzt `serde_json` (128 Ebenen).
pub fn json(input: &[u8]) -> Result<Vec<u8>, String> {
    let value: Value = serde_json::from_slice(input).map_err(|e| format!("kein JSON: {e}"))?;
    // Eigener Stapel statt Rekursion; Schlüssel kommen vor ihrem Wert.
    enum Item<'a> {
        Key(&'a str),
        Val(&'a Value),
    }
    let mut lines = String::new();
    let mut stack = vec![Item::Val(&value)];
    while let Some(item) = stack.pop() {
        if lines.len() > MAX_TEXT {
            break;
        }
        match item {
            Item::Key(k) => push_line(&mut lines, k),
            Item::Val(Value::Null) => {}
            Item::Val(Value::Bool(b)) => push_line(&mut lines, if *b { "true" } else { "false" }),
            Item::Val(Value::Number(n)) => push_line(&mut lines, &n.to_string()),
            Item::Val(Value::String(s)) => push_line(&mut lines, s),
            // Rückwärts auf den Stapel, damit die Reihenfolge erhalten bleibt.
            Item::Val(Value::Array(items)) => stack.extend(items.iter().rev().map(Item::Val)),
            Item::Val(Value::Object(map)) => {
                for (k, v) in map.iter().rev() {
                    stack.push(Item::Val(v));
                    stack.push(Item::Key(k));
                }
            }
        }
    }
    finish(&lines)
}

fn push_line(out: &mut String, s: &str) {
    out.push_str(s);
    out.push('\n');
}

/// PDF: Text aller Seiten. Verschlüsselte oder kaputte PDFs werden abgelehnt.
pub fn pdf(input: &[u8]) -> Result<Vec<u8>, String> {
    if !input.starts_with(b"%PDF-") {
        return Err("kein PDF".into());
    }
    let text = pdf_extract::extract_text_from_mem(input).map_err(|e| format!("PDF: {e}"))?;
    finish(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_hyphens_do_not_split_words() {
        assert_eq!(
            finish("Strom\u{AD}rech\u{200B}nung\u{202E}x").unwrap(),
            "Stromrechnung x".as_bytes()
        );
    }

    #[test]
    fn plain_text_rules() {
        assert_eq!(
            plain(b"\xEF\xBB\xBFHallo\x07Welt\n").unwrap(),
            b"Hallo Welt\n"
        );
        assert!(plain(b"PK\x03\x04\x00\x00").is_err());
        // Richtungszeichen verfälschen die Anzeige nicht.
        assert_eq!(
            plain("Betrag: \u{202E}00,001".as_bytes()).unwrap(),
            b"Betrag:  00,001"
        );
        assert!(plain(b" \n\t ").is_err());
        assert!(json(b"[null, {}]").is_err());
    }

    #[test]
    fn charsets_from_windows() {
        let want = "Größe;Übung;5 €\n";
        let read = |b: &[u8]| String::from_utf8(plain(b).unwrap()).unwrap();
        assert_eq!(read(want.as_bytes()), want);
        assert_eq!(read(b"Gr\xF6\xDFe;\xDCbung;5 \x80\n"), want);
        let utf16 = |bom: [u8; 2], unit: fn(u16) -> [u8; 2]| {
            let mut b = bom.to_vec();
            b.extend(want.encode_utf16().flat_map(unit));
            b
        };
        assert_eq!(read(&utf16([0xFF, 0xFE], u16::to_le_bytes)), want);
        assert_eq!(read(&utf16([0xFE, 0xFF], u16::to_be_bytes)), want);
        // UTF-8 mit einer kaputten Stelle: Die Umlaute bleiben richtig.
        assert_eq!(read(b"M\xC3\xBCller \xFF"), "Müller \u{fffd}");
        // Hinter der Startmarke stehen Null-Zeichen oder ein halbes Zeichen.
        assert!(plain(b"\xFF\xFEa\0\0\0").is_err());
        assert_eq!(read(b"\xFF\xFEa\0b"), "a\u{fffd}");
    }

    #[test]
    fn json_keys_and_values() {
        let out =
            json(br#"{"name":"Anna","alter":42,"tags":["a","b"],"leer":null,"ok":true}"#).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            // Schlüssel alphabetisch (serde_json ohne `preserve_order`).
            "alter\n42\nleer\nname\nAnna\nok\ntrue\ntags\na\nb\n"
        );
        assert!(json(b"{nicht json").is_err());
        // Zu tief verschachtelt: serde_json bricht ab, kein Stapelüberlauf.
        let deep = "[".repeat(10_000) + &"]".repeat(10_000);
        assert!(json(deep.as_bytes()).is_err());
    }

    #[test]
    fn output_is_limited() {
        let big = "ä".repeat(MAX_TEXT);
        let out = plain(big.as_bytes()).unwrap();
        assert!(out.len() <= MAX_TEXT);
        assert!(String::from_utf8(out).is_ok());
    }

    #[test]
    fn pdf_rejects_garbage() {
        assert!(pdf(b"hallo").is_err());
        assert!(pdf(b"%PDF-1.4 kaputt").is_err());
    }
}
