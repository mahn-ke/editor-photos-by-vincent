//! JavaScript Math semantics where they differ from Rust's std.

/// Math.round: halves round towards +∞; results in [-0.5, 0) are -0
#[inline]
pub fn js_round(x: f64) -> f64 {
    let f = x.floor();
    let r = if x - f >= 0.5 { f + 1.0 } else { f };
    if r == 0.0 && x < 0.0 {
        -0.0
    } else {
        r
    }
}

/// V8's Math.hypot (builtins/math.tq): normalise by the largest value, Kahan-sum the squares
#[inline]
fn hypot_n<const N: usize>(vals: [f64; N]) -> f64 {
    let mut abs = [0f64; N];
    let mut max = 0f64;
    let mut nan = false;
    for i in 0..N {
        if vals[i].is_nan() {
            nan = true;
        } else {
            abs[i] = vals[i].abs();
            if abs[i] > max {
                max = abs[i];
            }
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
    for a in abs {
        let n = a / max;
        let summand = n * n - comp;
        let prelim = sum + summand;
        comp = (prelim - sum) - summand;
        sum = prelim;
    }
    sum.sqrt() * max
}

#[inline]
pub fn hypot2(a: f64, b: f64) -> f64 {
    hypot_n([a, b])
}

#[inline]
pub fn hypot3(a: f64, b: f64, c: f64) -> f64 {
    hypot_n([a, b, c])
}
