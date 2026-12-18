//! The scenarios of app/test/raw-develop.test.js, same inputs and assertions.

use ep_raw::dng::{camera_to_srgb, clip_to_white, Tags};
use ep_raw::fit::{fit_sharpen, MAX_SHARPEN};
use ep_raw::raw::{denoise, noise_curve, sharpen, transfer_detail, DenoiseOpts};
use ep_raw::Img;
use serde_json::json;

/// The tests' LCG, in doubles exactly like JS (the product exceeds 2^53 and rounds)
struct Rng(f64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = (self.0 * 1103515245.0 + 12345.0) % 2147483648.0;
        self.0 / 2147483648.0
    }
}
fn rng(seed: u32) -> Rng {
    Rng(seed as f64)
}
fn gauss(r: &mut Rng) -> f64 {
    (-2.0 * 1e-9f64.max(r.next()).ln()).sqrt() * (2.0 * std::f64::consts::PI * r.next()).cos()
}

const DEFAULTS: DenoiseOpts = DenoiseOpts { luma: 3.0, chroma: 3.0, revert: 0.15, second: 1.0, levels: 5 };

fn tags(v: serde_json::Value) -> Tags {
    v.as_object().unwrap().clone()
}

fn apply(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

#[test]
fn camera_neutral_maps_to_srgb_white() {
    let t = tags(json!({
        "ColorMatrix1": "1.1648 -0.6376 0.0243 -0.3076 1.1736 0.1491 0.0019 0.1399 0.6466",
        "ColorMatrix2": "0.849 -0.2014 -0.1226 -0.585 1.4801 0.1018 -0.186 0.3981 0.4547",
        "ForwardMatrix1": "0.552 0.3075 0.1048 0.1175 0.9251 -0.0425 -0.0803 -0.5379 1.4432",
        "ForwardMatrix2": "0.6541 0.146 0.1642 0.2584 0.7849 -0.0433 0.0294 -0.4763 1.272",
        "CalibrationIlluminant1": 17, "CalibrationIlluminant2": 21, "AsShotNeutral": "0.5 1 0.7",
    }));
    let m = camera_to_srgb(&t).unwrap();
    let white = apply(&m.m, [0.5, 1.0, 0.7]);
    for v in white {
        assert!((v - white[1]).abs() < 0.02 * white[1], "neutral stays neutral: {white:?}");
    }
}

#[test]
fn noise_profile_denoising_removes_noise_and_keeps_edges_and_levels() {
    let (w, h) = (128usize, 64usize);
    let mut r = rng(7);
    let (s, o) = (1e-4f64, 1e-6f64);
    let mut clean = vec![0f32; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            for c in 0..3 {
                clean[(y * w + x) * 3 + c] = if x < w / 2 { 0.05 } else { 0.4 };
            }
        }
    }
    let noisy: Vec<f32> = clean.iter().map(|&v| 0f64.max(v as f64 + (s * v as f64 + o).sqrt() * gauss(&mut r)) as f32).collect();
    let mut img = Img { w, h, d: noisy.clone() };
    denoise(&mut img, [[s, o], [s, o], [s, o]], &DEFAULTS);
    let rms = |a: &[f32]| (a.iter().zip(&clean).map(|(&v, &c)| (v as f64 - c as f64).powi(2)).sum::<f64>() / a.len() as f64).sqrt();
    assert!(rms(&img.d) < rms(&noisy) * 0.5, "error {} vs noisy {}", rms(&img.d), rms(&noisy));
    let at = |x: usize, y: usize| img.d[(y * w + x) * 3 + 1] as f64;
    assert!((at(10, 30) - 0.05).abs() < 0.01 && (at(110, 30) - 0.4).abs() < 0.02, "levels kept");
    assert!(at(w / 2 + 2, 30) - at(w / 2 - 3, 30) > 0.3, "edge kept");
}

