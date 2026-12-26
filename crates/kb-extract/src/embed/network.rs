//! Rechnet das Sprachmodell multilingual-e5-small: ein BERT-Netz mit 12 Schichten,
//! dessen Gewichte als ganze Zahlen (8 Bit) vorliegen.
//!
//! Eigener Code statt einer allgemeinen Laufzeit für Sprachmodelle: Die brächte
//! über hundert weitere Bibliotheken mit, gebraucht wird aber nur dieses eine Netz.

use super::tensors::{Table, Tensors};

/// Zahlen je Vektor.
pub const WIDTH: usize = 384;
/// Größter Text in Wortteilen.
pub const MAX_TOKENS: usize = 512;
/// Größe des Wortschatzes.
pub const VOCABULARY: usize = 250_037;

const LAYERS: usize = 12;
const HEADS: usize = 12;
const HEAD_WIDTH: usize = WIDTH / HEADS;
const INNER: usize = 1536;
/// So viele Zeilen rechnet eine Schicht am Stück.
const BLOCK: usize = 16;
const EPSILON: f32 = 1e-12;

/// Das geladene Netz.
pub struct Network {
    tensors: Tensors,
    words: Table,
    positions: Table,
    segments: Table,
    norm: Norm,
    layers: Vec<Layer>,
}

struct Layer {
    query: Linear,
    key: Linear,
    value: Linear,
    joined: Linear,
    joined_norm: Norm,
    inner: Linear,
    outer: Linear,
    outer_norm: Norm,
}

