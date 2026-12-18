//! Aligning a developed RAW to the camera JPEG and fitting the baseline and the sharpening
//! (raw.js: warpInto, boxShrink, buildBaseline, fitSharpen, centreRegion, fitDetail).

use crate::raw::{self, Alignment, Baseline, SharpenFit};
use crate::resample;
use crate::Img;
use ep_math::jsm::js_round;
use std::path::Path;

/// Above this median colour error (ΔE-like, ×100) the RAW is not used
pub const MAX_DELTA_E: f64 = 6.0;
/// À-trous scales of the camera-detail transfer (1–16 px)
pub const DETAIL_SCALES: usize = 5;
/// Largest per-band sharpening gain
pub const MAX_SHARPEN: f64 = 1.5;
const SHARPEN_SCALES: usize = 5;

fn linear_to_srgb(v: f64) -> f64 {
    if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.max(0.0).powf(1.0 / 2.4) - 0.055
    }
}

/// Resamples the developed image into the JPEG's frame given scale and offset
fn warp_into(dev: &Img, scale: f64, off_x: f64, off_y: f64, w: usize, h: usize) -> Vec<f32> {
    let mut out = vec![0f32; w * h * 3];
    let (dw, dh) = (dev.w as f64, dev.h as f64);
    for y in 0..h {
        for x in 0..w {
            let sx = (dw - 1.0).min(0f64.max((x as f64 + off_x) * scale));
            let sy = (dh - 1.0).min(0f64.max((y as f64 + off_y) * scale));
            let (fx, fy) = (sx.floor(), sy.floor());
            let (ax, ay) = (sx - fx, sy - fy);
            let (x0, y0) = (fx as usize, fy as usize);
            let x1 = (dev.w - 1).min(x0 + 1);
            let y1 = (dev.h - 1).min(y0 + 1);
            for c in 0..3 {
                let g = |yy: usize, xx: usize| dev.d[(yy * dev.w + xx) * 3 + c] as f64;
                let top = g(y0, x0) + (g(y0, x1) - g(y0, x0)) * ax;
                let bottom = g(y1, x0) + (g(y1, x1) - g(y1, x0)) * ax;
                out[(y * w + x) * 3 + c] = (top + (bottom - top) * ay) as f32;
            }
        }
    }
    out
}

/// Area-average downscale by an integer factor
fn box_shrink(img: Img, k: usize) -> Img {
    if k <= 1 {
        return img;
    }
    let (w, h) = (img.w / k, img.h / k);
    let mut out = vec![0f32; w * h * 3];
    let n = (k * k) as f64;
    for y in 0..h {
        for x in 0..w {
            let (mut r, mut g, mut b) = (0f64, 0f64, 0f64);
            for yy in y * k..y * k + k {
                for xx in x * k..x * k + k {
                    let j = (yy * img.w + xx) * 3;
                    r += img.d[j] as f64;
                    g += img.d[j + 1] as f64;
                    b += img.d[j + 2] as f64;
                }
            }
            let d = (y * w + x) * 3;
            out[d] = (r / n) as f32;
            out[d + 1] = (g / n) as f32;
            out[d + 2] = (b / n) as f32;
        }
    }
    Img { w, h, d: out }
}