/// The image blended with its 3×3 box blur (`amount` of the blur), every channel from channel 0
fn blur(img: &Img, amount: f64) -> Img {
    let size = img.w;
    let mut out = Img { w: size, h: img.h, d: vec![0f32; img.d.len()] };
    for y in 0..img.h {
        for x in 0..size {
            let mut s = 0f64;
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let yy = (y as i64 + dy).clamp(0, img.h as i64 - 1) as usize;
                    let xx = (x as i64 + dx).clamp(0, size as i64 - 1) as usize;
                    s += img.d[(yy * size + xx) * 3] as f64;
                }
            }
            let i = (y * size + x) * 3;
            let v = (img.d[i] as f64 * (1.0 - amount) + (s / 9.0) * amount) as f32;
            out.d[i..i + 3].fill(v);
        }
    }
    out
}

#[test]
fn sharpening_is_fitted_so_a_softened_image_regains_the_reference_detail() {
    let size = 256usize;
    let mut r = rng(3);
    let mut reference = Img { w: size, h: size, d: vec![0f32; size * size * 3] };
    for y in 0..size {
        for x in 0..size {
            let v = 0.5 + 0.2 * (x as f64 / 2.1).sin() * (y as f64 / 3.3).cos() + 0.1 * (r.next() - 0.5);
            reference.d[(y * size + x) * 3..(y * size + x) * 3 + 3].fill(v as f32);
        }
    }
    let mut soft = blur(&reference, 0.6);
    let fit = fit_sharpen(&soft, &reference, 0.0, 3);
    assert!(fit.detail[0] < 0.8, "softened: {:?}", fit.detail);
    assert!(fit.gains[0] > 0.3, "fine detail is boosted: {:?}", fit.gains);
    sharpen(&mut soft, &fit.gains, &fit.cores);
    let after = fit_sharpen(&soft, &reference, 0.0, 3);
    assert!((after.detail[0] - 1.0).abs() < 0.15, "fine detail matches after sharpening: {:?}", after.detail);
}

#[test]
fn sharpening_is_capped_where_the_reference_has_far_more_detail() {
    let size = 256usize;
    let mut r = rng(5);
    let mut reference = Img { w: size, h: size, d: vec![0f32; size * size * 3] };
    for i in 0..size * size {
        let v = (0.5 + 0.3 * (r.next() - 0.5)) as f32;
        reference.d[i * 3..i * 3 + 3].fill(v);
    }
    let fit = fit_sharpen(&blur(&blur(&reference, 1.0), 1.0), &reference, 0.0, 3);
    assert!(fit.detail[0] < 0.5, "blurred: {:?}", fit.detail);
    for g in &fit.gains {
        assert!(*g <= MAX_SHARPEN, "gain within the cap: {:?}", fit.gains);
    }
}

#[test]
fn denoising_keeps_texture_that_stands_above_the_noise() {
    let (w, h) = (128usize, 128usize);
    let mut r = rng(11);
    let (s, o) = (1e-4f64, 1e-6f64);
    let sigma = (s * 0.2 + o).sqrt();
    let sign = |x: usize, y: usize| if ((x >> 1) + (y >> 1)) & 1 == 1 { 1.0 } else { -1.0 };
    let mut clean = vec![0f32; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            clean[(y * w + x) * 3..(y * w + x) * 3 + 3].fill((0.2 + sign(x, y) * 5.0 * sigma) as f32);
        }
    }
    let mut img = Img { w, h, d: clean.iter().map(|&v| 0f64.max(v as f64 + (s * v as f64 + o).sqrt() * gauss(&mut r)) as f32).collect() };
    denoise(&mut img, [[s, o], [s, o], [s, o]], &DEFAULTS);
    let (mut amp, mut err) = (0f64, 0f64);
    for y in 8..h - 8 {
        for x in 8..w - 8 {
            let i = (y * w + x) * 3 + 1;
            amp += sign(x, y) * (img.d[i] as f64 - 0.2);
            err += (img.d[i] as f64 - clean[i] as f64).powi(2);
        }
    }
    let n = ((w - 16) * (h - 16)) as f64;
    assert!(amp / n > 4.0 * sigma, "texture amplitude kept: {:.2}σ of 5σ", amp / n / sigma);
    assert!((err / n).sqrt() < 0.8 * sigma, "noise reduced: {:.2}σ", (err / n).sqrt() / sigma);
}

