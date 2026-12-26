//! Prüfung von einzeiligen Texten aus Formularen (Namen, Titel, Dateinamen).
//!
//! Abgelehnt bzw. entfernt werden Steuerzeichen (Kategorie Cc) und unsichtbare
//! Format- und Richtungszeichen (u. a. U+202E), mit denen sich z. B. ein
//! `rechnung<U+202E>fdp.exe` als `rechnungexe.pdf` tarnen ließe.

use std::borrow::Cow;

use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};

/// Zusammengesetzte Form (NFC): „ü“ als ein Zeichen. Dateinamen vom Mac und
/// Text aus PDFs enthalten Umlaute oft zerlegt (u + Punkte); ohne diesen
/// Schritt wären „Müller“ und „Müller“ verschiedene Wörter.
pub fn nfc(s: &str) -> Cow<'_, str> {
    if is_nfc_quick(s.chars()) == IsNormalized::Yes {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.nfc().collect())
    }
}

/// Unsichtbare oder richtungsändernde Zeichen, die in Namen nichts verloren haben.
pub fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}'                  // weiches Trennzeichen
            | '\u{061C}'                // arabisches Richtungszeichen
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'   // Nullbreite, LRM, RLM
            | '\u{202A}'..='\u{202E}'   // Einbettungen, Überschreibungen
            | '\u{2060}'..='\u{2069}'   // Wortverbinder, Isolates
            | '\u{FEFF}'                // BOM
            | '\u{FFF9}'..='\u{FFFB}')
}

/// Ein Zeilen-Text mit `min..=max` Zeichen (nach Trimmen), ohne versteckte
/// Zeichen, in NFC.
pub fn line(raw: &str, min: usize, max: usize) -> Option<String> {
    let t = nfc(raw.trim());
    let n = t.chars().count();
    ((min..=max).contains(&n) && !t.chars().any(is_hidden)).then(|| t.into_owned())
}

/// Entfernt versteckte Zeichen statt abzulehnen (für Werte vom Browser, die
/// nicht direkt eingetippt werden, z. B. Dateinamen).
pub fn strip_hidden(raw: &str) -> impl Iterator<Item = char> + '_ {
    raw.chars().filter(|c| !is_hidden(*c))
}

/// Kürzt auf höchstens `max` Zeichen, möglichst an einem Leerzeichen, und macht aus
/// Zeilenumbrüchen Leerzeichen.
pub fn shorten(s: &str, max: usize) -> String {
    let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some((cut, _)) = line.char_indices().nth(max) else {
        return line;
    };
    let head = line.get(..cut).unwrap_or(&line);
    let end = head.rfind(' ').filter(|i| *i > cut / 2).unwrap_or(cut);
    format!("{} …", head.get(..end).unwrap_or(head))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_hidden_characters() {
        assert_eq!(line("  Familie ", 1, 64), Some("Familie".into()));
        assert!(line("", 1, 64).is_none());
        assert!(line(&"x".repeat(65), 1, 64).is_none());
        assert!(line(&"ä".repeat(64), 1, 64).is_some());
        for bad in [
            "a\u{7}b",
            "rechnung\u{202E}fdp.exe",
            "a\u{200B}b",
            "\u{2066}x",
            "x\u{FEFF}",
        ] {
            assert!(line(bad, 1, 64).is_none(), "{bad:?}");
        }
        assert_eq!(strip_hidden("a\u{202E}b\nc").collect::<String>(), "abc");
        assert_eq!(line("Mu\u{308}ller", 1, 6), Some("Müller".into()));
        // Normale Sonderzeichen bleiben erlaubt.
        assert!(line("Müller-Lüdenscheidt & Söhne 😀", 1, 64).is_some());
    }
}