/// Aligns a developed RAW to the JPEG preview (8-bit RGB) and fits the baseline on 320 px wide
/// images; the result carries its `alignment`
pub fn build_baseline(source: &Img, jpeg_rgb8: &[u8], jpeg_width: usize, jpeg_height: usize) -> Baseline {
    const W: usize = 320;
    let jw = W;
    let jh = js_round((jpeg_height as f64 / jpeg_width as f64) * W as f64) as usize;
    let small = resample::resize_rgb8(jpeg_rgb8, jpeg_width, jpeg_height, jw, jh);
    let jpeg: Vec<f32> = small.iter().map(|&v| (v as f64 / 255.0) as f32).collect();
    let k = 1usize.max(source.w / jw);
    let shrunk;
    let dev: &Img = if k > 1 {
        shrunk = box_shrink(source.clone(), k);
        &shrunk
    } else {
        source
    };
    let base_scale = dev.w as f64 / jw as f64;
    let lum_all = raw::luminance_of(&dev.d, dev.w * dev.h);
    let mut sample: Vec<f32> = lum_all.iter().step_by(97).copied().collect();
    sample.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let norm = 0.8 / 1e-4f64.max(sample[(sample.len() as f64 * 0.98).floor() as usize] as f64);
    let b_lum = raw::luminance_of(&jpeg, jw * jh);
    struct Best {
        scale: f64,
        s: f64,
        off_x: f64,
        off_y: f64,
        confidence: f64,
    }
    let mut best: Option<Best> = None;
    let try_scale = |s: f64, best: &mut Option<Best>| {
        let scale = base_scale * s;
        let off_x = (dev.w as f64 / scale - jw as f64) / 2.0;
        let off_y = (dev.h as f64 / scale - jh as f64) / 2.0;
        let warped = warp_into(dev, scale, off_x, off_y, jw, jh);
        let encoded: Vec<f32> = warped.iter().map(|&v| 1f64.min(linear_to_srgb(v as f64 * norm)) as f32).collect();
        let a = raw::luminance_of(&encoded, jw * jh);
        let (dx, dy, confidence) = raw::phase_correlate(&a, &b_lum, jw, jh, 512);
        if best.as_ref().is_none_or(|b| confidence > b.confidence) {
            *best = Some(Best { scale, s, off_x: off_x + dx, off_y: off_y + dy, confidence });
        }
    };
    for s in [1.0, 0.95, 0.9, 0.85, 0.8, 0.75, 0.7] {
        try_scale(s, &mut best);
    }
    for step in [0.02, 0.008, 0.003] {
        let centre = best.as_ref().unwrap().s;
        for d in [-2.0, -1.0, 1.0, 2.0] {
            try_scale(centre + d * step, &mut best);
        }
    }
    let best = best.unwrap();
    let lin = warp_into(dev, best.scale, best.off_x, best.off_y, jw, jh);
    let mut baseline = raw::fit_baseline(&lin, &jpeg, jw, jh);
    baseline.alignment = Some(Alignment {
        scale: best.scale / base_scale,
        dx: best.off_x * best.scale / dev.w as f64,
        dy: best.off_y * best.scale / dev.h as f64,
        confidence: js_round(best.confidence * 100.0) / 100.0,
    });
    baseline
}

/// Result of fitting the sharpening (`fitSharpen` of raw.js)
#[derive(Clone, Debug, PartialEq)]
pub struct SharpenResult {
    pub gains: Vec<f64>,
    pub cores: Vec<f64>,
    pub detail: Vec<f64>,
    pub noise: f64,
}

#[derive(Clone, Copy)]
struct Block {
    bx: usize,
    by: usize,
}

const B: usize = 16;

fn energy(band: &[f32], w: usize, b: Block, f: &dyn Fn(f64) -> f64) -> f64 {
    let mut e = 0f64;
    for y in b.by * B..b.by * B + B {
        for x in b.bx * B..b.bx * B + B {
            let v = f(band[y * w + x] as f64);
            e += v * v;
        }
    }
    e / (B * B) as f64
}

fn rms(band: &[f32], w: usize, set: &[Block], f: &dyn Fn(f64) -> f64) -> f64 {
    (set.iter().fold(0f64, |sum, &b| sum + energy(band, w, b, f)) / set.len() as f64).sqrt()
}

fn sort_by_energy(blocks: &[Block], band: &[f32], w: usize, ascending: bool, keep: usize) -> Vec<Block> {
    let ident = |v: f64| v;
    let mut scored: Vec<(Block, f64)> = blocks.iter().map(|&b| (b, energy(band, w, b, &ident))).collect();
    scored.sort_by(|a, b| {
        let o = a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal);
        if ascending { o } else { o.reverse() }
    });
    scored.into_iter().take(keep).map(|(b, _)| b).collect()
}

fn fit_sharpen_once(ours: &Img, jpeg: &Img, coring: f64, fixed_cores: Option<&[f64]>) -> SharpenResult {
    let w = ours.w;
    let bo = raw::luma_bands(ours, SHARPEN_SCALES);
    let bj = raw::luma_bands(jpeg, SHARPEN_SCALES);
    let (bw, bh) = (ours.w / B, ours.h / B);
    let mut blocks = Vec::with_capacity(bw * bh);
    for by in 0..bh {
        for bx in 0..bw {
            blocks.push(Block { bx, by });
        }
    }
    let ident = |v: f64| v;
    let flat = sort_by_energy(&blocks, &bj[SHARPEN_SCALES - 1], w, true, 1usize.max((blocks.len() as f64 * 0.15).floor() as usize));
    let (mut gains, mut cores, mut detail) = (Vec::new(), Vec::new(), Vec::new());
    for k in 0..SHARPEN_SCALES {
        let t = match fixed_cores {
            Some(c) => c[k],
            None => coring * rms(&bo[k], w, &flat, &ident),
        };
        cores.push(t);
        let top = sort_by_energy(&blocks, &bj[k], w, false, 1usize.max((blocks.len() as f64 * 0.3).floor() as usize));
        let target = rms(&bj[k], w, &top, &ident);
        detail.push(js_round((rms(&bo[k], w, &top, &ident) / 1e-9f64.max(target)) * 100.0) / 100.0);
        let (mut lo, mut hi) = (-0.5f64, 5f64);
        for _ in 0..30 {
            let g = (lo + hi) / 2.0;
            if rms(&bo[k], w, &top, &|v| v + g * raw::core(v, t)) < target {
                lo = g;
            } else {
                hi = g;
            }
        }
        gains.push((lo + hi) / 2.0);
    }
    let noise = rms(&bo[0], w, &flat, &ident) / 1e-9f64.max(rms(&bj[0], w, &flat, &ident));
    SharpenResult { gains, cores, detail, noise: js_round(noise * 100.0) / 100.0 }
}

