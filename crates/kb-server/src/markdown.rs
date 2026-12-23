//! Markdown zu HTML für Notizen, mit Erlaubnisliste statt Bereinigung.
//!
//! `pulldown-cmark` zerlegt den Text in Bausteine; nur bekannte Bausteine
//! werden zu HTML. Rohes HTML aus der Notiz wird nie übernommen, sondern als
//! Text gezeigt. Links nur mit `http`, `https`, `mailto` oder relativ;
//! Bilder werden zu Links (nichts wird automatisch geladen). Ohne Stil-,
//! Klassen- und ID-Attribute: Tabellen-Ausrichtung und Code-Sprache fallen
//! weg. Wiki-Links sind aus (RUSTSEC-2026-0433).

use pulldown_cmark::{CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};

/// Längste Notiz in Zeichen.
pub const MAX_NOTE: usize = 200_000;

/// Erlaubte Ziel-Adresse für Links: keine Steuer- oder Leerzeichen; mit
/// Schema nur `http`, `https`, `mailto`.
pub fn safe_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let scheme_end = url.find(':');
    let path_start = url.find(['/', '?', '#']);
    match (scheme_end, path_start) {
        // Doppelpunkt vor dem ersten `/?#`: Schema.
        (Some(s), p) if p.is_none_or(|p| s < p) => {
            let scheme = url.get(..s).unwrap_or_default().to_ascii_lowercase();
            matches!(scheme.as_str(), "http" | "https" | "mailto")
        }
        _ => true,
    }
}

/// Was aus einem geöffneten Link oder Bild geworden ist.
enum Open {
    Link,
    Dropped,
}

/// Rendert Markdown als HTML (ohne umschließendes Element).
pub fn render(src: &str) -> String {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut open: Vec<Open> = Vec::new();
    let events = Parser::new_ext(src, opts).filter_map(|ev| match ev {
        Event::Html(h) | Event::InlineHtml(h) => Some(Event::Text(h)),
        Event::TaskListMarker(done) => Some(Event::Text(CowStr::Borrowed(if done {
            "☑ "
        } else {
            "☐ "
        }))),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            if safe_url(&dest_url) {
                open.push(Open::Link);
                // Art bleibt: E-Mail-Autolinks bekommen so ihr `mailto:`.
                Some(Event::Start(Tag::Link {
                    link_type,
                    dest_url,
                    title,
                    id,
                }))
            } else {
                open.push(Open::Dropped);
                None
            }
        }
        Event::Start(Tag::Image {
            dest_url, title, ..
        }) => {
            if safe_url(&dest_url) {
                open.push(Open::Link);
                Some(Event::Start(Tag::Link {
                    link_type: LinkType::Inline,
                    dest_url,
                    title,
                    id: CowStr::Borrowed(""),
                }))
            } else {
                open.push(Open::Dropped);
                None
            }
        }
        Event::End(TagEnd::Link | TagEnd::Image) => match open.pop() {
            Some(Open::Link) => Some(Event::End(TagEnd::Link)),
            _ => None,
        },
        Event::Start(Tag::Table(cols)) => Some(Event::Start(Tag::Table(vec![
            pulldown_cmark::Alignment::None;
            cols.len()
        ]))),
        Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => Some(Event::Start(
            Tag::CodeBlock(CodeBlockKind::Fenced(CowStr::Borrowed(""))),
        )),
        Event::Start(Tag::Heading { level, .. }) => Some(Event::Start(Tag::Heading {
            level,
            id: None,
            classes: Vec::new(),
            attrs: Vec::new(),
        })),
        // Nicht eingeschaltet; sicherheitshalber als Text.
        Event::InlineMath(t) | Event::DisplayMath(t) => Some(Event::Text(t)),
        Event::Start(
            Tag::FootnoteDefinition(_)
            | Tag::MetadataBlock(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript,
        ) => None,
        Event::End(
            TagEnd::FootnoteDefinition
            | TagEnd::MetadataBlock(_)
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Superscript
            | TagEnd::Subscript,
        ) => None,
        Event::FootnoteReference(t) => Some(Event::Text(t)),
        other => Some(other),
    });
    let mut out = String::with_capacity(src.len() + src.len() / 2);
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_html_is_text() {
        let h = render("Hallo <script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n");
        assert!(!h.contains("<script") && !h.contains("<img"), "{h}");
        assert!(h.contains("&lt;script&gt;"));
    }

    #[test]
    fn only_safe_links() {
        for bad in [
            "[x](javascript:alert(1))",
            "[x](JaVaScRiPt:alert(1))",
            "[x](<java\tscript:alert(1)>)",
            "[x](data:text/html,<b>)",
            "[x](vbscript:msgbox)",
            "<javascript:alert(1)>",
            "[x][r]\n\n[r]: javascript:alert(1)",
        ] {
            let h = render(bad);
            assert!(!h.contains("href"), "{bad} -> {h}");
            assert!(
                h.contains('x') || h.contains("javascript"),
                "Text bleibt: {h}"
            );
        }
        let h = render(
            "[a](https://example.org/?q=\"x\") [b](/eintrag/5) <mailto:a@b.de> <anna@firma.de>",
        );
        assert!(
            h.contains(r#"href="https://example.org/?q=%22x%22""#),
            "{h}"
        );
        assert!(h.contains(r#"href="/eintrag/5""#));
        assert!(h.contains(r#"href="mailto:a@b.de""#));
        assert!(h.contains(r#"href="mailto:anna@firma.de""#), "{h}");
    }

    #[test]
    fn images_become_links_and_attrs_are_dropped() {
        let h = render(
            "![Bild](https://example.org/a.png)\n\n| a | b |\n|:--|--:|\n| 1 | 2 |\n\n```js\nx\n```\n\n# T {#id .cls}\n\n- [x] fertig\n",
        );
        assert!(!h.contains("<img"), "{h}");
        assert!(
            h.contains(r#"<a href="https://example.org/a.png">Bild</a>"#),
            "{h}"
        );
        assert!(
            !h.contains("style") && !h.contains("class") && !h.contains("id="),
            "{h}"
        );
        assert!(h.contains("<table>") && h.contains("☑ fertig"));
    }

    #[test]
    fn urls() {
        assert!(safe_url("https://x.de/a:b"));
        assert!(safe_url("/a:b"));
        assert!(safe_url("#oben"));
        assert!(safe_url("seite?x=a:b"));
        assert!(!safe_url("javascript:x"));
        assert!(!safe_url(" javascript:x"));
        assert!(!safe_url("ftp://x"));
        assert!(!safe_url(""));
    }
}
