//! Vergleichsform für die Suche.
//!
//! Index und Suchbegriff gehen durch dieselbe Faltung: Kleinschreibung, `ä ö ü`
//! als `ae oe ue`, `ß` als `ss`, andere Akzente fallen weg, Ligaturen aus PDFs
//! werden aufgelöst. Alles außer Buchstaben und Ziffern wird zu genau einem
//! Leerzeichen. So finden sich „Müller“, „MÜLLER“, „Mueller“ und ein zerlegtes
//! „Müller“ aus einem Mac-Dateinamen gegenseitig, und ein gefalteter Text
//! enthält keine Zeichen, die in einer FTS5-Abfrage etwas bedeuten.

use unicode_normalization::char::{canonical_combining_class, decompose_compatible};

/// Kürzere Wörter zählen nur als ganzes Wort (gefaltete Zeichen).
pub const MIN_PART: usize = 3;

const MONTHS: [&str; 12] = [
    "januar",
    "februar",
    "maerz",
    "april",
    "mai",
    "juni",
    "juli",
    "august",
    "september",
    "oktober",
    "november",
    "dezember",
];

/// Faltet `text` und ruft `emit` mit jedem Zeichen und der Byte-Stelle im
/// Original auf. Liefert `emit` `false`, endet der Lauf.
fn walk(text: &str, mut emit: impl FnMut(usize, char) -> bool) {
    let mut last: Option<char> = None;
    let mut gap = false;
    for (at, c) in text.char_indices() {
        // Unsichtbares (weiche Trennung, Nullbreite) trennt keine Wörter.
        if !c.is_control() && crate::text::is_hidden(c) {
            continue;
        }
        let mut go = true;
        decompose_compatible(c, |d| {
            for l in d.to_lowercase() {
                if !go {
                    return;
                }
                if canonical_combining_class(l) != 0 {
                    // Umlautpunkte: ä → ae; alle anderen Zeichen über oder
                    // unter dem Buchstaben fallen weg.
                    if l == '\u{308}' && !gap && matches!(last, Some('a' | 'o' | 'u')) {
                        last = Some('e');
                        go = emit(at, 'e');
                    }
                } else if l.is_alphanumeric() {
                    if gap && last.is_some() {
                        go = emit(at, ' ');
                    }
                    gap = false;
                    let (out, twice) = if l == 'ß' { ('s', true) } else { (l, false) };
                    last = Some(out);
                    go = go && emit(at, out) && (!twice || emit(at, out));
                } else {
                    gap = true;
                }
            }
        });
        if !go {
            return;
        }
    }
}

/// Gefaltete Form eines Textes.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    walk(text, |_, c| {
        out.push(c);
        true
    });
    out
}

/// Suchbare Schreibweisen eines Datums `JJJJ-MM-TT`: `2025 03 07`,
/// `07 03 2025`, `7 3 2025` und `7 maerz 2025`, je in einer Zeile.
pub fn fold_date(date: &str) -> String {
    let mut parts = date.splitn(3, '-').map(str::parse::<usize>);
    let (Some(Ok(y)), Some(Ok(m)), Some(Ok(d))) = (parts.next(), parts.next(), parts.next()) else {
        return String::new();
    };
    let Some(name) = m.checked_sub(1).and_then(|i| MONTHS.get(i)) else {
        return String::new();
    };
    format!("{y:04} {m:02} {d:02} \n {d:02} {m:02} {y:04} \n {d} {m} {y} \n {d} {name} {y}")
}

/// Muss ein Suchwort am Wortanfang stehen, auch wo sonst Wortteile zählen?
/// Das gilt für Mehrteiliges: `7.3.2024` soll nicht den 17.3.2024 finden.
pub fn starts_word(word: &str) -> bool {
    word.contains(' ')
}

/// Wo ein Suchwort in einem Text stehen darf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Überall, auch mitten im Wort (Titel und Angaben); Mehrteiliges nur am
    /// Wortanfang ([`starts_word`]).
    Anywhere,
    /// Nur am Wortanfang (Text aus Dateien und Notizen).
    WordStart,
}

