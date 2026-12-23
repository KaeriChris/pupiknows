//! Fuzz-Tests für alles, was fremde Eingaben liest.
//!
//! Zwei Teile:
//! - Hilfsprozess: veränderte PDF-, JSON-, Text-, Bild- und Outlook-Dateien
//!   laufen durch den abgeschotteten Hilfsprozess. Erlaubt ist nur „gelesen“
//!   oder „nicht lesbar“; ein Hänger (Zeitlimit) oder eine zu große Ausgabe
//!   ist ein Fehler.
//! - Hauptprozess: Erkennung des Dateityps, Anhang-Decoder und die
//!   Formularparser dürfen bei keiner Eingabe in Panik geraten.
//!
//! Fester Startwert, damit ein Fehler reproduzierbar ist. Mehr Durchläufe:
//! `KB_FUZZ_ITERS=5000 cargo test -p kb-server fuzz`.

use crate::extract::{ExtractError, ImageShape, Kind, Preview};

/// Kleiner Zufallsgenerator (xorshift64*), nur für Tests.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            usize::try_from(self.next() % n as u64).unwrap_or(0)
        }
    }
}

const INTERESTING: [u32; 8] = [
    0,
    1,
    0x7F,
    0xFF,
    0x7FFF_FFFF,
    0x8000_0000,
    0xFFFF_FFFE,
    0xFFFF_FFFF,
];

/// Verändert `input` mit ein bis acht zufälligen Eingriffen.
fn mutate(rng: &mut Rng, input: &[u8]) -> Vec<u8> {
    let mut v = input.to_vec();
    for _ in 0..=rng.below(8) {
        if v.is_empty() {
            v.push(0);
        }
        let at = rng.below(v.len());
        match rng.below(6) {
            0 => {
                if let Some(b) = v.get_mut(at) {
                    *b ^= 1 << rng.below(8);
                }
            }
            1 => {
                if let Some(b) = v.get_mut(at) {
                    *b = u8::try_from(rng.below(256)).unwrap_or(0);
                }
            }
            2 => {
                let val = INTERESTING[rng.below(INTERESTING.len())].to_le_bytes();
                for (i, b) in val.iter().enumerate() {
                    if let Some(slot) = v.get_mut(at + i) {
                        *slot = *b;
                    }
                }
            }
            3 => v.truncate(at),
            4 => {
                let len = rng.below(64).min(v.len() - at);
                let chunk = v.get(at..at + len).unwrap_or_default().to_vec();
                let to = rng.below(v.len());
                v.splice(to..to, chunk);
            }
            _ => {
                let len = rng.below(64).min(v.len() - at);
                v.drain(at..at + len);
            }
        }
    }
    v
}

