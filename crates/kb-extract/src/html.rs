//! HTML zu Klartext, für Mails ohne Klartext.
//!
//! Kein Browser und kein DOM: Tags werden entfernt, Block-Elemente werden zu
//! Zeilenumbrüchen, Entities werden aufgelöst. Inhalte von `script`, `style`,
//! `head` und ähnlichen Elementen fallen weg. Nichts wird nachgeladen; Links
//! und Bilder werden nicht ausgewertet.

/// Elemente, deren Inhalt nie Text ist.
const SKIP: [&str; 8] = [
    "script", "style", "head", "title", "noscript", "template", "svg", "object",
];

/// Elemente, die eine neue Zeile beginnen.
const BLOCK: [&str; 24] = [
    "p",
    "div",
    "br",
    "tr",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "table",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "blockquote",
    "hr",
    "section",
    "article",
    "header",
    "footer",
    "pre",
    "address",
];

/// Wandelt HTML in lesbaren Text um.
pub fn to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut pre = 0usize;
    let mut rest = html;
    let lower = html.to_ascii_lowercase();
    let mut missing: Vec<String> = Vec::new();
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            text(&mut out, rest, pre > 0);
            break;
        };
        let (before, tail) = rest.split_at(lt);
        text(&mut out, before, pre > 0);
        // Kommentar, Doctype, CDATA, Verarbeitungsanweisung.
        if let Some(t) = tail.strip_prefix("<!--") {
            rest = t
                .find("-->")
                .map_or("", |e| t.get(e + 3..).unwrap_or_default());
            continue;
        }
        if tail.starts_with("<!") || tail.starts_with("<?") {
            rest = tail
                .find('>')
                .map_or("", |e| tail.get(e + 1..).unwrap_or_default());
            continue;
        }
        let (tag, after) = tag(tail);
        rest = after;
        let Some(Tag {
            name,
            closing,
            self_closing,
        }) = tag
        else {
            // Kein Tag (z. B. „a < b“): das Zeichen ist Text.
            out.push('<');
            rest = tail.get(1..).unwrap_or_default();
            continue;
        };
        if !closing && !self_closing && SKIP.contains(&name.as_str()) {
            // Inhalt bis zum passenden Ende-Tag überspringen; darin gibt es
            // weder Kommentare noch Tags.
            // Kleinschreibung einmal für alles; fehlt ein Ende-Tag einmal, fehlt
            // es auch später (sonst würde jede Suche bis zum Ende laufen).
            let offset = html.len() - rest.len();
            let found = if missing.contains(&name) {
                None
            } else {
                let at = lower
                    .get(offset..)
                    .unwrap_or_default()
                    .find(&format!("</{name}"));
                if at.is_none() {
                    missing.push(name.clone());
                }
                at
            };
            match found {
                Some(at) => {
                    let after_close = rest.get(at..).unwrap_or_default();
                    rest = after_close
                        .find('>')
                        .map_or("", |e| after_close.get(e + 1..).unwrap_or_default());
                }
                // Skripte und Stile ohne Ende: der Rest ist kein Text.
                None if matches!(name.as_str(), "script" | "style") => rest = "",
                // Sonst nur das Tag selbst auslassen.
                None => {}
            }
            continue;
        }
        match name.as_str() {
            "pre" if closing => pre = pre.saturating_sub(1),
            "pre" => pre += 1,
            _ => {}
        }
        if BLOCK.contains(&name.as_str()) {
            newline(&mut out);
        } else if name == "li" && !closing {
            newline(&mut out);
            out.push_str("- ");
        } else if matches!(name.as_str(), "td" | "th") && !closing {
            space(&mut out);
        }
    }
    tidy(&out)
}

/// Ein gelesenes Tag.
struct Tag {
    /// Name in Kleinbuchstaben.
    name: String,
    /// `</…>`.
    closing: bool,
    /// `<…/>`.
    self_closing: bool,
}

/// Liest ein Tag ab `<`. `None`, wenn es kein Tag ist. Anführungszeichen
/// zählen nur direkt nach `=` (Attributwert) und dürfen `>` enthalten.
fn tag(s: &str) -> (Option<Tag>, &str) {
    let body = s.get(1..).unwrap_or_default();
    let (closing, body) = match body.strip_prefix('/') {
        Some(b) => (true, b),
        None => (false, body),
    };
    if !body.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return (None, s);
    }
    let name: String = body
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let mut quote: Option<char> = None;
    let mut prev = ' ';
    for (i, c) in body.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') if prev == '=' => quote = Some(c),
            (None, '>') => {
                let tag = Tag {
                    name,
                    closing,
                    self_closing: prev == '/',
                };
                return (Some(tag), body.get(i + 1..).unwrap_or_default());
            }
            _ => {}
        }
        if quote.is_none() && !c.is_whitespace() {
            prev = c;
        }
    }
    // Nicht geschlossenes Tag: der Rest ist kein Text.
    let tag = Tag {
        name,
        closing,
        self_closing: false,
    };
    (Some(tag), "")
}

/// Hängt Text an: Leerraum wird zusammengefasst (außer in `pre`), Entities
/// aufgelöst.
fn text(out: &mut String, s: &str, pre: bool) {
    let decoded = entities(s);
    if pre {
        out.push_str(&decoded);
        return;
    }
    for c in decoded.chars() {
        if c.is_whitespace() && c != '\u{A0}' {
            space(out);
        } else {
            out.push(c);
        }
    }
}

fn space(out: &mut String) {
    if !out.is_empty() && !out.ends_with([' ', '\n']) {
        out.push(' ');
    }
}

