//! RTF aus Outlook-Nachrichten: entpacken (MS-OXRTFCP) und als Klartext.
//!
//! Nur für Mails ohne Klartext und ohne HTML. Der RTF-Leser kennt nur, was für
//! Text nötig ist: Gruppen, Steuerwörter, `\'hh`, `\uN`. Ziele wie Schrift-
//! und Farbtabellen, Bilder, Objekte und die in HTML-Mails eingebetteten
//! HTML-Tags (`\*\htmltag`) werden übersprungen.

use encoding_rs::Encoding;

/// Höchstgröße des entpackten RTF.
pub const MAX_RAW: usize = 32 * 1024 * 1024;
/// Tiefste Verschachtelung, die noch verfolgt wird.
const MAX_DEPTH: usize = 512;

const LZFU: u32 = 0x7546_5A4C;
const MELA: u32 = 0x414C_454D;

/// Vorbelegtes Wörterbuch (MS-OXRTFCP 2.1.3.1.1), 207 Byte.
const PREBUF: &[u8] = b"{\\rtf1\\ansi\\mac\\deff0\\deftab720{\\fonttbl;}{\\f0\\fnil \\froman \\fswiss \\fmodern \\fscript \\fdecor MS Sans SerifSymbolArialTimes New RomanCourier{\\colortbl\\red0\\green0\\blue0\r\n\\par \\pard\\plain\\f0\\fs20\\b\\i\\u\\tab\\tx";

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Entpackt `PidTagRtfCompressed`.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, String> {
    let bad = || "RTF kaputt".to_string();
    let comp_size = u32_at(input, 0).ok_or_else(bad)? as usize;
    let raw_size = (u32_at(input, 4).ok_or_else(bad)? as usize).min(MAX_RAW);
    let kind = u32_at(input, 8).ok_or_else(bad)?;
    // COMPSIZE zählt ab Byte 4; mehr als vorhanden ist kaputt, weniger reicht.
    let end = comp_size.checked_add(4).ok_or_else(bad)?.min(input.len());
    let data = input.get(16..end).ok_or_else(bad)?;
    match kind {
        MELA => Ok(data
            .get(..raw_size.min(data.len()))
            .unwrap_or(data)
            .to_vec()),
        LZFU => Ok(lzfu(data, raw_size)),
        _ => Err("RTF: unbekannte Kompression".into()),
    }
}

/// Ringpuffer von 4096 Byte für LZFu.
struct Dict {
    buf: Vec<u8>,
    write: usize,
}

impl Dict {
    fn new() -> Self {
        let mut buf = PREBUF.to_vec();
        buf.resize(4096, 0);
        Self {
            buf,
            write: PREBUF.len(),
        }
    }

    fn push(&mut self, b: u8) {
        if let Some(slot) = self.buf.get_mut(self.write) {
            *slot = b;
        }
        self.write = (self.write + 1) % 4096;
    }

    fn at(&self, pos: usize) -> u8 {
        self.buf.get(pos % 4096).copied().unwrap_or(0)
    }
}

fn lzfu(data: &[u8], raw_size: usize) -> Vec<u8> {
    let mut dict = Dict::new();
    let mut out = Vec::with_capacity(raw_size.min(1 << 20));
    let mut bytes = data.iter().copied();
    'outer: while let Some(control) = bytes.next() {
        for bit in 0..8 {
            if out.len() >= raw_size {
                break 'outer;
            }
            if control & (1 << bit) == 0 {
                let Some(b) = bytes.next() else { break 'outer };
                out.push(b);
                dict.push(b);
            } else {
                let (Some(hi), Some(lo)) = (bytes.next(), bytes.next()) else {
                    break 'outer;
                };
                let word = u16::from_be_bytes([hi, lo]);
                let offset = usize::from(word >> 4);
                if offset == dict.write {
                    break 'outer; // Ende-Markierung
                }
                let len = usize::from(word & 0xF) + 2;
                for i in 0..len {
                    let b = dict.at(offset + i);
                    out.push(b);
                    dict.push(b);
                }
            }
        }
    }
    out.truncate(raw_size);
    out
}

