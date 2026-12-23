//! Regulärer Ausdruck einer Regel auf einen Text anwenden.
//!
//! Ein laufender Ausdruck lässt sich nicht abbrechen, ein Prozess schon.
//! Deshalb läuft die Suche hier: der Server beendet den Hilfsprozess, wenn
//! sein Zeitlimit abläuft.

use regex::RegexBuilder;

/// Grenze für den übersetzten Ausdruck (Bytes), wie `REGEX_SIZE` im Server.
const REGEX_SIZE: usize = 1 << 20;

/// Eingabe: Länge des Ausdrucks (u32, Little Endian), Ausdruck, Text.
/// Ergebnis: `1` bei einem Treffer, sonst `0`.
pub fn regex(input: &[u8]) -> Result<Vec<u8>, String> {
    let (len, rest) = input.split_at_checked(4).ok_or("Eingabe zu kurz")?;
    let len = len
        .try_into()
        .map(u32::from_le_bytes)
        .map_err(|_| "Eingabe zu kurz")?;
    let len = usize::try_from(len).map_err(|_| "Länge ungültig")?;
    let (pattern, text) = rest.split_at_checked(len).ok_or("Länge ungültig")?;
    let pattern = std::str::from_utf8(pattern).map_err(|_| "Ausdruck kein UTF-8")?;
    let text = std::str::from_utf8(text).map_err(|_| "Text kein UTF-8")?;
    // Dieselben Einstellungen wie `rules::compile` im Server.
    let re = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .multi_line(true)
        .crlf(true)
        .size_limit(REGEX_SIZE)
        .dfa_size_limit(REGEX_SIZE)
        .nest_limit(64)
        .build()
        .map_err(|_| "Ausdruck ungültig")?;
    Ok(vec![if re.is_match(text) { b'1' } else { b'0' }])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pattern: &str, text: &str) -> Vec<u8> {
        let mut v = u32::try_from(pattern.len()).unwrap().to_le_bytes().to_vec();
        v.extend_from_slice(pattern.as_bytes());
        v.extend_from_slice(text.as_bytes());
        v
    }

    #[test]
    fn matches_and_rejects() {
        assert_eq!(regex(&frame("ä\\d+", "Ä12")).unwrap(), b"1");
        assert_eq!(regex(&frame("^b", "ab")).unwrap(), b"0");
        // `^` und `$` gelten je Zeile, auch mit Windows-Zeilenenden.
        assert_eq!(regex(&frame("^b$", "a\r\nb\r\nc")).unwrap(), b"1");
        assert!(regex(&frame("(a", "a")).is_err());
        assert!(regex(b"abc").is_err());
        assert!(regex(&[255, 255, 255, 255, b'a']).is_err());
        assert!(regex(&[1, 0, 0, 0, 0xff]).is_err());
    }
}