/// Fits per-band sharpening so `ours` gets the detail of `jpeg` (same size), refined by
/// applying and measuring again (`coring` 3, `iterations` 3 in raw.js)
pub fn fit_sharpen(ours: &Img, jpeg: &Img, coring: f64, iterations: usize) -> SharpenResult {
    let first = fit_sharpen_once(ours, jpeg, coring, None);
    let cores = first.cores.clone();
    let mut gains: Vec<f64> = first.gains.iter().map(|&g| MAX_SHARPEN.min(g)).collect();
    let zeros = vec![0f64; cores.len()];
    for _ in 1..iterations {
        let mut trial = ours.clone();
        raw::sharpen(&mut trial, &gains, &cores);
        let next = fit_sharpen_once(&trial, jpeg, coring, Some(&zeros));
        gains = gains.iter().enumerate().map(|(k, &g)| MAX_SHARPEN.min((-0.6f64).max((1.0 + g) * (1.0 + next.gains[k]) - 1.0))).collect();
    }
    SharpenResult {
        gains: gains.iter().map(|&g| js_round(g * 100.0) / 100.0).collect(),
        cores: cores.iter().map(|&t| js_round(t * 1e5) / 1e5).collect(),
        detail: first.detail,
        noise: first.noise,
    }
}

/// A size×size region from the centre of `img`, sampled every `scale` pixels (nearest)
pub fn centre_region(img: &Img, scale: f64, size: usize) -> Img {
    let mut out = vec![0f32; size * size * 3];
    let ox = img.w as f64 / 2.0 - (size as f64 / 2.0) * scale;
    let oy = img.h as f64 / 2.0 - (size as f64 / 2.0) * scale;
    for y in 0..size {
        let sy = ((img.h - 1) as f64).min(0f64.max(js_round(oy + y as f64 * scale))) as usize;
        for x in 0..size {
            let sx = ((img.w - 1) as f64).min(0f64.max(js_round(ox + x as f64 * scale))) as usize;
            let s = (sy * img.w + sx) * 3;
            let d = (y * size + x) * 3;
            out[d..d + 3].copy_from_slice(&img.d[s..s + 3]);
        }
    }
    Img { w: size, h: size, d: out }
}

/// Fits the sharpening of `crop` (developed, cropped to the JPEG's framing) to the camera JPEG
/// at full resolution, on the central ≤1024² region
pub fn fit_detail(crop: &Img, baseline: &Baseline, jpeg_file: &Path) -> Result<SharpenResult, String> {
    let (jw, jh, data) = resample::decode_upright_rgb8(jpeg_file)?;
    Ok(fit_detail_pixels(crop, baseline, jw, jh, &data))
}

/// `fitDetail` on already decoded, upright 8-bit camera JPEG pixels
pub fn fit_detail_pixels(crop: &Img, baseline: &Baseline, jw: usize, jh: usize, rgb8: &[u8]) -> SharpenResult {
    let size = 1024.min(jw).min(jh);
    let (left, top) = ((jw - size) / 2, (jh - size) / 2);
    let mut cam = Img { w: size, h: size, d: vec![0f32; size * size * 3] };
    for y in 0..size {
        for x in 0..size {
            let s = ((top + y) * jw + left + x) * 3;
            let d = (y * size + x) * 3;
            for c in 0..3 {
                cam.d[d + c] = (rgb8[s + c] as f64 / 255.0) as f32;
            }
        }
    }
    let ours = raw::apply_baseline(&centre_region(crop, crop.w as f64 / jw as f64, size), baseline, 0.0);
    fit_sharpen(&ours, &cam, 3.0, 3)
}

impl From<&SharpenResult> for SharpenFit {
    fn from(r: &SharpenResult) -> Self {
        SharpenFit { gains: r.gains.clone(), cores: r.cores.clone(), detail: r.detail.clone() }
    }
}
