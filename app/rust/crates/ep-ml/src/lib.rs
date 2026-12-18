//! CLIP grader, Tools masks and model downloads (port of app/src/ml/*.js).
//!
//! Everything here is blocking (ONNX Runtime inference, model downloads): the server calls it
//! from `spawn_blocking`. [`grader::Grader`] and [`masks::Masker`] are `Send + Sync`.

pub mod grader;
pub mod masks;
pub mod models;
mod session;

pub use ep_math::Img;

/// A JS number as JSON: integral values print without a fraction (`JSON.stringify(1)` is `1`,
/// not `1.0`), everything else in its shortest form; NaN/±∞ become `null` like JSON.stringify
pub fn jsnum(v: f64) -> serde_json::Value {
    if !v.is_finite() {
        return serde_json::Value::Null;
    }
    if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        return serde_json::Value::from(v as i64);
    }
    serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, serde_json::Value::Number)
}

/// V8's n-ary Math.hypot (normalise by the largest value, Kahan-sum the squares)
pub fn hypot(values: &[f64]) -> f64 {
    let mut max = 0f64;
    let mut nan = false;
    for v in values {
        if v.is_nan() {
            nan = true;
        } else if v.abs() > max {
            max = v.abs();
        }
    }
    if max == f64::INFINITY {
        return f64::INFINITY;
    }
    if nan {
        return f64::NAN;
    }
    if max == 0.0 {
        return 0.0;
    }
    let (mut sum, mut comp) = (0f64, 0f64);
    for v in values {
        let n = v.abs() / max;
        let summand = n * n - comp;
        let prelim = sum + summand;
        comp = (prelim - sum) - summand;
        sum = prelim;
    }
    sum.sqrt() * max
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_numbers_print_like_javascript() {
        assert_eq!(jsnum(1.0).to_string(), "1");
        assert_eq!(jsnum(-0.0).to_string(), "0");
        assert_eq!(jsnum(0.125).to_string(), "0.125");
        assert_eq!(jsnum(f64::NAN).to_string(), "null");
    }

    #[test]
    fn hypot_matches_the_two_and_three_argument_helpers() {
        assert_eq!(hypot(&[3.0, 4.0]), ep_math::jsm::hypot2(3.0, 4.0));
        assert_eq!(hypot(&[0.1, 0.2, 0.3]), ep_math::jsm::hypot3(0.1, 0.2, 0.3));
        assert_eq!(hypot(&[]), 0.0);
    }
}
