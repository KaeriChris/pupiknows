//! Unterschied zweier Texte, zeilenweise.
//!
//! Rechenzeit und Ausgabe sind begrenzt: Nach [`DEADLINE`] wird der Vergleich
//! gröber statt genauer, und mehr als [`MAX_ROWS`] Zeilen zeigt er nicht.

use std::time::{Duration, Instant};

use similar::{Algorithm, DiffOp, capture_diff_slices_deadline, group_diff_ops};

/// Rechenzeit für die genaue Zuordnung.
const DEADLINE: Duration = Duration::from_millis(200);
/// Unveränderte Zeilen um jede Änderung.
const CONTEXT: usize = 3;
/// Höchstens so viele Zeilen in der Ausgabe.
pub const MAX_ROWS: usize = 2000;

/// Stück einer Zeile; `changed` ist innerhalb der Zeile hervorgehoben.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Text.
    pub text: String,
    /// Anders als in der Gegenzeile?
    pub changed: bool,
}

/// Zeile der Ausgabe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// So viele unveränderte Zeilen sind ausgelassen.
    Gap(usize),
    /// Unverändert.
    Same(String),
    /// Nur in der alten Fassung.
    Removed(Vec<Part>),
    /// Nur in der neuen Fassung.
    Added(Vec<Part>),
}

/// Ergebnis eines Vergleichs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diff {
    /// Zeilen mit etwas Umgebung; leer, wenn beide Texte gleich sind.
    pub rows: Vec<Row>,
    /// Anzahl neuer Zeilen.
    pub added: usize,
    /// Anzahl entfernter Zeilen.
    pub removed: usize,
    /// Ausgabe bei [`MAX_ROWS`] abgeschnitten?
    pub truncated: bool,
}

/// Vergleicht `old` mit `new`.
pub fn lines(old: &str, new: &str) -> Diff {
    let a = split(old);
    let b = split(new);
    let ops =
        capture_diff_slices_deadline(Algorithm::Myers, &a, &b, Some(Instant::now() + DEADLINE));
    let mut out = Diff {
        rows: Vec::new(),
        added: 0,
        removed: 0,
        truncated: false,
    };
    for op in &ops {
        if !matches!(op, DiffOp::Equal { .. }) {
            out.removed += op.old_range().len();
            out.added += op.new_range().len();
        }
    }
    let mut seen = 0;
    for op in group_diff_ops(ops, CONTEXT).into_iter().flatten() {
        let (o, n) = (op.old_range(), op.new_range());
        if o.start > seen {
            out.push(Row::Gap(o.start - seen));
        }
        seen = o.end;
        let old_lines = a.get(o).unwrap_or_default();
        let new_lines = b.get(n).unwrap_or_default();
        if matches!(op, DiffOp::Equal { .. }) {
            for l in old_lines {
                out.push(Row::Same((*l).to_owned()));
            }
            continue;
        }
        // Gleich viele Zeilen: paarweise zeigen, was sich darin geändert hat.
        let paired = old_lines.len() == new_lines.len();
        for (i, l) in old_lines.iter().enumerate() {
            if out.full() {
                break;
            }
            let other = new_lines.get(i).filter(|_| paired);
            out.push(Row::Removed(parts(l, other.copied())));
        }
        for (i, l) in new_lines.iter().enumerate() {
            if out.full() {
                break;
            }
            let other = old_lines.get(i).filter(|_| paired);
            out.push(Row::Added(parts(l, other.copied())));
        }
        if out.full() {
            break;
        }
    }
    if !out.rows.is_empty() && !out.truncated && a.len() > seen {
        out.push(Row::Gap(a.len() - seen));
    }
    out
}

impl Diff {
    /// Merkt sich, wenn kein Platz mehr ist.
    fn full(&mut self) -> bool {
        self.truncated |= self.rows.len() >= MAX_ROWS;
        self.truncated
    }

    fn push(&mut self, row: Row) {
        if !self.full() {
            self.rows.push(row);
        }
    }
}

