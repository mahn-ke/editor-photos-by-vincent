//! JSON of the baseline exactly as raw.js writes and reads it: same keys in the same order,
//! integral numbers as integer literals (like JSON.stringify), unknown keys kept.

use crate::raw::{Alignment, Baseline, SharpenFit};
use serde_json::{Map, Number, Value};

/// Keys of a stored baseline this port does not interpret (e.g. `v`), in their order
pub type Extra = Map<String, Value>;

/// A number the way JSON.stringify writes it: integers without a fraction, NaN/±∞ as null.
/// (Other numbers use the shortest round-trip digits, like V8; only the exponent style of
/// very small or large values can differ, e.g. `1e-5` for JS's `0.00001` — same value.)
pub fn js_number(v: f64) -> Value {
    if !v.is_finite() {
        return Value::Null;
    }
    if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        return Value::Number(Number::from(v as i64));
    }
    Number::from_f64(v).map(Value::Number).unwrap_or(Value::Null)
}

fn nums(values: &[f64]) -> Value {
    Value::Array(values.iter().map(|&v| js_number(v)).collect())
}

/// JS arithmetic on a JSON value: null → 0, a number as is, anything else NaN
fn num_of(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    }
}

fn list(v: Option<&Value>, len: Option<usize>, what: &str) -> Result<Vec<f64>, String> {
    let arr = v.and_then(Value::as_array).ok_or_else(|| format!("baseline: {what} missing"))?;
    if let Some(len) = len {
        if arr.len() != len {
            return Err(format!("baseline: {what} has {} values, expected {len}", arr.len()));
        }
    }
    Ok(arr.iter().map(num_of).collect())
}

const KNOWN: [&str; 11] = ["top", "curves", "matrix", "grid", "gridW", "gridH", "lbins", "quality", "alignment", "sharpen", "v"];

impl Baseline {
    /// The baseline object of raw.js: `{ v, top, curves, matrix, grid, gridW, gridH, lbins, quality, alignment?, sharpen? }`
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("v".into(), self.extra.get("v").cloned().unwrap_or(Value::from(2)));
        o.insert("top".into(), js_number(self.top));
        o.insert("curves".into(), Value::Array(self.curves.iter().map(|c| nums(c)).collect()));
        o.insert("matrix".into(), Value::Array(self.matrix.iter().map(|r| nums(r)).collect()));
        o.insert("grid".into(), nums(&self.grid));
        o.insert("gridW".into(), Value::from(16));
        o.insert("gridH".into(), Value::from(12));
        o.insert("lbins".into(), Value::from(8));
        let mut q = Map::new();
        q.insert("median".into(), js_number(self.median));
        q.insert("p95".into(), js_number(self.p95));
        q.insert("samples".into(), Value::from(self.samples));
        o.insert("quality".into(), Value::Object(q));
        if let Some(a) = &self.alignment {
            let mut m = Map::new();
            m.insert("scale".into(), js_number(a.scale));
            m.insert("dx".into(), js_number(a.dx));
            m.insert("dy".into(), js_number(a.dy));
            m.insert("confidence".into(), js_number(a.confidence));
            o.insert("alignment".into(), Value::Object(m));
        }
        if let Some(s) = &self.sharpen {
            let mut m = Map::new();
            m.insert("gains".into(), nums(&s.gains));
            m.insert("cores".into(), nums(&s.cores));
            m.insert("detail".into(), nums(&s.detail));
            o.insert("sharpen".into(), Value::Object(m));
        }
        for (k, v) in &self.extra {
            if k != "v" {
                o.insert(k.clone(), v.clone());
            }
        }
        Value::Object(o)
    }

    /// Reads a baseline written by raw.js (or by `to_json`)
    pub fn from_json(v: &Value) -> Result<Baseline, String> {
        let o = v.as_object().ok_or("baseline: not an object")?;
        for (key, want) in [("gridW", 16.0), ("gridH", 12.0), ("lbins", 8.0)] {
            if let Some(got) = o.get(key) {
                if num_of(got) != want {
                    return Err(format!("baseline: unsupported {key}"));
                }
            }
        }
        let curves_v = o.get("curves").and_then(Value::as_array).ok_or("baseline: curves missing")?;
        if curves_v.len() != 3 {
            return Err("baseline: expected 3 curves".into());
        }
        let curves = [
            list(curves_v.first(), Some(48), "curve")?,
            list(curves_v.get(1), Some(48), "curve")?,
            list(curves_v.get(2), Some(48), "curve")?,
        ];
        let matrix_v = o.get("matrix").and_then(Value::as_array).ok_or("baseline: matrix missing")?;
        if matrix_v.len() != 3 {
            return Err("baseline: matrix must be 3×3".into());
        }
        let mut matrix = [[0f64; 3]; 3];
        for (i, row) in matrix_v.iter().enumerate() {
            let r = list(Some(row), Some(3), "matrix row")?;
            matrix[i] = [r[0], r[1], r[2]];
        }
        let grid = list(o.get("grid"), Some(16 * 12 * 8), "grid")?;
        let q = o.get("quality").and_then(Value::as_object);
        let qn = |k: &str| q.and_then(|q| q.get(k)).map(num_of).unwrap_or(0.0);
        let alignment = o.get("alignment").and_then(Value::as_object).map(|a| {
            let g = |k: &str| a.get(k).map(num_of).unwrap_or(f64::NAN);
            Alignment { scale: g("scale"), dx: g("dx"), dy: g("dy"), confidence: g("confidence") }
        });
        let sharpen = match o.get("sharpen") {
            Some(Value::Object(s)) => Some(SharpenFit {
                gains: list(s.get("gains"), None, "sharpen.gains")?,
                cores: s.get("cores").map(|c| list(Some(c), None, "sharpen.cores")).transpose()?.unwrap_or_default(),
                detail: s.get("detail").map(|c| list(Some(c), None, "sharpen.detail")).transpose()?.unwrap_or_default(),
            }),
            _ => None,
        };
        let mut extra = Map::new();
        for (k, v) in o {
            if !KNOWN.contains(&k.as_str()) || k == "v" {
                extra.insert(k.clone(), v.clone());
            }
        }
        Ok(Baseline {
            top: o.get("top").map(num_of).ok_or("baseline: top missing")?,
            curves,
            matrix,
            grid,
            median: qn("median"),
            p95: qn("p95"),
            samples: qn("samples").max(0.0) as usize,
            alignment,
            sharpen,
            extra,
        })
    }
}

impl serde::Serialize for Baseline {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for Baseline {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Baseline::from_json(&v).map_err(serde::de::Error::custom)
    }
}