/// Nächste Fundstelle eines gefalteten Worts ab `from` (Bytes in `folded`).
fn find(folded: &str, word: &str, place: Place, from: usize) -> Option<usize> {
    if word.is_empty() {
        return None;
    }
    let whole = word.chars().count() < MIN_PART;
    let bytes = folded.as_bytes();
    let mut start = from;
    loop {
        let at = start + folded.get(start..)?.find(word)?;
        let begins = at == 0 || bytes.get(at - 1) == Some(&b' ');
        let ends = matches!(bytes.get(at + word.len()), None | Some(b' '));
        let ok = if whole {
            begins && ends
        } else {
            begins || (place == Place::Anywhere && !starts_word(word))
        };
        if ok {
            return Some(at);
        }
        start = at + word.chars().next().map_or(1, char::len_utf8);
    }
}

/// Kommt das gefaltete Wort in `text` vor?
pub fn contains(text: &str, word: &str, place: Place) -> bool {
    find(&fold(text), word, place, 0).is_some()
}

/// Ein Stück Text, hervorgehoben oder nicht. Die Vorlage maskiert beides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    /// Text aus dem Original.
    pub text: String,
    /// Treffer?
    pub hit: bool,
}

/// Teilt einen kurzen Text in Treffer und Rest.
pub fn highlight(text: &str, words: &[String], place: Place) -> Vec<Piece> {
    let mut folded = String::new();
    // Je Byte in `folded` die Stelle im Original.
    let mut origin: Vec<usize> = Vec::new();
    walk(text, |at, c| {
        folded.push(c);
        origin.resize(folded.len(), at);
        true
    });
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for w in words {
        let mut from = 0;
        while let Some(at) = find(&folded, w, place, from) {
            from = at + w.len();
            if let (Some(&a), Some(&b)) = (origin.get(at), origin.get(from - 1)) {
                ranges.push((a, end_of_letter(text, b)));
            }
        }
    }
    ranges.sort_unstable();
    let mut out: Vec<Piece> = Vec::new();
    let mut done = 0;
    let mut push = |a: usize, b: usize, hit: bool| {
        if let Some(t) = text.get(a..b).filter(|t| !t.is_empty()) {
            match out.last_mut() {
                Some(p) if p.hit == hit => p.text.push_str(t),
                _ => out.push(Piece {
                    text: t.to_owned(),
                    hit,
                }),
            }
        }
    };
    for (a, b) in ranges {
        let a = a.max(done);
        if b > a {
            push(done, a, false);
            push(a, b, true);
            done = b;
        }
    }
    push(done, text.len(), false);
    out
}

/// Ende des Buchstabens an `at` samt angehängter Akzente.
fn end_of_letter(text: &str, at: usize) -> usize {
    let mut chars = text.get(at..).unwrap_or_default().chars();
    let mut end = at + chars.next().map_or(0, char::len_utf8);
    for c in chars.take_while(|c| canonical_combining_class(*c) != 0) {
        end += c.len_utf8();
    }
    end
}

/// Zeichen vor und nach der Fundstelle in einem Auszug.
const BEFORE: usize = 70;
const AFTER: usize = 170;

