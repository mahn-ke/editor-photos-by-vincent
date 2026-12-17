//! JavaScript value semantics needed to treat JSON exactly like the JS app does:
//! `Number(value)`, number formatting of JSON.stringify and `String(number)`.

use serde_json::{Number, Value};

/// `Number(value)` for a (possibly missing) JSON value: undefined → NaN, null → 0, booleans,
/// numeric strings, single-element arrays; everything else NaN
pub fn number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => string_to_number(s),
        Some(Value::Array(a)) => match a.len() {
            0 => 0.0,
            1 => match &a[0] {
                Value::Array(_) | Value::String(_) | Value::Number(_) | Value::Null | Value::Bool(_) => {
                    // Number([x]) is Number(String(x)): [null] → "" → 0, [true] → "true" → NaN
                    match &a[0] {
                        Value::Null => 0.0,
                        Value::Bool(_) => f64::NAN,
                        other => number(Some(other)),
                    }
                }
                Value::Object(_) => f64::NAN,
            },
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Number(string)` (StringToNumber): trimmed, empty → 0, decimal/hex/octal/binary, Infinity
pub fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if t.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(rest) = t.strip_prefix(prefix) {
            if rest.is_empty() || !rest.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return rest.chars().fold(0f64, |acc, c| acc * radix as f64 + c.to_digit(radix).unwrap_or(0) as f64);
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Only the StrDecimalLiteral grammar: digits, one dot, optional exponent, optional sign
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let digits_ok = !mantissa.is_empty()
        && mantissa != "."
        && mantissa.chars().filter(|&c| c == '.').count() <= 1
        && mantissa.chars().all(|c| c.is_ascii_digit() || c == '.');
    let exp_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())
    });
    if !digits_ok || !exp_ok {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// A number as JSON.stringify writes it: integral values without a fraction, NaN/∞ → null
pub fn num(v: f64) -> Value {
    if !v.is_finite() {
        return Value::Null;
    }
    if v == v.trunc() && v.abs() < 9.007_199_254_740_992e15 {
        return Value::Number(Number::from(v as i64));
    }
    Number::from_f64(v).map_or(Value::Null, Value::Number)
}

/// `String(number)` for the values this app prints (shortest round-trip, like V8)
pub fn number_to_string(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v == 0.0 {
        return "0".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let abs = v.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{v}");
    }
    // Exponent notation: shortest digits from `{:e}`, written as V8 does (1e-7, 1.5e+21)
    let s = format!("{v:e}");
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    format!("{m}e{}{e}", if e >= 0 { "+" } else { "" })
}

/// `Number.prototype.toFixed(digits)` (exact decimal expansion, ties away from zero)
pub fn to_fixed(v: f64, digits: usize) -> String {
    if !v.is_finite() {
        return number_to_string(v);
    }
    if v.abs() >= 1e21 {
        return number_to_string(v);
    }
    // The exact binary value, printed with enough digits to decide the rounding
    let exact = format!("{:.*}", digits + 30, v.abs());
    let (int_part, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut kept: Vec<u8> = int_part.bytes().chain(frac.bytes().take(digits)).collect();
    let rest = &frac.as_bytes()[digits.min(frac.len())..];
    if rest.first().is_some_and(|&d| d >= b'5') {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, b'1');
                break;
            }
            i -= 1;
            if kept[i] == b'9' {
                kept[i] = b'0';
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    let int_len = kept.len() - digits;
    let mut out = String::new();
    let negative = v < 0.0;
    if negative {
        out.push('-');
    }
    out.push_str(std::str::from_utf8(&kept[..int_len]).unwrap_or("0"));
    if digits > 0 {
        out.push('.');
        out.push_str(std::str::from_utf8(&kept[int_len..]).unwrap_or(""));
    }
    out
}

/// `typeof v === 'string'` and its length in UTF-16 code units
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn number_semantics() {
        assert!(number(None).is_nan());
        assert_eq!(number(Some(&json!(null))), 0.0);
        assert_eq!(number(Some(&json!(" 1.5 "))), 1.5);
        assert_eq!(number(Some(&json!(""))), 0.0);
        assert_eq!(number(Some(&json!("0x10"))), 16.0);
        assert!(number(Some(&json!("abc"))).is_nan());
        assert!(number(Some(&json!("1e"))).is_nan());
        assert_eq!(number(Some(&json!([2]))), 2.0);
        assert!(number(Some(&json!([1, 2]))).is_nan());
        assert_eq!(number(Some(&json!(true))), 1.0);
        assert!(number(Some(&json!({}))).is_nan());
    }

    #[test]
    fn formatting() {
        assert_eq!(num(2.0).to_string(), "2");
        assert_eq!(num(-0.0).to_string(), "0");
        assert_eq!(num(0.1).to_string(), "0.1");
        assert_eq!(number_to_string(2.5), "2.5");
        assert_eq!(number_to_string(1e-7), "1e-7");
        assert_eq!(number_to_string(1.5e21), "1.5e+21");
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(0.3, 2), "0.30");
        assert_eq!(to_fixed(-0.004, 2), "-0.00");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(9.999, 2), "10.00");
    }
}