/// Ziele, deren Inhalt kein Text ist.
const SKIP: [&str; 24] = [
    "fonttbl",
    "colortbl",
    "stylesheet",
    "info",
    "pict",
    "object",
    "header",
    "footer",
    "headerl",
    "headerr",
    "footerl",
    "footerr",
    "fldinst",
    "themedata",
    "colorschememapping",
    "datastore",
    "latentstyles",
    "listtable",
    "listoverridetable",
    "rsidtbl",
    "generator",
    "xmlnstbl",
    "filetbl",
    "revtbl",
];

#[derive(Clone, Copy)]
struct Group {
    /// Ziel ohne Text (Tabellen, Bilder, unbekannte `\*`-Ziele).
    skip: bool,
    /// `\htmlrtf`: nur für die RTF-Darstellung, nicht Teil des HTML.
    htmlrtf: bool,
    uc: u32,
}

impl Group {
    fn quiet(self) -> bool {
        self.skip || self.htmlrtf
    }
}

/// Klartext aus RTF.
pub fn to_text(rtf: &[u8]) -> Result<String, String> {
    if !rtf.starts_with(b"{\\rtf") {
        return Err("kein RTF".into());
    }
    let mut enc: &'static Encoding = encoding_rs::WINDOWS_1252;
    let mut out = String::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut stack: Vec<Group> = Vec::new();
    let mut overflow = 0usize;
    let mut cur = Group {
        skip: false,
        htmlrtf: false,
        uc: 1,
    };
    // `\fromhtml1`: das RTF trägt eine HTML-Mail (MS-OXRTFEX); dann wird
    // erst das HTML zusammengesetzt und danach als Text gelesen.
    let mut fromhtml = false;
    // Nach \uN so viele Ersatzzeichen überspringen.
    let mut skip_chars = 0u32;
    let mut i = 0;
    let flush = |pending: &mut Vec<u8>, out: &mut String, enc: &'static Encoding| {
        if !pending.is_empty() {
            out.push_str(&enc.decode_without_bom_handling(pending).0);
            pending.clear();
        }
    };
    while let Some(&b) = rtf.get(i) {
        i += 1;
        match b {
            b'{' => {
                flush(&mut pending, &mut out, enc);
                skip_chars = 0;
                if stack.len() < MAX_DEPTH {
                    stack.push(cur);
                } else {
                    overflow += 1;
                }
            }
            b'}' => {
                flush(&mut pending, &mut out, enc);
                skip_chars = 0;
                if overflow > 0 {
                    overflow -= 1;
                } else if let Some(g) = stack.pop() {
                    cur = g;
                }
            }
            b'\\' => {
                let Some(&next) = rtf.get(i) else { break };
                if next == b'\'' {
                    let hex = rtf
                        .get(i + 1..i + 3)
                        .and_then(|h| std::str::from_utf8(h).ok());
                    i += 3;
                    if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                        if skip_chars > 0 {
                            skip_chars -= 1;
                        } else if !cur.quiet() {
                            pending.push(v);
                        }
                    }
                    continue;
                }
                flush(&mut pending, &mut out, enc);
                if !next.is_ascii_alphabetic() {
                    i += 1;
                    match next {
                        b'*' => cur.skip = true,
                        b'~' if !cur.quiet() => out.push('\u{A0}'),
                        b'_' if !cur.quiet() => out.push('-'),
                        b'\\' | b'{' | b'}' if !cur.quiet() => out.push(char::from(next)),
                        b'\n' | b'\r' if !cur.quiet() => out.push('\n'),
                        _ => {}
                    }
                    continue;
                }
                let start = i;
                while rtf.get(i).is_some_and(u8::is_ascii_alphabetic) && i - start < 32 {
                    i += 1;
                }
                let word =
                    std::str::from_utf8(rtf.get(start..i).unwrap_or_default()).unwrap_or_default();
                let num_start = i;
                if rtf.get(i) == Some(&b'-') {
                    i += 1;
                }
                while rtf.get(i).is_some_and(u8::is_ascii_digit) && i - num_start < 11 {
                    i += 1;
                }
                let num: Option<i64> =
                    std::str::from_utf8(rtf.get(num_start..i).unwrap_or_default())
                        .ok()
                        .and_then(|n| n.parse().ok());
                if rtf.get(i) == Some(&b' ') {
                    i += 1;
                }
                if word == "bin" {
                    // Binärdaten: N Byte ungelesen überspringen.
                    let n = num.and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
                    i = i.saturating_add(n).min(rtf.len());
                    continue;
                }
                if word == "fromhtml" {
                    fromhtml = true;
                }
                if fromhtml && word == "htmltag" {
                    // Teil des HTML, trotz `\*`.
                    cur.skip = false;
                    continue;
                }
                word_effect(word, num, &mut cur, &mut out, &mut enc, &mut skip_chars);
            }
            b'\r' | b'\n' => {}
            _ => {
                if skip_chars > 0 {
                    skip_chars -= 1;
                } else if !cur.quiet() {
                    pending.push(b);
                }
            }
        }
    }
    flush(&mut pending, &mut out, enc);
    if fromhtml {
        return Ok(crate::html::to_text(&out));
    }
    Ok(out)
}

