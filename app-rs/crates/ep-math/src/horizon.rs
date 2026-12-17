//! Tilt estimation from long near-level / near-plumb lines (port of public/edit/horizon.js).

use crate::jsm::{hypot2, js_round};
use crate::pipeline::{luminance, resize};
use crate::Img;

const RANGE: f64 = 10.0;
const STEP: f64 = 0.1;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tilt {
    pub angle: f64,
    pub confidence: f64,
}

fn edge_points(img: &Img) -> (Vec<f64>, Vec<f64>, f64) {
    let scale = 1f64.min(800.0 / img.w.max(img.h) as f64);
    let small = if scale < 1.0 { resize(img, js_round(img.w as f64 * scale) as usize, js_round(img.h as f64 * scale) as usize) } else { img.clone() };
    let (w, h) = (small.w, small.h);
    let l = luminance(&small);
    let at = |i: usize| l[i] as f64;
    let mut horizontal = Vec::new();
    let mut vertical = Vec::new();
    let (hw, hh) = (w as f64 / 2.0, h as f64 / 2.0);
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let i = y * w + x;
            let gx = (at(i - w + 1) + 2.0 * at(i + 1) + at(i + w + 1)) - (at(i - w - 1) + 2.0 * at(i - 1) + at(i + w - 1));
            let gy = (at(i + w - 1) + 2.0 * at(i + w) + at(i + w + 1)) - (at(i - w - 1) + 2.0 * at(i - w) + at(i - w + 1));
            let mag = hypot2(gx, gy);
            if mag < 0.25 {
                continue;
            }
            if gy.abs() > gx.abs() * 3.0 {
                horizontal.extend_from_slice(&[x as f64 - hw, y as f64 - hh, mag]);
            } else if gx.abs() > gy.abs() * 3.0 {
                vertical.extend_from_slice(&[-(y as f64 - hh), x as f64 - hw, mag]);
            }
        }
    }
    (horizontal, vertical, hypot2(w as f64, h as f64))
}

fn concentration(points: &[f64], tan: f64, offset: f64, bins: usize) -> f64 {
    let mut acc = vec![0f64; bins];
    for k in (0..points.len()).step_by(3) {
        let b = js_round(points[k + 1] - points[k] * tan) + offset;
        if b >= 0.0 && b < bins as f64 {
            acc[b as usize] += points[k + 2];
        }
    }
    acc.iter().map(|a| a * a).sum()
}

pub fn detect_tilt(img: &Img) -> Tilt {
    let (horizontal, vertical, size) = edge_points(img);
    // JS compares the flat arrays' lengths (3 numbers per point) with 60
    if horizontal.len() + vertical.len() < 60 {
        return Tilt { angle: 0.0, confidence: 0.0 };
    }
    let offset = size.ceil();
    let bins = (offset * 2.0 + 1.0) as usize;
    let n = js_round((2.0 * RANGE) / STEP) as usize + 1;
    let mut scores = vec![0f64; n];
    for (i, s) in scores.iter_mut().enumerate() {
        let tan = (((i as f64 * STEP - RANGE) * std::f64::consts::PI) / 180.0).tan();
        *s = concentration(&horizontal, tan, offset, bins) + 0.6 * concentration(&vertical, tan, offset, bins);
    }
    let mut peak = 0;
    for i in 1..n {
        if scores[i] > scores[peak] {
            peak = i;
        }
    }
    let mut sorted = scores.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = sorted[n / 2];
    let prominence = if median > 0.0 { scores[peak] / median - 1.0 } else { 0.0 };
    let confidence = 0f64.max(1f64.min(prominence / 1.5));
    let theta = peak as f64 * STEP - RANGE;
    let angle = js_round(-theta * 10.0) / 10.0;
    let angle = if angle == 0.0 || angle.is_nan() { 0.0 } else { angle };
    Tilt { angle, confidence: js_round(confidence * 100.0) / 100.0 }
}