fn newline(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\n');
}

/// Zeilen trimmen, mehr als eine Leerzeile zusammenfassen.
fn tidy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let line = line.trim_matches(|c: char| c == ' ' || c == '\u{A0}');
        if line.is_empty() {
            blank += 1;
            if blank > 1 || out.is_empty() {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// Löst Zeichen-Entities auf; Unbekanntes bleibt wörtlich stehen.
fn entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).unwrap_or_default());
        let tail = rest.get(amp..).unwrap_or_default();
        let end = tail
            .char_indices()
            .take(12)
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i);
        let decoded = end.and_then(|e| entity(tail.get(1..e).unwrap_or_default()));
        match (decoded, end) {
            (Some(c), Some(e)) => {
                if let Some(c) = c {
                    out.push(c);
                }
                rest = tail.get(e + 1..).unwrap_or_default();
            }
            _ => {
                out.push('&');
                rest = tail.get(1..).unwrap_or_default();
            }
        }
    }
    out.push_str(rest);
    out
}

/// Ein Entity ohne `&` und `;`. `Some(None)`: bekannt, ergibt kein Zeichen.
fn entity(name: &str) -> Option<Option<char>> {
    if let Some(num) = name.strip_prefix('#') {
        let n = match num.strip_prefix(['x', 'X']) {
            Some(h) => u32::from_str_radix(h, 16).ok()?,
            None => num.parse().ok()?,
        };
        return Some(Some(
            char::from_u32(n).unwrap_or(char::REPLACEMENT_CHARACTER),
        ));
    }
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{A0}',
        "shy" => return Some(None),
        "euro" => '€',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "auml" => 'ä',
        "ouml" => 'ö',
        "uuml" => 'ü',
        "Auml" => 'Ä',
        "Ouml" => 'Ö',
        "Uuml" => 'Ü',
        "szlig" => 'ß',
        "eacute" => 'é',
        "egrave" => 'è',
        "aacute" => 'á',
        "agrave" => 'à',
        "ccedil" => 'ç',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "laquo" => '«',
        "raquo" => '»',
        "bdquo" => '„',
        "ldquo" => '“',
        "rdquo" => '”',
        "sbquo" => '‚',
        "lsquo" => '‘',
        "rsquo" => '’',
        "bull" => '•',
        "middot" => '·',
        "deg" => '°',
        "sect" => '§',
        "para" => '¶',
        "times" => '×',
        "divide" => '÷',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        _ => return None,
    };
    Some(Some(c))
}

/// Zeichensatz aus `<meta charset=…>` bzw. `content="…; charset=…"` in den
/// ersten 2 KB.
pub fn meta_charset(head: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(head.get(..2048).unwrap_or(head)).to_ascii_lowercase();
    let at = head.find("charset=")? + "charset=".len();
    let label: String = head
        .get(at..)?
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        .collect();
    (!label.is_empty()).then_some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_scripts_and_entities() {
        let html = r#"<!DOCTYPE html><html><head><title>T</title><style>p{color:red}</style></head>
<body><p>Hallo&nbsp;Anna,</p><p>die Rechnung &uuml;ber 84&euro; liegt bei.<br>Gru&szlig;</p>
<script>alert("x")</script><!-- <p>versteckt</p> -->
<ul><li>eins</li><li>zwei &amp; drei</li></ul><a href="https://example.org/" title="a > b">Link</a>
<table><tr><td>A</td><td>B</td></tr></table><p>1 &lt; 2 &unknown; &#x41;&#66;</p>
<pre>  so
  bleibt</pre></body></html>"#;
        let t = to_text(html);
        assert_eq!(
            t,
            "Hallo\u{A0}Anna,\n\ndie Rechnung über 84€ liegt bei.\nGruß\n\n- eins\n- zwei & drei\nLink\n\nA B\n\n1 < 2 &unknown; AB\n\nso\nbleibt"
        );
        assert!(!t.contains("alert") && !t.contains("versteckt") && !t.contains("color"));
    }

    #[test]
    fn broken_html_is_safe() {
        assert_eq!(to_text("a < b und <b"), "a < b und");
        assert_eq!(to_text("<p attr=\"never closed"), "");
        assert_eq!(
            to_text("&#xFFFFFFFF; &#9999999999;"),
            "\u{FFFD} &#9999999999;"
        );
        assert_eq!(to_text("<script>nie zu"), "");
        // Selbstschließend oder ohne Ende: Text danach bleibt.
        assert_eq!(
            to_text("<svg width=\"16\"/>Rechnung <object>anbei"),
            "Rechnung anbei"
        );
        // Kommentar-Anfang im Skript, Apostroph ohne Anführung.
        assert_eq!(
            to_text("<script>document.write(\"<!--\")</script><p>Rechnung anbei</p>"),
            "Rechnung anbei"
        );
        assert_eq!(to_text("<font title=it's>Hallo</font> Welt"), "Hallo Welt");
        assert_eq!(to_text("<STYLE>p{}</Style>Text"), "Text");
    }

    #[test]
    fn charset_from_meta() {
        assert_eq!(
            meta_charset(
                br#"<meta http-equiv="Content-Type" content="text/html; charset=windows-1252">"#
            )
            .as_deref(),
            Some("windows-1252")
        );
        assert_eq!(
            meta_charset(b"<meta charset='UTF-8'>").as_deref(),
            Some("utf-8")
        );
        assert_eq!(meta_charset(b"<p>nichts</p>"), None);
    }
}