fn iterations(default: usize) -> usize {
    std::env::var("KB_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Zufällige Zeichenketten aus Zeichen, die Parser gern stolpern lassen.
fn text(rng: &mut Rng) -> String {
    const PARTS: [&str; 16] = [
        "s:",
        "f:",
        "1",
        "-",
        "0",
        "9999999999999999999999",
        "2026-02-29",
        ".",
        ":",
        " ",
        "\u{202E}",
        "\u{200B}",
        "\0",
        "ä",
        "\u{2028}",
        "/",
    ];
    (0..rng.below(12))
        .map(|_| PARTS[rng.below(PARTS.len())])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::tests::{RED_PIXEL, extractor};

    #[tokio::test]
    async fn fuzz_helper_process() {
        let x = extractor();
        let msg = crate::texts::tests::minimal_msg();
        let with_parts = crate::parts::tests::mail(&[("a.txt", b"Hallo".to_vec())]);
        let pdf = include_bytes!("../demo/rechnung-strom.pdf").to_vec();
        let json = include_bytes!("../demo/pflanzplan.json").to_vec();
        let txt = include_bytes!("../demo/einkaufsliste.txt").to_vec();
        let png = include_bytes!("../demo/garten.png").to_vec();
        let mut rng = Rng::new(0x4B42_4655_5A5A);
        for i in 0..iterations(24) {
            let target = i % 7;
            let seed = match target {
                0 => &pdf,
                1 => &json,
                2 => &txt,
                3 | 4 => &msg,
                5 => &with_parts,
                _ => &png,
            };
            let input = mutate(&mut rng, seed);
            let res = match target {
                0 => x.extract(Kind::Pdf, input).await.map(drop),
                1 => x.extract(Kind::Json, input).await.map(drop),
                2 => x.extract(Kind::Text, input).await.map(drop),
                3 => x.extract(Kind::Msg, input).await.map(drop),
                4 | 5 => x.msg_parts(input).await.map(drop),
                _ if i % 2 == 0 => x
                    .reencode_image(ImageShape::Preview(Preview::Thumb), input)
                    .await
                    .map(drop),
                _ => x
                    .reencode_image(ImageShape::Avatar(None), [RED_PIXEL, &input].concat())
                    .await
                    .map(drop),
            };
            assert!(
                matches!(res, Ok(()) | Err(ExtractError::Failed(_))),
                "Durchlauf {i}, Ziel {target}: {res:?}"
            );
        }
    }

    #[test]
    fn fuzz_sniff_and_decoder() {
        let mut rng = Rng::new(0x0053_4E49_4646);
        let good = {
            let mut v = b"KBA1".to_vec();
            v.extend(5u32.to_le_bytes());
            v.extend(b"a.txt");
            v.extend(3u64.to_le_bytes());
            v.extend(b"abc");
            v.extend(u32::MAX.to_le_bytes());
            v.extend(0u32.to_le_bytes());
            v
        };
        assert!(crate::extract::decode_parts(&good).is_some());
        for _ in 0..iterations(400) * 10 {
            let input = mutate(&mut rng, &good);
            if let Some(p) = crate::extract::decode_parts(&input) {
                assert!(p.files.len() <= 64);
                assert!(p.files.iter().all(|f| f.name.len() <= 1024));
            }
            let _ = crate::entries::sniff(&input);
        }
    }

    const ALLOWED: [&str; 25] = [
        "p",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "a",
        "em",
        "strong",
        "del",
        "code",
        "pre",
        "blockquote",
        "ul",
        "ol",
        "li",
        "hr",
        "br",
        "table",
        "thead",
        "tbody",
        "tr",
        "th",
        "td",
    ];

    #[test]
    fn fuzz_markdown() {
        let seed = b"# T\n\n- [x] a\n- b [l](https://x.de) ![i](/b.png)\n\n| a | b |\n|:-|-:|\n| <b>1</b> | `2` |\n\n```js\n<script>\n```\n\n> zit\n\n[r]: javascript:alert(1)\n[x][r] <https://y.de>\n";
        let mut rng = Rng::new(0x004D_4152_4B44);
        for _ in 0..iterations(400) * 5 {
            let input = mutate(&mut rng, seed);
            let html = crate::markdown::render(&String::from_utf8_lossy(&input));
            // Jedes Tag: nur erlaubte Namen, als Attribut höchstens href/title
            // mit erlaubter Adresse.
            for tag in html.split('<').skip(1) {
                let tag = tag.split('>').next().unwrap_or_default();
                let name = tag
                    .trim_start_matches('/')
                    .split([' ', '/'])
                    .next()
                    .unwrap_or_default();
                assert!(ALLOWED.contains(&name), "Tag {name}: {html}");
                for attr in tag
                    .split(' ')
                    .skip(1)
                    .filter(|a| !a.is_empty() && *a != "/")
                {
                    let (key, value) = attr.split_once('=').unwrap_or((attr, ""));
                    assert!(matches!(key, "href" | "title"), "{attr}: {html}");
                    if key == "href" {
                        let url = value.trim_matches('"');
                        assert!(crate::markdown::safe_url(url) || url.is_empty(), "{url}");
                    }
                }
            }
        }
    }

    #[test]
    fn fuzz_form_fields() {
        let mut rng = Rng::new(0x464F_524D);
        for _ in 0..iterations(400) * 10 {
            let s = text(&mut rng);
            let _ = crate::ablage::parse_target(&s);
            let _ = crate::folders::parse_date(&s);
            let _ = crate::folders::normalize_name(&s);
            let _ = crate::spaces::normalize_name(&s);
            let _ = crate::users::normalize_username(&s);
            let _ = crate::users::normalize_display_name(&s);
            let _ = crate::entries::normalize_sender(&s);
            let _ = crate::entries::normalize_note(&s);
            if let Some(t) = crate::entries::normalize_title(&s) {
                assert!(!t.chars().any(crate::text::is_hidden));
            }
            if let Some(f) = crate::entries::normalize_file_name(&s) {
                assert!(!f.contains('/') && !f.chars().any(char::is_control));
            }
            if let Some(t) = crate::tags::normalize(&s) {
                assert!(!t.is_empty() && t.chars().count() <= crate::tags::MAX_TAG);
                assert!(!t.contains(',') && !t.chars().any(crate::text::is_hidden));
                assert_eq!(crate::tags::normalize(&t).as_deref(), Some(t.as_str()));
            }
            if let Some(list) = crate::tags::parse_list(&s) {
                assert!(list.len() <= crate::tags::MAX_PER_ENTRY);
            }
            for kind in ["any", "all", "exact", "regex"] {
                let raw = crate::rules::Raw {
                    name: "x",
                    match_kind: kind,
                    pattern: &s,
                    add_tags: "x",
                    ..crate::rules::Raw::default()
                };
                if let Ok(d) = crate::rules::Draft::check(&raw) {
                    let _ = d.explain(
                        &crate::rules::Input {
                            text: Some(&s),
                            file_name: Some(&s),
                            sender: Some(&s),
                            ..crate::rules::Input::default()
                        },
                        false,
                    );
                }
            }
            let _ = crate::rules::mail_sender(&s);
            let u = crate::tags::url(&s);
            assert!(
                u.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b))
            );
        }
    }
}
