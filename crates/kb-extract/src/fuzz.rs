//! Fuzz-Tests für die eigenen Leser im Prozess.
//!
//! Zufällig veränderte Varianten gültiger Dateien (fester Startwert, damit ein
//! Fehler reproduzierbar ist). Die eigenen Leser dürfen dabei nie in Panik
//! geraten und müssen ihre Grenzen einhalten. Fremde Parser (PDF, Bilder)
//! prüft der Hauptprozess über den abgeschotteten Hilfsprozess, weil dort ein
//! Absturz erwartet und aufgefangen wird.
//!
//! Mehr Durchläufe: `KB_FUZZ_ITERS=100000 cargo test -p kb-extract fuzz`.

use std::panic::{AssertUnwindSafe, catch_unwind};

/// Kleiner, schneller Zufallsgenerator (xorshift64*), nur für Tests.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            usize::try_from(self.next() % n as u64).unwrap_or(0)
        }
    }
}

/// Werte, die Längen- und Grenzprüfungen gern übersehen.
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
pub fn mutate(rng: &mut Rng, input: &[u8]) -> Vec<u8> {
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

/// Durchläufe je Ziel (Standard klein genug für jeden Testlauf).
pub fn iterations() -> usize {
    std::env::var("KB_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
}

/// Lässt `target` auf Varianten der Startdateien laufen. Panik ist ein Fehler.
fn run(name: &str, seeds: &[Vec<u8>], target: impl Fn(&[u8]) -> Result<Vec<u8>, String>) {
    let mut rng = Rng::new(0x4B42_5F46_555A_5A00 ^ name.len() as u64);
    for i in 0..iterations() {
        let seed = &seeds[i % seeds.len()];
        let input = mutate(&mut rng, seed);
        let res = catch_unwind(AssertUnwindSafe(|| target(&input)));
        match res {
            Ok(Ok(out)) => assert!(
                out.len() <= 80 * 1024 * 1024,
                "{name}: Ausgabe zu groß bei Durchlauf {i}"
            ),
            Ok(Err(_)) => {}
            Err(_) => panic!(
                "{name}: Panik bei Durchlauf {i} (Eingabe {} Byte)",
                input.len()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{html, msg, rtf, text};

    #[test]
    fn fuzz_text_and_json() {
        let seeds = vec![
            b"Hallo Welt\n\xEF\xBB\xBF\xff".to_vec(),
            br#"{"a":[1,2,{"b":null}],"c":"\u00e4","d":12345678901234567890}"#.to_vec(),
        ];
        run("text", &seeds, text::plain);
        run("json", &seeds, text::json);
    }

    #[test]
    fn fuzz_msg() {
        let seeds = vec![
            msg::tests::simple(),
            msg::tests::with_parts(&[("a.pdf", Some(b"%PDF-1.4")), ("b", None)]),
        ];
        run("msg", &seeds, msg::read);
        run("msg-parts", &seeds, msg::parts);
    }

    #[test]
    fn fuzz_html_and_rtf() {
        let html = vec![
            br#"<html><head><title>x</title></head><body><p a="1>2">Hallo &amp; &#x41; <b>fett</b><br><!-- c --><pre> x</pre><script>s</script></body></html>"#.to_vec(),
        ];
        run("html", &html, |b| {
            Ok(html::to_text(&String::from_utf8_lossy(b)).into_bytes())
        });
        let rtf_raw = br"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0 A;}}{\*\htmltag <p>}\uc1\u246?K\'f6ln\par\tab{\pict 00}\{\}}".to_vec();
        let packed = vec![rtf::tests::mela(&rtf_raw)];
        run("rtf", &packed, |b| {
            let raw = rtf::decompress(b)?;
            assert!(raw.len() <= rtf::MAX_RAW);
            rtf::to_text(&raw).map(String::into_bytes)
        });
        run("rtf-text", &[rtf_raw], |b| {
            rtf::to_text(b).map(String::into_bytes)
        });
    }

    #[test]
    fn mutator_changes_input() {
        let mut rng = Rng::new(1);
        let seed = vec![7u8; 100];
        assert!((0..20).any(|_| mutate(&mut rng, &seed) != seed));
        assert!(mutate(&mut rng, &[]).len() < 200);
    }
}
