//! Outlook-Nachrichten (.msg, MS-OXMSG): Kopf und Text.
//!
//! Eigener, schmaler Leser auf `cfb`: die Eigenschaften der Nachricht selbst
//! (Betreff, Absender, Empfänger, Sendezeit, Text) und die als Datei angehängten
//! Anhänge. Eingebettete Nachrichten und OLE-Objekte werden nur gezählt.
//! Jede gelesene Eigenschaft ist in der Länge begrenzt; was fehlt, wird
//! weggelassen statt geraten.

use std::io::{Cursor, Read};

use encoding_rs::Encoding;

use crate::text::{MAX_TEXT, finish};

/// Höchstlänge einer Kopf-Eigenschaft in Byte (UTF-16 zählt doppelt).
const MAX_FIELD: u64 = 64 * 1024;
/// Höchstlänge des Textes in Byte (UTF-16: doppelte Textlänge).
const MAX_BODY: u64 = 2 * MAX_TEXT as u64;
/// Höchstlänge des Eigenschafts-Streams (Kopf 32 Byte, je Eigenschaft 16 Byte).
const MAX_PROPS: u64 = 1024 * 1024;

/// CFB-Signatur.
const MAGIC: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

/// Eigenschaften (MS-OXPROPS), jeweils ohne Typ.
const SUBJECT: u16 = 0x0037;
const SENT_REPRESENTING_NAME: u16 = 0x0042;
const SENDER_NAME: u16 = 0x0C1A;
const SENDER_EMAIL: u16 = 0x0C1F;
const SENDER_SMTP: u16 = 0x5D01;
const DISPLAY_TO: u16 = 0x0E04;
const DISPLAY_CC: u16 = 0x0E03;
const BODY: u16 = 0x1000;
const BODY_HTML: u16 = 0x1013;
const RTF_COMPRESSED: u16 = 0x1009;
const INTERNET_CPID: u16 = 0x3FDE;
const MESSAGE_CODEPAGE: u16 = 0x3FFD;
const CLIENT_SUBMIT_TIME: u16 = 0x0039;
const MESSAGE_DELIVERY_TIME: u16 = 0x0E06;

/// Typen: Unicode (UTF-16LE), 8-Bit-Text, Zeitstempel (FILETIME).
const PT_UNICODE: u16 = 0x001F;
const PT_STRING8: u16 = 0x001E;
const PT_SYSTIME: u16 = 0x0040;
const PT_LONG: u16 = 0x0003;
const PT_BINARY: u16 = 0x0102;