/// Auszug um die erste Fundstelle, mit Hervorhebung; `None` ohne Treffer.
pub fn excerpt(text: &str, words: &[String], place: Place) -> Option<Vec<Piece>> {
    let at = {
        let folded = fold(text);
        words
            .iter()
            .filter_map(|w| find(&folded, w, place, 0))
            .min()?
    };
    // Zweiter Lauf: Stelle im Original, ohne für lange Texte eine Tabelle zu halten.
    let (mut seen, mut source) = (0, 0);
    walk(text, |src, c| {
        source = src;
        seen += c.len_utf8();
        seen <= at
    });
    let (head, tail) = text.split_at_checked(source)?;
    let start = match head.char_indices().rev().nth(BEFORE - 1) {
        None => 0,
        // Nicht mitten im Wort anfangen.
        Some((i, _)) => head
            .get(i..)
            .and_then(|h| h.char_indices().find(|(_, c)| c.is_whitespace()))
            .map_or(source, |(o, c)| i + o + c.len_utf8()),
    };
    let end = match tail.char_indices().nth(AFTER) {
        None => text.len(),
        Some((i, _)) => tail
            .get(..i)
            .and_then(|t| t.rfind(char::is_whitespace))
            .filter(|o| *o > AFTER / 2)
            .map_or(source + i, |o| source + o),
    };
    let window = text.get(start..end)?;
    let mut line = window.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        line.insert_str(0, "… ");
    }
    if end < text.len() {
        line.push_str(" …");
    }
    Some(highlight(&line, words, place))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| fold(w)).collect()
    }

    /// Treffer in eckigen Klammern.
    fn show(p: &[Piece]) -> String {
        p.iter()
            .map(|p| {
                if p.hit {
                    format!("[{}]", p.text)
                } else {
                    p.text.clone()
                }
            })
            .collect()
    }

    #[test]
    fn folding() {
        assert_eq!(fold("Müller & Söhne"), "mueller soehne");
        assert_eq!(fold("Mu\u{308}ller"), "mueller");
        assert_eq!(fold("MUELLER"), "mueller");
        assert_eq!(fold("Straße STRAẞE"), "strasse strasse");
        assert_eq!(fold("Café, Citroën"), "cafe citroen");
        assert_eq!(fold("  E-Mail\n\n(neu)  "), "e mail neu");
        // Ligatur aus PDFs, weiches Trennzeichen, Nullbreite.
        assert_eq!(
            fold("\u{FB01}nanz Strom\u{AD}rech\u{200B}nung"),
            "finanz stromrechnung"
        );
        assert_eq!(fold("a\u{0}b\tc"), "a b c");
        assert_eq!(fold("\"*^():{}-+ €"), "");
        assert_eq!(fold("\u{308}u \u{308}"), "u");
    }

    #[test]
    fn dates() {
        assert!(fold_date("2025-03-07").contains("7 maerz 2025"));
        assert!(fold_date("2025-03-07").contains("07 03 2025"));
        assert_eq!(fold_date("2025-13-07"), "");
        assert_eq!(fold_date("2025-00-07"), "");
        assert_eq!(fold_date("quatsch"), "");
    }

    #[test]
    fn highlighting() {
        let h = |t: &str, w: &[&str], p| show(&highlight(t, &words(w), p));
        assert_eq!(
            h(
                "Stromrechnung März",
                &["rechnung", "maerz"],
                Place::Anywhere
            ),
            "Strom[rechnung] [März]"
        );
        assert_eq!(
            h("Stromrechnung", &["rechnung"], Place::WordStart),
            "Stromrechnung"
        );
        assert_eq!(h("Straße", &["strasse"], Place::Anywhere), "[Straße]");
        assert_eq!(
            h("Mu\u{308}ller", &["mü"], Place::Anywhere),
            "[Mu\u{308}]ller"
        );
        // Überlappende und mehrfache Treffer.
        assert_eq!(h("abcabc", &["abc", "bca"], Place::Anywhere), "[abcabc]");
        // Kurze Wörter nur ganz.
        assert_eq!(h("IT mit IT", &["it"], Place::Anywhere), "[IT] mit [IT]");
        assert_eq!(
            h("vom 12.03.2025", &["12.03.2025"], Place::WordStart),
            "vom [12.03.2025]"
        );
        assert_eq!(
            h("<b>fett</b>", &["fett"], Place::Anywhere),
            "<b>[fett]</b>"
        );
        assert_eq!(h("17.3.2024", &["7.3.2024"], Place::Anywhere), "17.3.2024");
        assert_eq!(h("nichts", &["", "x"], Place::Anywhere), "nichts");
    }

    #[test]
    fn excerpts() {
        let e = |t: &str, w: &[&str]| excerpt(t, &words(w), Place::WordStart).map(|p| show(&p));
        assert_eq!(e("Kurzer Text", &["text"]).unwrap(), "Kurzer [Text]");
        assert_eq!(e("Kurzer Text", &["fehlt"]), None);
        let long = format!(
            "{}Zähler\n4711 {}",
            "wort ".repeat(5000),
            "ende ".repeat(5000)
        );
        let out = e(&long, &["zaehler"]).unwrap();
        assert!(out.starts_with("… wort "), "{out}");
        assert!(out.contains("[Zähler] 4711 ende"), "{out}");
        assert!(out.ends_with("ende …"), "{out}");
        assert!(out.chars().count() < 280);
        // Ohne Leerraum und mit Mehrbyte-Zeichen: kein Absturz, begrenzt.
        let solid = format!("{} treffer{}", "ü".repeat(3000), "€ß".repeat(3000));
        let out = e(&solid, &["treffer"]).unwrap();
        assert!(
            out.contains("[treffer]") && out.chars().count() < 280,
            "{out}"
        );
    }
}