/// Zeilen eines Textes; ein leerer Text hat keine.
fn split(s: &str) -> Vec<&str> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split('\n').collect()
    }
}

/// Teilt `line` in gleichen Anfang, geänderte Mitte und gleiches Ende gegenüber
/// `other`. Ohne Gegenzeile oder ohne Gemeinsames bleibt die Zeile ganz.
fn parts(line: &str, other: Option<&str>) -> Vec<Part> {
    let part = |text: &str, changed| Part {
        text: text.to_owned(),
        changed,
    };
    let whole = || vec![part(line, false)];
    let Some(other) = other else { return whole() };
    let start: usize = line
        .chars()
        .zip(other.chars())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum();
    let (Some(rest), Some(other_rest)) = (line.get(start..), other.get(start..)) else {
        return whole();
    };
    let end: usize = rest
        .chars()
        .rev()
        .zip(other_rest.chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum();
    if start + end == 0 {
        return whole();
    }
    let (Some(head), Some(mid), Some(tail)) = (
        line.get(..start),
        rest.get(..rest.len() - end),
        rest.get(rest.len() - end..),
    ) else {
        return whole();
    };
    [(head, false), (mid, true), (tail, false)]
        .into_iter()
        .filter(|(t, _)| !t.is_empty())
        .map(|(t, c)| part(t, c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(row: &Row) -> String {
        let join = |p: &[Part]| -> String {
            p.iter()
                .map(|p| {
                    if p.changed {
                        format!("[{}]", p.text)
                    } else {
                        p.text.clone()
                    }
                })
                .collect()
        };
        match row {
            Row::Gap(n) => format!("…{n}"),
            Row::Same(s) => format!(" {s}"),
            Row::Removed(p) => format!("-{}", join(p)),
            Row::Added(p) => format!("+{}", join(p)),
        }
    }

    fn shown(old: &str, new: &str) -> Vec<String> {
        lines(old, new).rows.iter().map(text).collect()
    }

    #[test]
    fn shows_changes_with_context() {
        let old = "1\n2\n3\n4\n5\nalt\n7\n8\n9\n10\n11";
        let new = "1\n2\n3\n4\n5\nneu\n7\n8\n9\n10\n11";
        assert_eq!(
            shown(old, new),
            [
                "…2", " 3", " 4", " 5", "-alt", "+neu", " 7", " 8", " 9", "…2"
            ]
        );
        let d = lines(old, new);
        assert_eq!((d.added, d.removed, d.truncated), (1, 1, false));
    }

    #[test]
    fn marks_the_changed_middle_of_a_line() {
        assert_eq!(
            shown("Treffen am Montag im Büro", "Treffen am Dienstag im Büro"),
            [
                "-Treffen am [Mon]tag im Büro",
                "+Treffen am [Diens]tag im Büro"
            ]
        );
        // Umlaute teilen sich das erste Byte; getrennt wird nur an Zeichen.
        assert_eq!(shown("xä", "xö"), ["-x[ä]", "+x[ö]"]);
        assert_eq!(shown("aa", "aaa"), ["-aa", "+aa[a]"]);
    }

    #[test]
    fn equal_and_empty_texts() {
        assert!(lines("a\nb", "a\nb").rows.is_empty());
        assert_eq!(shown("", "a\nb"), ["+a", "+b"]);
        assert_eq!(shown("a", ""), ["-a"]);
        assert_eq!(shown("a", "a\n"), [" a", "+"]);
    }

    #[test]
    fn output_and_time_are_limited() {
        // Schlechtester Fall in der erlaubten Länge: lauter kurze Zeilen.
        let old: String = (0..100_000).map(|i| format!("{}\n", i % 7)).collect();
        let new: String = (0..100_000).map(|i| format!("{}\n", i % 5)).collect();
        let t = Instant::now();
        let d = lines(&old, &new);
        assert!(d.truncated);
        assert_eq!(d.rows.len(), MAX_ROWS);
        // Großzügig, weil CI-Rechner langsam sind.
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
    }
}