/// Kopf und Text einer .msg-Datei als Klartext.
pub fn read(input: &[u8]) -> Result<Vec<u8>, String> {
    if !input.starts_with(MAGIC) {
        return Err("keine Outlook-Nachricht".into());
    }
    let mut file =
        cfb::CompoundFile::open(Cursor::new(input)).map_err(|_| "Compound File kaputt")?;
    // Eine Nachricht hat immer einen Eigenschafts-Stream; das trennt .msg von
    // anderen Compound-Dateien (z. B. alten Word-Dateien).
    let props = stream(&mut file, "/__properties_version1.0", MAX_PROPS)
        .ok_or("keine Outlook-Nachricht")?;
    let ansi = ansi_encoding(&props);
    let mut text = |id: u16, max: u64| string(&mut file, "", id, max, ansi);

    let subject = text(SUBJECT, MAX_FIELD);
    let name = text(SENDER_NAME, MAX_FIELD).or_else(|| text(SENT_REPRESENTING_NAME, MAX_FIELD));
    let mail = text(SENDER_SMTP, MAX_FIELD)
        .or_else(|| text(SENDER_EMAIL, MAX_FIELD))
        .filter(|m| m.contains('@'));
    let to = text(DISPLAY_TO, MAX_FIELD);
    let cc = text(DISPLAY_CC, MAX_FIELD);
    let body = text(BODY, MAX_BODY);
    // Ohne Klartext: HTML, sonst RTF.
    let body = match body {
        Some(b) => Some(b),
        None => html_body(&mut file, &props).or_else(|| rtf_body(&mut file)),
    };
    let sent = time(&props, CLIENT_SUBMIT_TIME).or_else(|| time(&props, MESSAGE_DELIVERY_TIME));

    let from = match (name, mail) {
        (Some(n), Some(m)) if n != m => Some(format!("{n} <{m}>")),
        (Some(n), _) => Some(n),
        (None, m) => m,
    };
    let mut out = String::new();
    for (label, value) in [
        ("Betreff", subject),
        ("Von", from),
        ("An", to),
        ("Cc", cc),
        ("Gesendet", sent),
    ] {
        if let Some(v) = value {
            // Kopfzeilen bleiben einzeilig.
            let v: String = v
                .chars()
                .map(|c| {
                    if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            out.push_str(label);
            out.push_str(": ");
            out.push_str(v.trim());
            out.push('\n');
        }
    }
    out.push('\n');
    match body {
        Some(b) => out.push_str(&b.replace("\r\n", "\n")),
        None => out.push_str("(Kein Klartext in der Nachricht.)\n"),
    }
    finish(&out)
}

/// Höchstgröße von HTML- und RTF-Text der Nachricht (Byte, gepackt).
const MAX_FORMATTED: u64 = 16 * 1024 * 1024;

/// Text aus `PidTagHtml`. Zeichensatz: Codepage der Nachricht, sonst
/// `<meta charset>`, sonst UTF-8 (wenn gültig) bzw. Windows-1252.
fn html_body(file: &mut cfb::CompoundFile<Cursor<&[u8]>>, props: &[u8]) -> Option<String> {
    let html = match stream(file, &sub(BODY_HTML, PT_BINARY), MAX_FORMATTED) {
        Some(raw) => {
            let enc = long(props, INTERNET_CPID)
                .and_then(|cp| crate::rtf::codepage(i64::from(cp)))
                .or_else(|| {
                    crate::html::meta_charset(&raw).and_then(|l| Encoding::for_label(l.as_bytes()))
                })
                .unwrap_or(if std::str::from_utf8(&raw).is_ok() {
                    encoding_rs::UTF_8
                } else {
                    encoding_rs::WINDOWS_1252
                });
            enc.decode_without_bom_handling(&raw).0.into_owned()
        }
        None => utf16le(&stream(file, &sub(BODY_HTML, PT_UNICODE), MAX_FORMATTED)?),
    };
    let text = crate::html::to_text(&html);
    (!text.trim().is_empty()).then_some(text)
}

/// Text aus `PidTagRtfCompressed`.
fn rtf_body(file: &mut cfb::CompoundFile<Cursor<&[u8]>>) -> Option<String> {
    let packed = stream(file, &sub(RTF_COMPRESSED, PT_BINARY), MAX_FORMATTED)?;
    let raw = crate::rtf::decompress(&packed).ok()?;
    let text = crate::rtf::to_text(&raw).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn sub(id: u16, ty: u16) -> String {
    format!("/__substg1.0_{id:04X}{ty:04X}")
}

/// Ganzzahl (PT_LONG) aus dem Eigenschafts-Stream der Nachricht.
fn long(props: &[u8], id: u16) -> Option<u32> {
    let tag = (u32::from(id) << 16) | u32::from(PT_LONG);
    let entry = props
        .get(32..)?
        .chunks_exact(16)
        .find(|e| e.get(0..4) == Some(tag.to_le_bytes().as_slice()))?;
    Some(u32::from_le_bytes(entry.get(8..12)?.try_into().ok()?))
}

/// Höchstzahl gelieferter Anhänge je Nachricht.
const MAX_PARTS: usize = 64;
/// Höchstgröße aller gelieferten Anhänge zusammen (einzeln ebenso).
pub const MAX_PARTS_BYTES: u64 = 64 * 1024 * 1024;
/// So viele Einträge der obersten Ebene werden höchstens angesehen.
const MAX_SCAN: usize = 4096;
/// Längster Dateiname eines Anhangs (Zeichen).
const MAX_NAME: usize = 200;

const ATTACH_PREFIX: &str = "__attach_version1.0_#";
const ATTACH_LONG_FILENAME: u16 = 0x3707;
const ATTACH_FILENAME: u16 = 0x3704;
const DISPLAY_NAME: u16 = 0x3001;
/// PidTagAttachDataBinary (Typ PtypBinary 0x0102).
const ATTACH_DATA: &str = "__substg1.0_37010102";

/// Kennung am Anfang der Ausgabe von [`parts`].
pub const PARTS_MAGIC: &[u8; 4] = b"KBA1";

/// Anhänge (Dateien) einer .msg-Datei, binär für den Hauptprozess:
/// `KBA1`, dann je Anhang `u32` Namenslänge, Name (UTF-8), `u64` Länge, Daten
/// (alles Little Endian), zum Schluss `u32::MAX` und `u32` Zahl der
/// ausgelassenen Anhänge (eingebettet, zu groß, zu viele).
pub fn parts(input: &[u8]) -> Result<Vec<u8>, String> {
    if !input.starts_with(MAGIC) {
        return Err("keine Outlook-Nachricht".into());
    }
    let mut file =
        cfb::CompoundFile::open(Cursor::new(input)).map_err(|_| "Compound File kaputt")?;
    let props = stream(&mut file, "/__properties_version1.0", MAX_PROPS)
        .ok_or("keine Outlook-Nachricht")?;
    let ansi = ansi_encoding(&props);
    let mut storages: Vec<String> = file
        .read_storage("/")
        .map_err(|_| "Compound File kaputt")?
        .take(MAX_SCAN)
        .filter(|e| e.is_storage() && e.name().starts_with(ATTACH_PREFIX))
        .map(|e| format!("/{}", e.name()))
        .collect();
    storages.sort();
    let mut out = PARTS_MAGIC.to_vec();
    let (mut taken, mut skipped, mut total) = (0usize, 0u32, 0u64);
    for (n, storage) in storages.iter().enumerate() {
        let data_path = format!("{storage}/{ATTACH_DATA}");
        let size = file
            .is_stream(&data_path)
            .then(|| file.entry(&data_path).ok())
            .flatten();
        let Some(size) = size.map(|e| e.len()) else {
            skipped += 1; // eingebettete Nachricht oder OLE-Objekt
            continue;
        };
        if taken >= MAX_PARTS || size > MAX_PARTS_BYTES - total {
            skipped += 1;
            continue;
        }
        let Some(data) = stream(&mut file, &data_path, size) else {
            skipped += 1;
            continue;
        };
        let name = [ATTACH_LONG_FILENAME, ATTACH_FILENAME, DISPLAY_NAME]
            .into_iter()
            .find_map(|id| string(&mut file, storage, id, MAX_FIELD, ansi))
            .map(|n| clean_name(&n))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Anhang {}", n + 1));
        total += data.len() as u64;
        taken += 1;
        out.extend_from_slice(&u32::try_from(name.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(&data);
    }
    out.extend_from_slice(&u32::MAX.to_le_bytes());
    out.extend_from_slice(&skipped.to_le_bytes());
    Ok(out)
}

/// Dateiname ohne Pfad, Steuer- und Formatzeichen, höchstens [`MAX_NAME`] Zeichen.
fn clean_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = base
        .chars()
        .filter(|c| !crate::text::is_hidden(*c))
        .take(MAX_NAME)
        .collect();
    let name = name.trim();
    if name.chars().all(|c| c == '.') {
        String::new()
    } else {
        name.to_owned()
    }
}

/// Liest einen Stream bis `max` Byte; zu lange Streams werden abgeschnitten.
fn stream(file: &mut cfb::CompoundFile<Cursor<&[u8]>>, path: &str, max: u64) -> Option<Vec<u8>> {
    if !file.is_stream(path) {
        return None;
    }
    let mut out = Vec::new();
    file.open_stream(path)
        .ok()?
        .take(max)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

/// Zeichensatz der 8-Bit-Texte: Codepage der Nachricht, sonst abgeleitet aus
/// der ihres HTML-Teils, sonst Windows-1252.
fn ansi_encoding(props: &[u8]) -> &'static Encoding {
    let page = |id| long(props, id).and_then(|cp| crate::rtf::codepage(i64::from(cp)));
    page(MESSAGE_CODEPAGE)
        .or_else(|| windows_page(long(props, INTERNET_CPID)?))
        .unwrap_or(encoding_rs::WINDOWS_1252)
}

/// Windows-Codepage der Sprache, für die eine Internet-Codepage steht: Der
/// HTML-Teil reist etwa als KOI8-R, die 8-Bit-Texte daneben sind Windows-1251.
/// UTF-8 verrät keine Sprache.
fn windows_page(internet: u32) -> Option<&'static Encoding> {
    let page = match internet {
        65001 => return None,
        28592 => 1250,
        20866 | 21866 | 28595 => 1251,
        20127 | 28591 | 28605 => 1252,
        28597 => 1253,
        50220 | 51932 => 932,
        other => other,
    };
    crate::rtf::codepage(i64::from(page))
}

/// Text-Eigenschaft der Nachricht (Unicode bevorzugt, sonst 8-Bit).
fn string(
    file: &mut cfb::CompoundFile<Cursor<&[u8]>>,
    storage: &str,
    id: u16,
    max: u64,
    ansi: &'static Encoding,
) -> Option<String> {
    let path = |ty: u16| format!("{storage}/__substg1.0_{id:04X}{ty:04X}");
    let text = if let Some(raw) = stream(file, &path(PT_UNICODE), max) {
        utf16le(&raw)
    } else {
        let raw = stream(file, &path(PT_STRING8), max)?;
        ansi.decode_without_bom_handling(&raw).0.into_owned()
    };
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn utf16le(raw: &[u8]) -> String {
    let units = raw
        .chunks_exact(2)
        .filter_map(|c| c.try_into().ok().map(u16::from_le_bytes));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Zeitstempel aus dem Eigenschafts-Stream der Nachricht (Kopf 32 Byte, dann
/// Einträge zu 16 Byte: Tag, Flags, Wert).
fn time(props: &[u8], id: u16) -> Option<String> {
    let tag = (u32::from(id) << 16) | u32::from(PT_SYSTIME);
    let entry = props
        .get(32..)?
        .chunks_exact(16)
        .find(|e| e.get(0..4) == Some(tag.to_le_bytes().as_slice()))?;
    filetime(u64::from_le_bytes(entry.get(8..16)?.try_into().ok()?))
}

/// FILETIME (100 ns seit 1601-01-01 UTC) als „JJJJ-MM-TT HH:MM UTC“.
fn filetime(ft: u64) -> Option<String> {
    const UNIX_EPOCH_SECS: u64 = 11_644_473_600;
    let secs = (ft / 10_000_000).checked_sub(UNIX_EPOCH_SECS)?;
    let days = i64::try_from(secs / 86_400).ok()?;
    let rem = secs % 86_400;
    let (y, m, d) = civil(days);
    // Vernünftiger Bereich; alles andere ist eher Müll als ein Datum.
    if !(1970..=9999).contains(&y) {
        return None;
    }
    Some(format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    ))
}

/// Tage seit 1970-01-01 → (Jahr, Monat, Tag) (Algorithmus von H. Hinnant).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;

    use super::*;

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// Baut eine kleine .msg-Datei (nur was der Leser braucht).
    pub(crate) fn sample(fields: &[(u16, u16, Vec<u8>)], time: Option<u64>) -> Vec<u8> {
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        let mut props = vec![0u8; 32];
        if let Some(ft) = time {
            props.extend_from_slice(
                &((u32::from(CLIENT_SUBMIT_TIME) << 16) | u32::from(PT_SYSTIME)).to_le_bytes(),
            );
            props.extend_from_slice(&6u32.to_le_bytes());
            props.extend_from_slice(&ft.to_le_bytes());
        }
        file.create_stream("/__properties_version1.0")
            .unwrap()
            .write_all(&props)
            .unwrap();
        for (id, ty, data) in fields {
            file.create_stream(format!("/__substg1.0_{id:04X}{ty:04X}"))
                .unwrap()
                .write_all(data)
                .unwrap();
        }
        file.flush().unwrap();
        file.into_inner().into_inner()
    }

    pub(crate) fn simple() -> Vec<u8> {
        sample(
            &[
                (SUBJECT, PT_UNICODE, utf16("Rechnung März")),
                (SENDER_NAME, PT_UNICODE, utf16("Stadtwerke")),
                (SENDER_SMTP, PT_UNICODE, utf16("info@stadtwerke.example")),
                (DISPLAY_TO, PT_STRING8, b"Anna M\xfcller\0".to_vec()),
                (
                    BODY,
                    PT_UNICODE,
                    utf16("Hallo Anna,\r\nanbei die Rechnung.\u{202E}\0"),
                ),
            ],
            // 2025-03-01 12:30 UTC
            Some((1_740_832_200 + 11_644_473_600) * 10_000_000),
        )
    }

    #[test]
    fn reads_header_and_body() {
        let out = String::from_utf8(read(&simple()).unwrap()).unwrap();
        assert_eq!(
            out,
            "Betreff: Rechnung März\nVon: Stadtwerke <info@stadtwerke.example>\n\
             An: Anna Müller\nGesendet: 2025-03-01 12:30 UTC\n\nHallo Anna,\nanbei die Rechnung. "
        );
    }

    /// Nachricht mit Codepages im Eigenschafts-Stream.
    fn with_pages(fields: &[(u16, u16, Vec<u8>)], pages: &[(u16, u32)]) -> Vec<u8> {
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        let mut props = vec![0u8; 32];
        for (id, cp) in pages {
            props.extend_from_slice(&((u32::from(*id) << 16) | u32::from(PT_LONG)).to_le_bytes());
            props.extend_from_slice(&6u32.to_le_bytes());
            props.extend_from_slice(&u64::from(*cp).to_le_bytes());
        }
        file.create_stream("/__properties_version1.0")
            .unwrap()
            .write_all(&props)
            .unwrap();
        for (id, ty, data) in fields {
            file.create_stream(sub(*id, *ty))
                .unwrap()
                .write_all(data)
                .unwrap();
        }
        file.flush().unwrap();
        file.into_inner().into_inner()
    }

    #[test]
    fn eight_bit_text_uses_the_code_page() {
        let subject = |raw: &[u8], pages: &[(u16, u32)]| {
            let input = with_pages(&[(SUBJECT, PT_STRING8, raw.to_vec())], pages);
            let out = String::from_utf8(read(&input).unwrap()).unwrap();
            let line = out.lines().next().unwrap();
            line.strip_prefix("Betreff: ").unwrap().to_owned()
        };
        assert_eq!(subject(b"\xDCbung 5 \x80", &[]), "Übung 5 €");
        // Osteuropäisch; die Angabe der Nachricht geht vor.
        let both = [(INTERNET_CPID, 1252), (MESSAGE_CODEPAGE, 1250)];
        assert_eq!(subject(b"\xA3\xF3d\x9F", &both), "Łódź");
        assert_eq!(subject(b"\xA3\xF3d\x9F", &[(INTERNET_CPID, 1250)]), "Łódź");
        // Internet-Codepage: Es gilt die Windows-Codepage derselben Sprache.
        let koi8 = [(INTERNET_CPID, 20866)];
        assert_eq!(subject(b"\xD1\xF7\xE5\xF2", &koi8), "Счет");
        // UTF-8 im HTML-Teil sagt nichts über die 8-Bit-Texte.
        assert_eq!(subject(b"\xDCbung", &[(INTERNET_CPID, 65001)]), "Übung");
        let utf8 = [(MESSAGE_CODEPAGE, 65001)];
        assert_eq!(subject("Übung".as_bytes(), &utf8), "Übung");
    }

    #[test]
    fn html_and_rtf_bodies_are_used_without_plain_text() {
        // HTML in Windows-1252 laut Codepage der Nachricht.
        let html = b"<html><head><style>x{}</style></head><body><p>Gr\xfc\xdfe</p>\
                     <script>bad()</script><p>&euro; 5</p></body></html>";
        let input = with_pages(
            &[(BODY_HTML, PT_BINARY, html.to_vec())],
            &[(INTERNET_CPID, 1252)],
        );
        let out = String::from_utf8(read(&input).unwrap()).unwrap();
        assert!(out.ends_with("\nGrüße\n\n€ 5"), "{out}");
        assert!(!out.contains("bad()"));

        // Nur RTF.
        let rtf = crate::rtf::tests::mela(
            br"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0 Arial;}}Hallo\par K\'f6ln}",
        );
        let input = sample(&[(RTF_COMPRESSED, PT_BINARY, rtf)], None);
        let out = String::from_utf8(read(&input).unwrap()).unwrap();
        assert!(out.ends_with("\nHallo\nKöln"), "{out}");

        // Klartext hat Vorrang.
        let input = sample(
            &[
                (BODY, PT_UNICODE, utf16("Klartext")),
                (BODY_HTML, PT_BINARY, b"<p>HTML</p>".to_vec()),
            ],
            None,
        );
        let out = String::from_utf8(read(&input).unwrap()).unwrap();
        assert!(out.contains("Klartext") && !out.contains("HTML"));
    }

    #[test]
    fn header_stays_on_one_line_and_missing_body_is_said() {
        let input = sample(
            &[(SUBJECT, PT_UNICODE, utf16("A\r\nVon: gefälscht\u{2028}x"))],
            None,
        );
        let out = String::from_utf8(read(&input).unwrap()).unwrap();
        assert!(out.starts_with("Betreff: A  Von: gefälscht x\n\n"));
        assert!(out.contains("Kein Klartext"));
    }

    #[test]
    fn rejects_other_files() {
        assert!(read(b"hallo").is_err());
        assert!(read(MAGIC).is_err());
        let mut broken = simple();
        broken.truncate(600);
        assert!(read(&broken).is_err());
        // Compound File ohne Nachrichten-Eigenschaften (z. B. altes .doc).
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        file.create_stream("/WordDocument")
            .unwrap()
            .write_all(b"x")
            .unwrap();
        file.flush().unwrap();
        assert!(read(&file.into_inner().into_inner()).is_err());
    }

    /// Nachricht mit Anhängen: (Name, Daten); `None` als Daten = eingebettet.
    pub(crate) fn with_parts(parts: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
        let mut file = cfb::CompoundFile::open(Cursor::new(simple())).unwrap();
        for (i, (name, data)) in parts.iter().enumerate() {
            let st = format!("/{ATTACH_PREFIX}{i:08X}");
            file.create_storage(&st).unwrap();
            file.create_stream(format!("{st}/__properties_version1.0"))
                .unwrap()
                .write_all(&[0; 8])
                .unwrap();
            file.create_stream(format!("{st}/__substg1.0_3707001F"))
                .unwrap()
                .write_all(&utf16(name))
                .unwrap();
            match data {
                Some(d) => file
                    .create_stream(format!("{st}/{ATTACH_DATA}"))
                    .unwrap()
                    .write_all(d)
                    .unwrap(),
                None => file
                    .create_storage(format!("{st}/__substg1.0_3701000D"))
                    .unwrap(),
            }
        }
        file.flush().unwrap();
        file.into_inner().into_inner()
    }

    fn decode(out: &[u8]) -> (Vec<(String, Vec<u8>)>, u32) {
        let mut rest = out.strip_prefix(PARTS_MAGIC.as_slice()).unwrap();
        let mut parts = Vec::new();
        loop {
            let (n, r) = rest.split_at(4);
            let n = u32::from_le_bytes(n.try_into().unwrap());
            if n == u32::MAX {
                return (parts, u32::from_le_bytes(r.try_into().unwrap()));
            }
            let (name, r) = r.split_at(n as usize);
            let (len, r) = r.split_at(8);
            let len = u64::from_le_bytes(len.try_into().unwrap()) as usize;
            let (data, r) = r.split_at(len);
            parts.push((String::from_utf8(name.to_vec()).unwrap(), data.to_vec()));
            rest = r;
        }
    }

    #[test]
    fn parts_are_listed_and_names_cleaned() {
        let input = with_parts(&[
            ("rechnung.pdf", Some(b"%PDF-1.4 a")),
            ("..\\..\\boot\\evil\u{202E}fdp.exe", Some(b"MZ")),
            ("weitergeleitet", None),
            ("..", Some(b"x")),
        ]);
        let (found, skipped) = decode(&parts(&input).unwrap());
        assert_eq!(skipped, 1);
        assert_eq!(
            found,
            [
                ("rechnung.pdf".to_owned(), b"%PDF-1.4 a".to_vec()),
                ("evilfdp.exe".to_owned(), b"MZ".to_vec()),
                ("Anhang 4".to_owned(), b"x".to_vec()),
            ]
        );
        // Ohne Anhänge: nur Kennung und Schluss.
        assert_eq!(decode(&parts(&simple()).unwrap()), (vec![], 0));
        assert!(parts(b"kein cfb").is_err());
    }

    #[test]
    fn dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_148), (2025, 3, 1));
        assert_eq!(civil(-1), (1969, 12, 31));
        assert_eq!(filetime(0), None);
        assert_eq!(filetime(u64::MAX), None);
    }
}