#[test]
fn the_noise_curve_measures_noise_per_brightness_not_texture() {
    let (w, h) = (256usize, 256usize);
    let mut r = rng(13);
    let mut plane = vec![0f32; w * h];
    let mut lum = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let dark = x < w / 2;
            lum[y * w + x] = if dark { 10.0 } else { 100.0 };
            plane[y * w + x] = (lum[y * w + x] as f64 + if dark { 0.5 } else { 2.0 } * gauss(&mut r) + if y < 32 { 20.0 * (x as f64).sin() } else { 0.0 }) as f32;
        }
    }
    let sigma = noise_curve(&plane, &lum, w, h);
    assert!((sigma.eval(10.0) - 0.5).abs() < 0.15 && (sigma.eval(100.0) - 2.0).abs() < 0.5, "σ(dark) {}, σ(bright) {}", sigma.eval(10.0), sigma.eval(100.0));
}

#[test]
fn clipped_highlights_stay_white_through_white_balance() {
    let t = tags(json!({
        "ColorMatrix1": "1.1648 -0.6376 0.0243 -0.3076 1.1736 0.1491 0.0019 0.1399 0.6466",
        "ForwardMatrix1": "0.552 0.3075 0.1048 0.1175 0.9251 -0.0425 -0.0803 -0.5379 1.4432",
        "CalibrationIlluminant1": 21, "AsShotNeutral": "0.5 1 0.7",
    }));
    let m = camera_to_srgb(&t).unwrap();
    let mut img = Img { w: 1, h: 1, d: vec![1.0, 1.0, 1.0] };
    clip_to_white(&mut img, &m.neutral);
    let rgb = apply(&m.m, [img.d[0] as f64, img.d[1] as f64, img.d[2] as f64]);
    for v in rgb {
        assert!((v - rgb[1]).abs() < 0.02 * rgb[1], "clipped white is neutral: {rgb:?}");
    }
}

#[test]
fn camera_detail_replaces_fine_detail_keeps_tone_colour_and_clipped_areas() {
    let (w, h) = (128usize, 128usize);
    let mut r = rng(17);
    let texture: Vec<f32> = (0..w * h).map(|_| (0.08 * (r.next() - 0.5)) as f32).collect();
    let mut jpeg = Img { w, h, d: vec![0f32; w * h * 3] };
    let mut ours = Img { w, h, d: vec![0f32; w * h * 3] };
    for y in 0..h {
        for x in 0..w {
            let p = y * w + x;
            let clipped = x >= 96;
            let jv = if clipped { 1.0 } else { (0.5 + texture[p] as f64) as f32 };
            jpeg.d[p * 3..p * 3 + 3].fill(jv);
            let ov = if clipped { 0.9 + texture[p] as f64 } else { 0.5 };
            ours.d[p * 3] = (ov + 0.05) as f32;
            ours.d[p * 3 + 1] = ov as f32;
            ours.d[p * 3 + 2] = (ov - 0.05) as f32;
        }
    }
    transfer_detail(&mut ours, &jpeg, 5);
    let (mut err, mut warm, mut kept, mut n, mut m) = (0f64, 0f64, 0f64, 0f64, 0f64);
    for y in 16..h - 16 {
        for x in 16..80 {
            let p = y * w + x;
            err += (ours.d[p * 3 + 1] as f64 - jpeg.d[p * 3 + 1] as f64).powi(2);
            warm += ours.d[p * 3] as f64 - ours.d[p * 3 + 2] as f64;
            n += 1.0;
        }
    }
    for y in 16..h - 16 {
        for x in 108..w - 4 {
            let p = y * w + x;
            kept += (ours.d[p * 3 + 1] as f64 - 0.9 - texture[p] as f64).powi(2);
            m += 1.0;
        }
    }
    assert!((err / n).sqrt() < 0.01, "JPEG detail taken: {}", (err / n).sqrt());
    assert!((warm / n - 0.1).abs() < 0.005, "colour stays the RAW's");
    assert!((kept / m).sqrt() < 0.005, "RAW detail kept where the JPEG is clipped: {}", (kept / m).sqrt());
}