impl Network {
    /// Baut das Netz aus der Modelldatei auf.
    pub fn load(file: Vec<u8>) -> Result<Self, String> {
        let t = Tensors::parse(file)?;
        let layers = (0..LAYERS)
            .map(|n| {
                let linear = |part: &str, inputs, outputs| {
                    let dotted = part.replace('/', ".");
                    Linear::load(
                        &t,
                        &format!("/encoder/layer.{n}/{part}/MatMul_quant"),
                        &format!("encoder.layer.{n}.{dotted}.bias"),
                        inputs,
                        outputs,
                    )
                };
                let norm = |part: &str| Norm::load(&t, &format!("encoder.layer.{n}.{part}"));
                Ok(Layer {
                    query: linear("attention/self/query", WIDTH, WIDTH)?,
                    key: linear("attention/self/key", WIDTH, WIDTH)?,
                    value: linear("attention/self/value", WIDTH, WIDTH)?,
                    joined: linear("attention/output/dense", WIDTH, WIDTH)?,
                    joined_norm: norm("attention.output.LayerNorm")?,
                    inner: linear("intermediate/dense", WIDTH, INNER)?,
                    outer: linear("output/dense", INNER, WIDTH)?,
                    outer_norm: norm("output.LayerNorm")?,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            words: t.table("embeddings.word_embeddings.weight", VOCABULARY, WIDTH)?,
            positions: t.table("embeddings.position_embeddings.weight", MAX_TOKENS, WIDTH)?,
            segments: t.table("embeddings.token_type_embeddings.weight", 2, WIDTH)?,
            norm: Norm::load(&t, "embeddings.LayerNorm")?,
            layers,
            tensors: t,
        })
    }

    /// Vektor eines Textes: Mittel über alle Wortteile, noch nicht auf Länge 1.
    pub fn run(&self, ids: &[u32]) -> Vec<f32> {
        let mut x = vec![0f32; ids.len() * WIDTH];
        for (position, (id, row)) in ids.iter().zip(x.chunks_exact_mut(WIDTH)).enumerate() {
            self.tensors.add_row(&self.words, *id as usize, row);
            self.tensors.add_row(&self.positions, position, row);
            self.tensors.add_row(&self.segments, 0, row);
        }
        self.norm.apply(&mut x);
        for layer in &self.layers {
            layer.apply(&mut x);
        }
        let mut mean = vec![0f32; WIDTH];
        for row in x.chunks_exact(WIDTH) {
            add(&mut mean, row);
        }
        let count = ids.len().max(1) as f32;
        mean.iter_mut().for_each(|m| *m /= count);
        mean
    }
}

impl Layer {
    fn apply(&self, x: &mut [f32]) {
        let mixed = self.joined.apply(&self.attention(x));
        add(x, &mixed);
        self.joined_norm.apply(x);

        let mut inner = self.inner.apply(x);
        inner.iter_mut().for_each(|v| *v = gelu(*v));
        add(x, &self.outer.apply(&inner));
        self.outer_norm.apply(x);
    }

    /// Jeder Wortteil sammelt Angaben aus allen anderen, gewichtet danach, wie gut
    /// seine Frage (`query`) zu deren Schlüssel (`key`) passt.
    fn attention(&self, x: &[f32]) -> Vec<f32> {
        let query = self.query.apply(x);
        let key = self.key.apply(x);
        let value = self.value.apply(x);
        let mut out = vec![0f32; x.len()];
        let mut weights = vec![0f32; x.len() / WIDTH];
        let scale = (HEAD_WIDTH as f32).sqrt();
        for head in 0..HEADS {
            let (query, key, value) = (part(&query, head), part(&key, head), part(&value, head));
            // Schlüssel spaltenweise, dann entstehen alle Bewertungen einer Zeile
            // in durchgehenden Schleifen.
            let columns: Vec<f32> = (0..HEAD_WIDTH)
                .flat_map(|n| key.iter().filter_map(move |k| k.get(n)).copied())
                .collect();
            let targets = out.as_chunks_mut::<HEAD_WIDTH>().0.iter_mut();
            for (q, o) in query.iter().zip(targets.skip(head).step_by(HEADS)) {
                weights.fill(0.0);
                for (q, column) in q.iter().zip(columns.chunks_exact(weights.len())) {
                    add_scaled(&mut weights, column, q / scale);
                }
                softmax(&mut weights);
                for (w, v) in weights.iter().zip(&value) {
                    add_scaled(o, v, *w);
                }
            }
        }
        out
    }
}

/// Anteil eines Kopfes an allen Zeilen, dicht hintereinander.
fn part(all: &[f32], head: usize) -> Vec<[f32; HEAD_WIDTH]> {
    let parts = all.as_chunks::<HEAD_WIDTH>().0.iter();
    parts.skip(head).step_by(HEADS).copied().collect()
}

/// Lineare Schicht mit ganzzahligen Gewichten.
struct Linear {
    /// Gewichte, eine Zeile je Ausgang. 16 statt 8 Bit, weil der Compiler daraus
    /// deutlich schnellere Schleifen macht.
    weights: Vec<i16>,
    inputs: usize,
    /// Maßstab und Zuschlag je Ausgang, dazu die Summe der Gewichte.
    outputs: Vec<Output>,
}

struct Output {
    scale: f32,
    bias: f32,
    sum: i32,
}

impl Linear {
    fn load(
        t: &Tensors,
        step: &str,
        bias: &str,
        inputs: usize,
        outputs: usize,
    ) -> Result<Self, String> {
        let (cells, scale) = t.weights(step, inputs, outputs)?;
        let mut weights = Vec::with_capacity(inputs * outputs);
        for column in 0..outputs {
            let cells = cells.iter().skip(column).step_by(outputs);
            weights.extend(cells.map(|c| i16::from(c.cast_signed())));
        }
        let outputs = weights
            .chunks_exact(inputs)
            .zip(scale)
            .zip(t.floats(bias, &[outputs])?)
            .map(|((row, scale), bias)| Output {
                scale,
                bias,
                sum: row.iter().map(|w| i32::from(*w)).sum(),
            })
            .collect();
        Ok(Self {
            weights,
            inputs,
            outputs,
        })
    }

    /// Bringt die Eingabe wie im Original auf 8 Bit, gemeinsam für alle Zeilen,
    /// und rechnet dann mit ganzen Zahlen.
    fn apply(&self, x: &[f32]) -> Vec<f32> {
        let (low, high) = x
            .iter()
            .fold((0f32, 0f32), |(l, h), v| (l.min(*v), h.max(*v)));
        let scale = ((high - low) / 255.0).max(f32::MIN_POSITIVE);
        let zero = (-low / scale).round_ties_even().clamp(0.0, 255.0);
        let small: Vec<i16> = x
            .iter()
            .map(|v| ((v / scale).round_ties_even() + zero).clamp(0.0, 255.0) as i16)
            .collect();
        let zero = zero as i32;
        let width = self.outputs.len();
        let mut out = vec![0f32; x.len() / self.inputs * width];
        // Immer einige Zeilen zusammen: So bleiben die Gewichte im schnellen Speicher.
        let blocks = small.chunks(self.inputs * BLOCK);
        for (rows, out) in blocks.zip(out.chunks_mut(width * BLOCK)) {
            let weights = self.weights.chunks_exact(self.inputs).zip(&self.outputs);
            for (column, (w, o)) in weights.enumerate() {
                let cells = out.iter_mut().skip(column).step_by(width);
                for (row, cell) in rows.chunks_exact(self.inputs).zip(cells) {
                    // Höchstens 1536 × 255 × 128, passt sicher in 32 Bit.
                    let sum = dot_small(row, w).wrapping_sub(zero.wrapping_mul(o.sum));
                    *cell = sum as f32 * (scale * o.scale) + o.bias;
                }
            }
        }
        out
    }
}

/// Bringt jede Zeile auf Mittel 0 und Streuung 1, dann auf gelernte Werte.
struct Norm {
    weight: Vec<f32>,
    bias: Vec<f32>,
}

impl Norm {
    fn load(t: &Tensors, name: &str) -> Result<Self, String> {
        Ok(Self {
            weight: t.floats(&format!("{name}.weight"), &[WIDTH])?,
            bias: t.floats(&format!("{name}.bias"), &[WIDTH])?,
        })
    }

    fn apply(&self, x: &mut [f32]) {
        for row in x.chunks_exact_mut(WIDTH) {
            let mean = row.iter().sum::<f32>() / WIDTH as f32;
            let variance = row.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / WIDTH as f32;
            let spread = (variance + EPSILON).sqrt();
            for ((v, w), b) in row.iter_mut().zip(&self.weight).zip(&self.bias) {
                *v = (*v - mean) / spread * w + b;
            }
        }
    }
}

fn add(to: &mut [f32], from: &[f32]) {
    to.iter_mut().zip(from).for_each(|(a, b)| *a += b);
}

fn add_scaled(to: &mut [f32], from: &[f32], by: f32) {
    to.iter_mut().zip(from).for_each(|(a, b)| *a += by * b);
}

/// Umlaufende Rechnung, damit der Compiler mehrere Werte auf einmal rechnen kann.
fn dot_small(a: &[i16], b: &[i16]) -> i32 {
    a.iter().zip(b).fold(0i32, |sum, (a, b)| {
        sum.wrapping_add(i32::from(*a).wrapping_mul(i32::from(*b)))
    })
}

fn softmax(x: &mut [f32]) {
    let top = x.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    x.iter_mut().for_each(|v| *v = (*v - top).exp());
    let sum: f32 = x.iter().sum();
    x.iter_mut().for_each(|v| *v /= sum);
}

fn gelu(x: f32) -> f32 {
    x * 0.5 * (1.0 + erf(x * std::f32::consts::FRAC_1_SQRT_2))
}

/// Fehlerfunktion, Näherung 7.1.26 aus Abramowitz und Stegun (Fehler < 2 · 10⁻⁷).
fn erf(x: f32) -> f32 {
    let a = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * a);
    let series = [
        1.061_405_4,
        -1.453_152_1,
        1.421_413_8,
        -0.284_496_72,
        0.254_829_6,
    ]
    .iter()
    .fold(0f32, |sum, c| sum * t + c);
    (1.0 - series * t * (-a * a).exp()).copysign(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_match_known_values() {
        for (x, want) in [
            (0.0, 0.0),
            (0.5, 0.520_499_9),
            (-1.0, -0.842_700_8),
            (3.0, 0.999_978),
        ] {
            assert!((erf(x) - want).abs() < 1e-6, "{x}");
        }
        let mut x = [1.0, 1.0, 1.0 + 2f32.ln()];
        softmax(&mut x);
        assert!(
            x.iter()
                .zip([0.25, 0.25, 0.5])
                .all(|(a, b)| (a - b).abs() < 1e-6)
        );
    }

    #[test]
    fn small_numbers_come_close() {
        // Zwei Eingänge, zwei Ausgänge: y0 = x0 - x1, y1 = x1 / 2 + 1.
        let layer = Linear {
            weights: vec![100, -100, 0, 100],
            inputs: 2,
            outputs: vec![
                Output {
                    scale: 0.01,
                    bias: 0.0,
                    sum: 0,
                },
                Output {
                    scale: 0.005,
                    bias: 1.0,
                    sum: 100,
                },
            ],
        };
        let y = layer.apply(&[2.0, -1.0, 0.5, 0.5]);
        for (a, b) in y.iter().zip([3.0, 0.5, 0.0, 1.25]) {
            assert!((a - b).abs() < 0.03, "{y:?}");
        }
    }
}