fn word_effect(
    word: &str,
    num: Option<i64>,
    cur: &mut Group,
    out: &mut String,
    enc: &mut &'static Encoding,
    skip_chars: &mut u32,
) {
    if SKIP.contains(&word) {
        cur.skip = true;
        return;
    }
    match word {
        "htmlrtf" => cur.htmlrtf = num != Some(0),
        "ansicpg" => {
            if let Some(e) = num.and_then(codepage) {
                *enc = e;
            }
        }
        "uc" => cur.uc = num.and_then(|n| u32::try_from(n).ok()).unwrap_or(1).min(8),
        "u" if !cur.quiet() => {
            if let Some(n) = num {
                let n = if n < 0 { n + 65_536 } else { n };
                let c = u32::try_from(n)
                    .ok()
                    .and_then(char::from_u32)
                    .unwrap_or(char::REPLACEMENT_CHARACTER);
                out.push(c);
                *skip_chars = cur.uc;
            }
        }
        _ if cur.quiet() => {}
        "par" | "line" | "row" | "sect" | "page" => out.push('\n'),
        "tab" => out.push('\t'),
        "cell" => out.push(' '),
        "emdash" => out.push('—'),
        "endash" => out.push('–'),
        "bullet" => out.push('•'),
        "lquote" => out.push('‘'),
        "rquote" => out.push('’'),
        "ldblquote" => out.push('“'),
        "rdblquote" => out.push('”'),
        _ => {}
    }
}

