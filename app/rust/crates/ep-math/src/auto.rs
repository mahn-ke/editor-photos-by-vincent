//! Per-photo automatic edits from the photo's statistics (port of public/edit/auto.js).

use crate::jsm::js_round;
use crate::pipeline::luminance;
use crate::Img;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub p01: f64,
    pub p05: f64,
    pub p25: f64,
    pub p50: f64,
    pub p75: f64,
    pub p95: f64,
    pub p99: f64,
    pub clipped_high: f64,
    pub clipped_low: f64,
    pub saturation: f64,
    pub cast_rg: f64,
    pub cast_yb: f64,
}

pub fn measure(img: &Img) -> Stats {
    let l = luminance(img);
    let n = l.len();
    let mut hist = [0u32; 256];
    let (mut sat, mut rg, mut yb) = (0f64, 0f64, 0f64);
    let d = &img.d;
    for p in 0..n {
        let j = p * 3;
        let bin = js_round(l[p] as f64 * 255.0);
        let bin = if bin.is_nan() { 0.0 } else { 255f64.min(0f64.max(bin)) };
        hist[bin as usize] += 1;
        let (r, g, b) = (d[j] as f64, d[j + 1] as f64, d[j + 2] as f64);
        sat += r.max(g).max(b) - r.min(g).min(b);
        rg += r - g;
        yb += 0.5 * (r + g) - b;
    }
    let nf = n as f64;
    let percentile = |q: f64| {
        let mut acc = 0f64;
        let target = q * nf;
        for (i, &h) in hist.iter().enumerate() {
            acc += h as f64;
            if acc >= target {
                return i as f64 / 255.0;
            }
        }
        1.0
    };
    Stats {
        p01: percentile(0.01),
        p05: percentile(0.05),
        p25: percentile(0.25),
        p50: percentile(0.5),
        p75: percentile(0.75),
        p95: percentile(0.95),
        p99: percentile(0.99),
        clipped_high: hist[250..].iter().map(|&h| h as f64).sum::<f64>() / nf,
        clipped_low: hist[..4].iter().map(|&h| h as f64).sum::<f64>() / nf,
        saturation: sat / nf,
        cast_rg: rg / nf,
        cast_yb: yb / nf,
    }
}

fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    hi.min(lo.max(v))
}
fn r2(v: f64) -> f64 {
    js_round(v * 100.0) / 100.0
}

/// enhanceAdjust: (key, value) in the JS object's insertion order
pub fn enhance_adjust(s: &Stats) -> Vec<(&'static str, f64)> {
    let mut a = Vec::new();
    if s.p01 > 0.05 {
        a.push(("blackPoint", r2(clamp((s.p01 - 0.02) * 4.0, 0.0, 0.5))));
    }
    if s.p99 < 0.93 {
        a.push(("whitePoint", r2(clamp((0.97 - s.p99) * 2.5, 0.0, 0.5))));
    }
    if s.p25 < 0.22 {
        a.push(("shadows", r2(clamp((0.27 - s.p25) * 1.6, 0.0, 0.45))));
    }
    if s.clipped_high > 0.01 {
        a.push(("highlights", r2(-clamp(s.clipped_high * 8.0, 0.05, 0.4))));
    }
    let mid = 0.45 - s.p50;
    if mid.abs() > 0.05 {
        a.push(("brightness", r2(clamp(mid * 1.1, -0.3, 0.35))));
    }
    a.push(("pop", 0.15));
    if s.saturation < 0.18 {
        a.push(("saturation", r2(clamp((0.2 - s.saturation) * 1.2, 0.0, 0.15))));
    }
    a
}

fn set(list: &mut Vec<(&'static str, f64)>, key: &'static str, v: f64) {
    match list.iter_mut().find(|(k, _)| *k == key) {
        Some(e) => e.1 = v,
        None => list.push((key, v)),
    }
}

pub struct AutoRecipes {
    pub enhance: Vec<(&'static str, f64)>,
    pub dynamic: Vec<(&'static str, f64)>,
    pub warm: Vec<(&'static str, f64)>,
    pub cool: Vec<(&'static str, f64)>,
}

pub fn auto_recipes(s: &Stats) -> AutoRecipes {
    let enhance = enhance_adjust(s);
    let cast = clamp(-s.cast_yb * 1.5, -0.2, 0.2);
    let sat = enhance.iter().find(|(k, _)| *k == "saturation").map_or(0.0, |e| e.1);
    let mut dynamic = enhance.clone();
    set(&mut dynamic, "contrast", 0.25);
    set(&mut dynamic, "saturation", r2(sat + 0.25));
    set(&mut dynamic, "pop", 0.3);
    let mut warm = enhance.clone();
    set(&mut warm, "warmth", r2(0.3 + cast.max(0.0)));
    let mut cool = enhance.clone();
    set(&mut cool, "warmth", r2(-0.3 + cast.min(0.0)));
    AutoRecipes { enhance, dynamic, warm, cool }
}
