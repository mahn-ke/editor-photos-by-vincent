//! The two jobs of raw-worker.js as blocking functions (run them off the async runtime, one at
//! a time: each needs about 1 GB at 12 MP).

use crate::dng;
use crate::fit as fitting;
use crate::raw::{self, Baseline};
use crate::resample;
use crate::Img;
use ep_math::jsm::js_round;
use ep_math::pipeline::resize;
use std::path::Path;

const PREVIEW_PIXELS: f64 = 1.6e6;

/// What `fit` returns: the baseline (with `alignment` and, given the camera JPEG, `sharpen`), the
/// size of the preview it wrote, and the size of the developed crop that matches the JPEG frame
#[derive(Clone, Debug)]
pub struct FitResult {
    pub baseline: Baseline,
    pub width: usize,
    pub height: usize,
    pub crop_width: usize,
    pub crop_height: usize,
    /// Log lines the JS worker posts (`RAW detail: …`)
    pub log: Vec<String>,
}

/// 16-bit sRGB pixels, interleaved RGB (the render worker's `{ width, height, depth: 16, buffer }`)
#[derive(Clone, Debug)]
pub struct Rgb16 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u16>,
}

/// Fits the baseline of `dng` against the camera JPEG's preview pixels (8-bit RGB) and writes the
/// aligned linear preview (raw little-endian Float32 RGB, ≤1.6 MP) to `preview_file`
pub fn fit(dng_file: &Path, jpeg_rgb8: &[u8], jpeg_w: usize, jpeg_h: usize, jpeg_file: Option<&Path>, preview_file: &Path) -> Result<FitResult, String> {
    let dev = dng::prepare_source(dng_file, dng::denoise_defaults().as_ref())?;
    fit_developed(dev, jpeg_rgb8, jpeg_w, jpeg_h, jpeg_file, preview_file)
}

