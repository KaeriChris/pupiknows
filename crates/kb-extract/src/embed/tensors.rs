//! Liest die Gewichte aus der ONNX-Datei des Sprachmodells.
//!
//! ONNX ist ein Protobuf-Format. Gebraucht werden daraus nur benannte Zahlenfelder
//! und die Namen der Rechenschritte, deshalb genügt ein kleiner Leser. Die Datei
//! kommt mit festem SHA-256 aus dem Image und nie vom Benutzer.

use std::{collections::HashMap, ops::Range};

/// Datentypen im ONNX-Format.
const FLOAT: u64 = 1;
const UINT8: u64 = 2;
const INT8: u64 = 3;

/// Feld einer Protobuf-Nachricht.
enum Field {
    Number(u64),
    Bytes(Range<usize>),
}

/// Läuft über die Felder einer Protobuf-Nachricht.
struct Message<'a> {
    file: &'a [u8],
    at: usize,
    end: usize,
}

impl<'a> Message<'a> {
    fn new(file: &'a [u8], range: Range<usize>) -> Self {
        Self {
            file,
            at: range.start,
            end: range.end,
        }
    }

    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            if self.at >= self.end {
                return None;
            }
            let byte = *self.file.get(self.at)?;
            self.at += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn bytes(&mut self, len: usize) -> Option<Range<usize>> {
        let start = self.at;
        self.at = start.checked_add(len).filter(|end| *end <= self.end)?;
        Some(start..self.at)
    }

    /// Nächstes Feld mit Nummer. `Ok(None)` am Ende.
    fn next(&mut self) -> Result<Option<(u64, Field)>, String> {
        if self.at == self.end {
            return Ok(None);
        }
        let mut read = || {
            let key = self.varint()?;
            let field = match key & 7 {
                0 => Field::Number(self.varint()?),
                1 => Field::Bytes(self.bytes(8)?),
                2 => {
                    let len = usize::try_from(self.varint()?).ok()?;
                    Field::Bytes(self.bytes(len)?)
                }
                5 => Field::Bytes(self.bytes(4)?),
                _ => return None,
            };
            Some((key >> 3, field))
        };
        read().map(Some).ok_or_else(|| "Modell beschädigt".into())
    }
}

/// Ein Zahlenfeld: Form und Lage der Daten in der Datei.
#[derive(Default)]
struct Tensor {
    dims: Vec<u64>,
    data_type: u64,
    raw: Option<Range<usize>>,
    /// Kleine Felder stehen als Einzelwerte in der Nachricht.
    floats: Vec<f32>,
    integers: Vec<u64>,
}

/// Alle benannten Zahlenfelder der Modelldatei.
pub struct Tensors {
    file: Vec<u8>,
    tensors: HashMap<String, Tensor>,
    /// Zweiter Eingang (die Gewichte) je Rechenschritt.
    weights: HashMap<String, String>,
}

fn floats(bytes: &[u8]) -> impl Iterator<Item = f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
}