/// Windows-Codepage → Zeichensatz (nur was in Mails vorkommt).
pub fn codepage(cp: i64) -> Option<&'static Encoding> {
    let label = match cp {
        65001 => "utf-8",
        1250..=1258 | 874 => return Encoding::for_label(format!("windows-{cp}").as_bytes()),
        28591 => "iso-8859-1",
        28592 => "iso-8859-2",
        28595 => "iso-8859-5",
        28597 => "iso-8859-7",
        28605 => "iso-8859-15",
        20866 => "koi8-r",
        21866 => "koi8-u",
        932 => "shift_jis",
        936 => "gbk",
        949 => "euc-kr",
        950 => "big5",
        50220 => "iso-2022-jp",
        51932 => "euc-jp",
        20127 => "us-ascii",
        _ => return None,
    };
    Encoding::for_label(label.as_bytes())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn prebuf_has_spec_length() {
        assert_eq!(PREBUF.len(), 207);
    }

    /// Beispiel aus MS-OXRTFCP 3.1.1.
    #[test]
    fn spec_example_decompresses() {
        let input: [u8; 50] = [
            0x2d, 0x00, 0x00, 0x00, 0x2b, 0x00, 0x00, 0x00, 0x4c, 0x5a, 0x46, 0x75, 0xf1, 0xc5,
            0xc7, 0xa7, 0x03, 0x00, 0x0a, 0x00, 0x72, 0x63, 0x70, 0x67, 0x31, 0x32, 0x35, 0x42,
            0x32, 0x0a, 0xf3, 0x20, 0x68, 0x65, 0x6c, 0x09, 0x00, 0x20, 0x62, 0x77, 0x05, 0xb0,
            0x6c, 0x64, 0x7d, 0x0a, 0x80, 0x0f, 0xa0, 0x00,
        ];
        let raw = decompress(&input[..49]).unwrap();
        assert_eq!(raw, b"{\\rtf1\\ansi\\ansicpg1252\\pard hello world}\r\n");
        assert_eq!(to_text(&raw).unwrap(), "hello world");
    }

    /// Unkomprimiert verpackt (für Tests anderer Module).
    pub(crate) fn mela(rtf: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(u32::try_from(rtf.len() + 12).unwrap().to_le_bytes());
        v.extend(u32::try_from(rtf.len()).unwrap().to_le_bytes());
        v.extend(MELA.to_le_bytes());
        v.extend(0u32.to_le_bytes());
        v.extend(rtf);
        v
    }

    #[test]
    fn plain_rtf_with_unicode_and_binary() {
        let rtf = br"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0 Arial;}}{\colortbl;\red0\green0\blue0;}
Gr\'fc\'dfe aus K\u246?ln\par{\pict\wmetafile8\bin4 }}{x}\uc2\u8364 XX Euro\tab Ende\par {\*\unbekannt geheim}\{x\}}";
        let raw = decompress(&mela(rtf)).unwrap();
        assert_eq!(to_text(&raw).unwrap(), "Grüße aus Köln\n€ Euro\tEnde\n{x}");
    }

    /// HTML-Mail im RTF (MS-OXRTFEX): `\htmltag` ist HTML, `\htmlrtf` nur Darstellung.
    #[test]
    fn encapsulated_html() {
        let rtf = br"{\rtf1\ansi\ansicpg1252\fromhtml1 \deff0{\fonttbl{\f0 Arial;}}
{\*\htmltag19 <html>}{\*\htmltag34 <head><style>p\{\}</style></head>}{\*\htmltag64 <p>}\htmlrtf {\htmlrtf0 Gr\'fc\'dfe aus K\u246?ln}\htmlrtf0
{\*\htmltag72 </p>}{\*\htmltag64 <ul><li>}\htmlrtf {\'b7\tab}\htmlrtf0 eins{\*\htmltag72 </li></ul>}\htmlrtf\par\htmlrtf0
{\*\htmltag84 &euro;} 5{\*\htmltag244 <!-- x -->}}";
        assert_eq!(to_text(rtf).unwrap(), "Grüße aus Köln\n\n- eins\n€ 5");
    }

    #[test]
    fn broken_input_is_safe() {
        assert!(decompress(b"kurz").is_err());
        assert!(to_text(b"kein rtf").is_err());
        // Tiefe Verschachtelung und offene Enden.
        let deep = [b"{\\rtf1 ".as_slice(), &[b'{'; 5000], b"x", &[b'}'; 10]].concat();
        assert_eq!(to_text(&deep).unwrap(), "x");
        assert_eq!(to_text(b"{\\rtf1 a\\'4").unwrap(), "a");
        assert_eq!(to_text(b"{\\rtf1 \\u99999999999 xb").unwrap(), "\u{FFFD}b");
        // Endlos-Rückverweis: höchstens RAWSIZE Byte.
        let mut v = vec![0u8; 16];
        v[0..4].copy_from_slice(&1000u32.to_le_bytes());
        v[4..8].copy_from_slice(&100u32.to_le_bytes());
        v[8..12].copy_from_slice(&LZFU.to_le_bytes());
        v.extend([0xFFu8; 1000]);
        assert!(decompress(&v).unwrap().len() <= 100);
    }
}