/// `fit` after development (exposed for tests and benchmarks)
pub fn fit_developed(dev: Img, jpeg_rgb8: &[u8], jpeg_w: usize, jpeg_h: usize, jpeg_file: Option<&Path>, preview_file: &Path) -> Result<FitResult, String> {
    let mut baseline = fitting::build_baseline(&dev, jpeg_rgb8, jpeg_w, jpeg_h);
    let alignment = baseline.alignment.expect("build_baseline sets the alignment");
    let crop = dng::crop_for_baseline(dev, &alignment);
    let mut log = Vec::new();
    if let Some(jpeg_file) = jpeg_file {
        let r = fitting::fit_detail(&crop, &baseline, jpeg_file)?;
        let list = |v: &[f64]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join("/");
        log.push(format!("RAW detail: ours/camera {}, noise {}, sharpening {}", list(&r.detail), r.noise, list(&r.gains)));
        baseline.sharpen = Some((&r).into());
    }
    let scale = 1f64.min((PREVIEW_PIXELS / (crop.w * crop.h) as f64).sqrt());
    let small = resize(&crop, js_round(crop.w as f64 * scale) as usize, js_round(crop.h as f64 * scale) as usize);
    let mut bytes = Vec::with_capacity(small.d.len() * 4);
    for v in &small.d {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(preview_file, bytes).map_err(|e| format!("writing {}: {e}", preview_file.display()))?;
    Ok(FitResult { baseline, width: small.w, height: small.h, crop_width: crop.w, crop_height: crop.h, log })
}

/// 16-bit sRGB: the RAW with the camera look, cropped to the JPEG's framing and (given) size.
/// With the camera JPEG its fine detail replaces the RAW's; without it the fitted sharpening
/// stands in
pub fn render(dng_file: &Path, baseline: &Baseline, size: Option<(usize, usize)>, jpeg_file: Option<&Path>) -> Result<Rgb16, String> {
    let dev = dng::prepare_source(dng_file, dng::denoise_defaults().as_ref())?;
    Ok(render_developed(dev, baseline, size, jpeg_file))
}

/// `render` after development (exposed for tests and benchmarks)
pub fn render_developed(dev: Img, baseline: &Baseline, size: Option<(usize, usize)>, jpeg_file: Option<&Path>) -> Rgb16 {
    let alignment = baseline.alignment.unwrap_or(raw::Alignment { scale: 1.0, dx: 0.0, dy: 0.0, confidence: 0.0 });
    let mut look = dng::crop_for_baseline(dev, &alignment);
    raw::apply_baseline_in_place(&mut look, baseline, 0.0);
    if let Some((w, h)) = size {
        if w != look.w || h != look.h {
            // Within 1 %: crop or extend the edges instead of interpolating every pixel
            let close = (w as f64 / look.w as f64 - 1.0).abs() < 0.01 && (h as f64 / look.h as f64 - 1.0).abs() < 0.01;
            look = if close { fit_edges(&look, w, h) } else { resample_bilinear(&look, w, h) };
        }
    }
    let camera = jpeg_file.and_then(|f| camera_pixels(f, look.w, look.h));
    if let Some(camera) = camera {
        raw::transfer_detail(&mut look, &camera, fitting::DETAIL_SCALES);
    } else if let Some(s) = &baseline.sharpen {
        raw::sharpen(&mut look, &s.gains, &s.cores);
    }
    let data = look.d.iter().map(|&v| js_round(1f64.min(0f64.max(v as f64)) * 65535.0) as u16).collect();
    Rgb16 { width: look.w, height: look.h, data }
}

/// Bilinear resample of a float RGB image (the RAW crop is within 15 % of the JPEG's size)
pub fn resample_bilinear(img: &Img, w: usize, h: usize) -> Img {
    let mut out = vec![0f32; w * h * 3];
    let sx = img.w as f64 / w as f64;
    let sy = img.h as f64 / h as f64;
    for y in 0..h {
        let fy = ((img.h - 1) as f64).min(0f64.max((y as f64 + 0.5) * sy - 0.5));
        let y0 = fy.floor() as usize;
        let y1 = (img.h - 1).min(y0 + 1);
        let ay = fy - y0 as f64;
        for x in 0..w {
            let fx = ((img.w - 1) as f64).min(0f64.max((x as f64 + 0.5) * sx - 0.5));
            let x0 = fx.floor() as usize;
            let x1 = (img.w - 1).min(x0 + 1);
            let ax = fx - x0 as f64;
            for c in 0..3 {
                let a = img.d[(y0 * img.w + x0) * 3 + c] as f64;
                let b = img.d[(y0 * img.w + x1) * 3 + c] as f64;
                let d = img.d[(y1 * img.w + x0) * 3 + c] as f64;
                let e = img.d[(y1 * img.w + x1) * 3 + c] as f64;
                out[(y * w + x) * 3 + c] = ((a + (b - a) * ax) * (1.0 - ay) + (d + (e - d) * ax) * ay) as f32;
            }
        }
    }
    Img { w, h, d: out }
}

/// Same pixels, centred in a frame of w×h (cropped, or edge pixels repeated)
pub fn fit_edges(img: &Img, w: usize, h: usize) -> Img {
    let mut out = vec![0f32; w * h * 3];
    let ox = js_round((img.w as f64 - w as f64) / 2.0) as i64;
    let oy = js_round((img.h as f64 - h as f64) / 2.0) as i64;
    for y in 0..h {
        let sy = (y as i64 + oy).clamp(0, img.h as i64 - 1) as usize;
        for x in 0..w {
            let sx = (x as i64 + ox).clamp(0, img.w as i64 - 1) as usize;
            let s = (sy * img.w + sx) * 3;
            let d = (y * w + x) * 3;
            out[d..d + 3].copy_from_slice(&img.d[s..s + 3]);
        }
    }
    Img { w, h, d: out }
}

/// The camera JPEG upright at the render's size (0..1), or None when it cannot be read
pub fn camera_pixels(file: &Path, width: usize, height: usize) -> Option<Img> {
    let (w, h, data) = match resample::decode_upright_rgb8(file) {
        Ok(v) => v,
        Err(_) => return None,
    };
    let data = if w != width || h != height { resample::resize_rgb8(&data, w, h, width, height) } else { data };
    Some(Img { w: width, h: height, d: data.iter().map(|&v| (v as f64 / 255.0) as f32).collect() })
}