impl Tensors {
    /// Liest das Verzeichnis der Datei. Die Daten selbst bleiben, wo sie sind.
    pub fn parse(file: Vec<u8>) -> Result<Self, String> {
        let mut tensors = HashMap::new();
        let mut weights = HashMap::new();
        let mut model = Message::new(&file, 0..file.len());
        while let Some((number, field)) = model.next()? {
            let (7, Field::Bytes(graph)) = (number, field) else {
                continue;
            };
            let mut graph = Message::new(&file, graph);
            while let Some((number, field)) = graph.next()? {
                match (number, field) {
                    (1, Field::Bytes(node)) => {
                        if let Some((name, weight)) = read_node(&file, node)? {
                            weights.insert(name, weight);
                        }
                    }
                    (5, Field::Bytes(tensor)) => {
                        let (name, tensor) = read_tensor(&file, tensor)?;
                        tensors.insert(name, tensor);
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            file,
            tensors,
            weights,
        })
    }

    fn get(&self, name: &str, data_type: u64, dims: &[usize]) -> Result<&Tensor, String> {
        self.tensors
            .get(name)
            .filter(|t| {
                t.data_type == data_type
                    && t.dims.len() == dims.len()
                    && t.dims.iter().zip(dims).all(|(a, b)| *a == *b as u64)
            })
            .ok_or_else(|| format!("Modell passt nicht: {name}"))
    }

    fn raw(&self, name: &str, data_type: u64, dims: &[usize]) -> Result<Range<usize>, String> {
        self.get(name, data_type, dims)?
            .raw
            .clone()
            .filter(|r| r.len() == dims.iter().product::<usize>())
            .ok_or_else(|| format!("Modell passt nicht: {name}"))
    }

    /// Kommazahlen, höchstens eine Dimension.
    pub fn floats(&self, name: &str, dims: &[usize]) -> Result<Vec<f32>, String> {
        let tensor = self.get(name, FLOAT, dims)?;
        let values: Vec<f32> = match &tensor.raw {
            Some(r) => floats(self.file.get(r.clone()).unwrap_or_default()).collect(),
            None => tensor.floats.clone(),
        };
        if values.len() != dims.iter().product::<usize>() || !values.iter().all(|v| v.is_finite()) {
            return Err(format!("Modell passt nicht: {name}"));
        }
        Ok(values)
    }

    /// Ganzzahlige Tabelle mit einem Maßstab und Nullpunkt für alle Werte.
    pub fn table(&self, name: &str, rows: usize, width: usize) -> Result<Table, String> {
        let scale = self.floats(&format!("{name}_scale"), &[])?;
        let zero = self.get(&format!("{name}_zero_point"), UINT8, &[])?;
        let zero = zero.integers.first().and_then(|z| u8::try_from(*z).ok());
        Ok(Table {
            data: self.raw(&format!("{name}_quantized"), UINT8, &[rows, width])?,
            width,
            scale: *scale.first().ok_or("Modell passt nicht: Maßstab")?,
            zero: f32::from(zero.ok_or("Modell passt nicht: Nullpunkt")?),
        })
    }

    /// Eine Zeile einer Tabelle als Kommazahlen, auf `out` addiert.
    pub fn add_row(&self, table: &Table, row: usize, out: &mut [f32]) {
        let cells = self
            .file
            .get(table.data.clone())
            .and_then(|d| d.chunks_exact(table.width).nth(row))
            .unwrap_or_default();
        for (o, c) in out.iter_mut().zip(cells) {
            *o += (f32::from(*c) - table.zero) * table.scale;
        }
    }

    /// Gewichte eines Rechenschritts: Werte (Eingänge × Ausgänge) und Maßstab je
    /// Ausgang.
    pub fn weights(
        &self,
        step: &str,
        inputs: usize,
        outputs: usize,
    ) -> Result<(&[u8], Vec<f32>), String> {
        let name = self
            .weights
            .get(step)
            .and_then(|n| n.strip_suffix("_quantized"))
            .ok_or_else(|| format!("Modell passt nicht: {step}"))?;
        let zero = self.get(&format!("{name}_zero_point"), INT8, &[outputs])?;
        if zero.integers.iter().any(|z| *z != 0) {
            return Err(format!("Modell passt nicht: Nullpunkt {step}"));
        }
        let raw = self.raw(&format!("{name}_quantized"), INT8, &[inputs, outputs])?;
        let scale = self.floats(&format!("{name}_scale"), &[outputs])?;
        Ok((self.file.get(raw).unwrap_or_default(), scale))
    }
}

/// Lage einer ganzzahligen Tabelle.
pub struct Table {
    data: Range<usize>,
    width: usize,
    scale: f32,
    zero: f32,
}

fn text(file: &[u8], range: Range<usize>) -> Result<String, String> {
    file.get(range)
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::to_owned)
        .ok_or_else(|| "Modell beschädigt".into())
}

/// Name und zweiter Eingang eines Rechenschritts.
fn read_node(file: &[u8], range: Range<usize>) -> Result<Option<(String, String)>, String> {
    let (mut name, mut inputs) = (String::new(), Vec::new());
    let mut node = Message::new(file, range);
    while let Some((number, field)) = node.next()? {
        match (number, field) {
            (1, Field::Bytes(r)) => inputs.push(r),
            (3, Field::Bytes(r)) => name = text(file, r)?,
            _ => {}
        }
    }
    match inputs.get(1) {
        Some(second) if !name.is_empty() => Ok(Some((name, text(file, second.clone())?))),
        _ => Ok(None),
    }
}

fn read_tensor(file: &[u8], range: Range<usize>) -> Result<(String, Tensor), String> {
    let (mut name, mut tensor) = (String::new(), Tensor::default());
    let mut message = Message::new(file, range);
    while let Some((number, field)) = message.next()? {
        match (number, field) {
            (1, Field::Number(n)) => tensor.dims.push(n),
            (1, Field::Bytes(r)) => tensor.dims.extend(packed(file, r)?),
            (2, Field::Number(n)) => tensor.data_type = n,
            (4, Field::Bytes(r)) => {
                tensor
                    .floats
                    .extend(floats(file.get(r).unwrap_or_default()));
            }
            (5, Field::Number(n)) => tensor.integers.push(n),
            (5, Field::Bytes(r)) => tensor.integers.extend(packed(file, r)?),
            (8, Field::Bytes(r)) => name = text(file, r)?,
            (9, Field::Bytes(r)) => tensor.raw = Some(r),
            _ => {}
        }
    }
    Ok((name, tensor))
}

fn packed(file: &[u8], range: Range<usize>) -> Result<Vec<u64>, String> {
    let mut message = Message::new(file, range);
    let mut out = Vec::new();
    while message.at < message.end {
        out.push(message.varint().ok_or("Modell beschädigt")?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_files_are_refused() {
        for bad in [
            &[0x3a, 0xff][..],
            &[0x3a, 0x05, 0x2a],
            &[0x3b],
            &[0xff; 12],
            &[0x3a, 0x02, 0x2a, 0x05],
        ] {
            assert!(Tensors::parse(bad.to_vec()).is_err(), "{bad:x?}");
        }
        let empty = Tensors::parse(Vec::new()).unwrap();
        assert!(empty.floats("fehlt", &[3]).is_err());
    }

    #[test]
    fn reads_a_small_tensor() {
        // graph { initializer { dims: 2, data_type: FLOAT, name: "a", raw_data: 1.0 2.0 } }
        let mut tensor = vec![0x08, 2, 0x10, 1, 0x42, 1, b'a', 0x4a, 8];
        tensor.extend(1f32.to_le_bytes());
        tensor.extend(2f32.to_le_bytes());
        let mut graph = vec![0x2a, tensor.len() as u8];
        graph.extend(tensor);
        let mut file = vec![0x3a, graph.len() as u8];
        file.extend(graph);
        let t = Tensors::parse(file).unwrap();
        assert_eq!(t.floats("a", &[2]).unwrap(), [1.0, 2.0]);
        assert!(t.floats("a", &[3]).is_err());
    }
}
