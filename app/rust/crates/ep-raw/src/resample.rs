//! The two sharp operations the RAW code needs, without libvips: decoding a JPEG upright
//! (`autoOrient`) and resizing 8-bit RGB (`resize`, kernel lanczos3).
//!
//! The resize follows vips_resize per axis. Shrinking: an integer box pre-shrink that leaves a
//! residual of at least 2× (vips' default `gap`), then a lanczos3 reduction whose support widens
//! with the residual (centre convention). Enlarging: vips_affine with its bicubic (Catmull-Rom)
//! interpolator, whatever the kernel; measured against sharp 0.35.6 / libvips 8.18 its source
//! position is `i × in/out − 0.5`. libvips works in fixed point, so values differ from sharp's
//! by about ±1 (of 255; mean 0.1–0.25) when shrinking by a common factor or enlarging. For
//! fit 'cover' sharp's results differ more (mean 0.7–0.8, max 6), see `resize_rgb8`.

use std::path::Path;

/// Decodes an image file upright (EXIF orientation applied) as 8-bit RGB: (width, height, data)
pub fn decode_upright_rgb8(path: &Path) -> Result<(usize, usize, Vec<u8>), String> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(path).map_err(|e| e.to_string())?.with_guessed_format().map_err(|e| e.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    let rgb = img.into_rgb8();
    Ok((rgb.width() as usize, rgb.height() as usize, rgb.into_raw()))
}

fn lanczos3(x: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    if x.abs() >= 3.0 {
        return 0.0;
    }
    let px = std::f64::consts::PI * x;
    3.0 * px.sin() * (px / 3.0).sin() / (px * px)
}

/// One axis of 3-channel data: `len` samples per line, `lines` lines, `along` between
/// neighbours on the axis and `across` between lines
struct Axis {
    len: usize,
    lines: usize,
    along: usize,
    across: usize,
}

fn box_shrink(src: &[f64], w: usize, h: usize, k: usize, horizontal: bool) -> (Vec<f64>, usize, usize) {
    let (nw, nh) = if horizontal { (w / k, h) } else { (w, h / k) };
    let mut out = vec![0f64; nw * nh * 3];
    for y in 0..nh {
        for x in 0..nw {
            for c in 0..3 {
                let mut s = 0.0;
                for i in 0..k {
                    let (sx, sy) = if horizontal { (x * k + i, y) } else { (x, y * k + i) };
                    s += src[(sy * w + sx) * 3 + c];
                }
                out[(y * nw + x) * 3 + c] = (s / k as f64).round();
            }
        }
    }
    (out, nw, nh)
}

fn catmull_rom(x: f64) -> f64 {
    let x = x.abs();
    if x < 1.0 {
        1.5 * x * x * x - 2.5 * x * x + 1.0
    } else if x < 2.0 {
        -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
    } else {
        0.0
    }
}

/// One axis: `factor` input samples per output sample, `target` outputs
fn reduce(src: &[f64], w: usize, h: usize, target: usize, factor: f64, horizontal: bool) -> (Vec<f64>, usize, usize) {
    let a = if horizontal { Axis { len: w, lines: h, along: 3, across: w * 3 } } else { Axis { len: h, lines: w, along: w * 3, across: 3 } };
    let enlarge = factor < 1.0;
    let scale = factor.max(1.0);
    let support = if enlarge { 2.0 } else { 3.0 * scale };
    let (nw, nh) = if horizontal { (target, h) } else { (w, target) };
    let mut out = vec![0f64; nw * nh * 3];
    let out_axis = if horizontal { Axis { len: target, lines: h, along: 3, across: nw * 3 } } else { Axis { len: target, lines: w, along: nw * 3, across: 3 } };
    for i in 0..out_axis.len {
        let centre = if enlarge { i as f64 * factor - 0.5 } else { (i as f64 + 0.5) * factor - 0.5 };
        let lo = (centre - support).ceil() as i64;
        let hi = (centre + support).floor() as i64;
        let mut taps = Vec::with_capacity((hi - lo + 1).max(0) as usize);
        let mut sum = 0.0;
        for s in lo..=hi {
            let wgt = if enlarge { catmull_rom(s as f64 - centre) } else { lanczos3((s as f64 - centre) / scale) };
            if wgt != 0.0 {
                taps.push((s.clamp(0, a.len as i64 - 1) as usize, wgt));
                sum += wgt;
            }
        }
        for line in 0..a.lines {
            for c in 0..3 {
                let mut v = 0.0;
                for &(s, wgt) in &taps {
                    v += src[line * a.across + s * a.along + c] * wgt;
                }
                out[line * out_axis.across + i * out_axis.along + c] = v / sum;
            }
        }
    }
    (out, nw, nh)
}

/// Resizes by `fx`, `fy` input pixels per output pixel to `nw`×`nh`, in vips_resize's order
/// (integer box shrinks, then the vertical and the horizontal reduction), rounding to 8 bits
/// after every stage like libvips does on uchar images
fn resize_by(src: &[u8], w: usize, h: usize, fx: f64, fy: f64, nw: usize, nh: usize) -> Vec<u8> {
    let round = |d: Vec<f64>| -> Vec<f64> { d.into_iter().map(|v| v.round().clamp(0.0, 255.0)).collect() };
    let mut data: Vec<f64> = src.iter().map(|&v| v as f64).collect();
    let (mut cw, mut ch) = (w, h);
    let int_shrink = |f: f64| (f / 2.0).floor().max(1.0) as usize;
    let (kx, ky) = (int_shrink(fx), int_shrink(fy));
    if kx >= 2 {
        let (d, a, b) = box_shrink(&data, cw, ch, kx, true);
        (data, cw, ch) = (d, a, b);
    }
    if ky >= 2 {
        let (d, a, b) = box_shrink(&data, cw, ch, ky, false);
        (data, cw, ch) = (d, a, b);
    }
    let (rx, ry) = (fx / kx as f64, fy / ky as f64);
    if !(ch == nh && ry == 1.0) {
        let (d, a, b) = reduce(&data, cw, ch, nh, ry, false);
        (data, cw, ch) = (round(d), a, b);
    }
    if !(cw == nw && rx == 1.0) {
        let (d, _, _) = reduce(&data, cw, ch, nw, rx, true);
        data = round(d);
    }
    data.iter().map(|&v| v as u8).collect()
}

/// `sharp(rgb8, { raw }).resize(width, height, { fit: 'fill' })` (default kernel), 8-bit RGB out.
/// Also stands in for the default fit 'cover' where the aspect ratios agree to within a pixel
/// (buildBaseline): measured against sharp, per-axis factors match it better than emulating
/// cover's single factor (mean |diff| 0.7 vs 1.3 of 255 on 360×480 → 320×427)
pub fn resize_rgb8(src: &[u8], w: usize, h: usize, nw: usize, nh: usize) -> Vec<u8> {
    if w == nw && h == nh {
        return src.to_vec();
    }
    resize_by(src, w, h, w as f64 / nw as f64, h as f64 / nh as f64, nw, nh)
}
