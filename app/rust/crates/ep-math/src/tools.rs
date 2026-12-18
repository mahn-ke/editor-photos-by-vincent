//! Mask-based tools: Sky, Color focus, Portrait light and Blur (port of public/edit/tools.js),
//! and `transformMasks` of pipeline.js. Masks are 0..1 per pixel; faces are boxes normalised
//! to the image.

use crate::jsm::{hypot2, js_round};
use crate::pipeline::{blur_channel, Geometry, Mapping};
use crate::Img;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sky {
    pub palette: SkyPalette,
    pub strength: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkyPalette {
    Vivid,
    Luminous,
    Radiant,
    Ember,
    Airy,
    Afterglow,
    Stormy,
}

pub const SKY_PALETTES: [&str; 7] = ["vivid", "luminous", "radiant", "ember", "airy", "afterglow", "stormy"];

impl SkyPalette {
    pub fn parse(name: &str) -> Option<SkyPalette> {
        Some(match name {
            "vivid" => SkyPalette::Vivid,
            "luminous" => SkyPalette::Luminous,
            "radiant" => SkyPalette::Radiant,
            "ember" => SkyPalette::Ember,
            "airy" => SkyPalette::Airy,
            "afterglow" => SkyPalette::Afterglow,
            "stormy" => SkyPalette::Stormy,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tools {
    pub sky: Sky,
    pub color_focus: f64,
    pub portrait_light: (f64, f64, f64), // x, y, strength
    pub blur: (f64, f64, f64),           // strength, focus x, focus y
}

impl Default for Tools {
    fn default() -> Self {
        Tools { sky: Sky { palette: SkyPalette::Vivid, strength: 0.0 }, color_focus: 0.0, portrait_light: (0.3, 0.25, 0.0), blur: (0.0, 0.5, 0.5) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Face {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub score: f64,
}

/// `{ width, height, sky?, subject?, depth?, faces }`
#[derive(Clone, Debug, Default)]
pub struct Masks {
    pub width: usize,
    pub height: usize,
    pub sky: Option<Vec<f32>>,
    pub subject: Option<Vec<f32>>,
    pub depth: Option<Vec<f32>>,
    pub faces: Vec<Face>,
}

struct Look {
    top: [f64; 3],
    bottom: [f64; 3],
    tint: f64,
    lum: f64,
    sat: f64,
    contrast: f64,
    scene: Option<[f64; 3]>,
}

fn look(p: SkyPalette) -> Look {
    match p {
        SkyPalette::Vivid => Look { top: [0.12, 0.32, 0.85], bottom: [0.45, 0.7, 0.98], tint: 0.18, lum: 0.97, sat: 1.45, contrast: 0.15, scene: None },
        SkyPalette::Luminous => Look { top: [0.35, 0.65, 0.98], bottom: [0.85, 0.95, 1.0], tint: 0.25, lum: 1.12, sat: 1.1, contrast: 0.0, scene: None },
        SkyPalette::Radiant => Look { top: [0.3, 0.45, 0.85], bottom: [1.0, 0.78, 0.45], tint: 0.35, lum: 1.05, sat: 1.25, contrast: 0.08, scene: Some([1.03, 1.0, 0.96]) },
        SkyPalette::Ember => Look { top: [0.45, 0.25, 0.45], bottom: [1.0, 0.48, 0.18], tint: 0.5, lum: 0.98, sat: 1.35, contrast: 0.1, scene: Some([1.06, 0.99, 0.93]) },
        SkyPalette::Airy => Look { top: [0.62, 0.78, 0.95], bottom: [0.9, 0.95, 1.0], tint: 0.35, lum: 1.15, sat: 0.8, contrast: -0.1, scene: Some([0.98, 1.0, 1.03]) },
        SkyPalette::Afterglow => Look { top: [0.38, 0.32, 0.7], bottom: [1.0, 0.62, 0.68], tint: 0.45, lum: 1.0, sat: 1.2, contrast: 0.05, scene: Some([1.03, 0.99, 1.0]) },
        SkyPalette::Stormy => Look { top: [0.22, 0.25, 0.32], bottom: [0.5, 0.53, 0.58], tint: 0.35, lum: 0.8, sat: 0.55, contrast: 0.3, scene: Some([0.97, 0.98, 1.0]) },
    }
}

#[inline]
fn clamp01(v: f64) -> f64 {
    if v < 0.0 {
        0.0
    } else if v > 1.0 {
        1.0
    } else {
        v
    }
}

/// `applyTools(img, recipe, masks)`, in place
pub fn apply_tools(img: &mut Img, t: &Tools, masks: &Masks) {
    let (width, height) = (img.w, img.h);
    let n = width * height;
    let data = &mut img.d;

    if t.sky.strength > 0.0 {
        if let Some(sky) = &masks.sky {
            let lk = look(t.sky.palette);
            let s0 = t.sky.strength;
            for p in 0..n {
                let j = p * 3;
                let y = (p / width) as f64 / height as f64;
                let m = sky[p] as f64 * s0;
                let scene_w = (1.0 - sky[p] as f64) * s0 * 0.5;
                if let Some(scene) = lk.scene {
                    if scene_w > 0.0 {
                        for c in 0..3 {
                            data[j + c] = (data[j + c] as f64 * (1.0 + (scene[c] - 1.0) * scene_w)) as f32;
                        }
                    }
                }
                if m <= 0.002 {
                    continue;
                }
                let (r, g, b) = (data[j] as f64, data[j + 1] as f64, data[j + 2] as f64);
                let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                let gy = 1f64.min(y * 1.6);
                for c in 0..3 {
                    let target = lk.top[c] + (lk.bottom[c] - lk.top[c]) * gy;
                    let mut v = data[j + c] as f64;
                    v = l + (v - l) * lk.sat;
                    v = 0.5 + (v - 0.5) * (1.0 + lk.contrast);
                    v *= lk.lum;
                    v = v * (1.0 - lk.tint) + target * (l * 1.2 + 0.2) * lk.tint;
                    let cur = data[j + c] as f64;
                    data[j + c] = (cur + (v - cur) * m) as f32;
                }
            }
        }
    }

    if t.color_focus > 0.0 && (masks.subject.is_some() || masks.depth.is_some()) {
        let s0 = t.color_focus;
        for p in 0..n {
            let j = p * 3;
            let keep = match (&masks.subject, &masks.depth) {
                (Some(s), _) => s[p] as f64,
                (None, Some(d)) => clamp01((d[p] as f64 - 0.55) * 4.0),
                _ => unreachable!(),
            };
            let w = (1.0 - keep) * s0;
            if w <= 0.0 {
                continue;
            }
            let l = 0.2126 * data[j] as f64 + 0.7152 * data[j + 1] as f64 + 0.0722 * data[j + 2] as f64;
            for c in 0..3 {
                let cur = data[j + c] as f64;
                data[j + c] = (cur + (l - cur) * w) as f32;
            }
        }
    }

    let (lx0, ly0, pl_strength) = t.portrait_light;
    if pl_strength > 0.0 && !masks.faces.is_empty() {
        let s0 = pl_strength;
        let lx = lx0 - 0.5;
        let ly = ly0 - 0.5;
        let mut gain = vec![0f32; n];
        for f in &masks.faces {
            let size = (f.w * width as f64).max(f.h * height as f64);
            let cx = (f.x + f.w / 2.0) * width as f64 + lx * size * 0.9;
            let cy = (f.y + f.h / 2.0) * height as f64 + ly * size * 0.9;
            let radius = size * 1.4;
            let x0 = 0f64.max((cx - radius * 2.0).floor());
            let x1 = (width as f64).min((cx + radius * 2.0).ceil());
            let y0 = 0f64.max((cy - radius * 2.0).floor());
            let y1 = (height as f64).min((cy + radius * 2.0).ceil());
            // NaN or empty ranges skip the face, as the JS loops do
            if !(x0 < x1 && y0 < y1) {
                continue;
            }
            for y in (y0 as usize)..(y1 as usize) {
                for x in (x0 as usize)..(x1 as usize) {
                    let d2 = ((x as f64 - cx).powi(2) + (y as f64 - cy).powi(2)) / (radius * radius);
                    let i = y * width + x;
                    gain[i] = (gain[i] as f64).max((-d2).exp()) as f32;
                }
            }
        }
        for p in 0..n {
            if gain[p] == 0.0 {
                continue;
            }
            let j = p * 3;
            let subject = masks.subject.as_ref().map_or(1.0, |s| 0.35 + 0.65 * s[p] as f64);
            let k = 1.0 + s0 * 0.55 * gain[p] as f64 * subject;
            data[j] = 1f64.min(data[j] as f64 * k * 1.01) as f32;
            data[j + 1] = 1f64.min(data[j + 1] as f64 * k) as f32;
            data[j + 2] = 1f64.min(data[j + 2] as f64 * k * 0.985) as f32;
        }
    }

    let (blur_strength, focus_x, focus_y) = t.blur;
    if blur_strength > 0.0 {
        if let Some(depth) = &masks.depth {
            let s0 = blur_strength;
            let fx = ((width - 1) as f64).min(0f64.max(js_round(focus_x * width as f64))) as usize;
            let fy = ((height - 1) as f64).min(0f64.max(js_round(focus_y * height as f64))) as usize;
            let focus_depth = depth[fy * width + fx] as f64;
            let diag = hypot2(width as f64, height as f64);
            let radii = [0.004, 0.011, 0.024].map(|r| 1f64.max(r * diag * s0));
            let channels: Vec<Vec<f32>> = (0..3).map(|c| (0..n).map(|p| data[p * 3 + c]).collect()).collect();
            let levels: Vec<Vec<Vec<f32>>> = radii.iter().map(|&r| channels.iter().map(|ch| blur_channel(ch, width, height, r)).collect()).collect();
            for p in 0..n {
                let j = p * 3;
                let mut amount = 1f64.min((depth[p] as f64 - focus_depth).abs() * 3.0);
                if let Some(s) = &masks.subject {
                    amount *= 1.0 - s[p] as f64 * 0.85;
                }
                let level = amount * 3.0;
                if level <= 0.02 {
                    continue;
                }
                let i = 2f64.min(level.floor()) as usize;
                let frac = 1f64.min(level - i as f64);
                for c in 0..3 {
                    let a = if i == 0 { channels[c][p] as f64 } else { levels[i - 1][c][p] as f64 };
                    let b = levels[i][c][p] as f64;
                    data[j + c] = (a + (b - a) * frac) as f32;
                }
            }
        }
    }
}

/// `transformMasks`: resamples masks into the output's geometry and maps face boxes forward
pub fn transform_masks(masks: &Masks, g: &Geometry, w0: f64, h0: f64, out_w: usize, out_h: usize) -> Masks {
    let map = Mapping::new(g, w0, h0, out_w, out_h);
    let (mw, mh) = (masks.width, masks.height);
    let resample = |src: &Vec<f32>| -> Vec<f32> {
        let mut dst = vec![0f32; out_w * out_h];
        for v in 0..out_h {
            for u in 0..out_w {
                let (px, py) = map.map(u as f64, v as f64);
                let x = ((mw - 1) as f64).min(0f64.max((px / w0) * mw as f64 - 0.5));
                let y = ((mh - 1) as f64).min(0f64.max((py / h0) * mh as f64 - 0.5));
                let (x0, y0) = (x.floor() as usize, y.floor() as usize);
                let x1 = (mw - 1).min(x0 + 1);
                let y1 = (mh - 1).min(y0 + 1);
                let (ax, ay) = (x - x0 as f64, y - y0 as f64);
                let at = |yy: usize, xx: usize| src[yy * mw + xx] as f64;
                let top = at(y0, x0) + (at(y0, x1) - at(y0, x0)) * ax;
                let bottom = at(y1, x0) + (at(y1, x1) - at(y1, x0)) * ax;
                dst[v * out_w + u] = (top + (bottom - top) * ay) as f32;
            }
        }
        dst
    };
    let mut out = Masks { width: out_w, height: out_h, ..Default::default() };
    out.sky = masks.sky.as_ref().map(resample);
    out.subject = masks.subject.as_ref().map(resample);
    out.depth = masks.depth.as_ref().map(resample);
    if !masks.faces.is_empty() {
        let o = map.map(0.0, 0.0);
        let ex = map.map(1.0, 0.0);
        let ey = map.map(0.0, 1.0);
        let (a, b, c, d) = (ex.0 - o.0, ey.0 - o.0, ex.1 - o.1, ey.1 - o.1);
        let det0 = a * d - b * c;
        let det = if det0 == 0.0 || det0.is_nan() { 1.0 } else { det0 };
        let forward = |x: f64, y: f64| {
            let (dx, dy) = (x - o.0, y - o.1);
            ((d * dx - b * dy) / det, (-c * dx + a * dy) / det)
        };
        let sq = det.abs().sqrt();
        let scale = if sq == 0.0 || sq.is_nan() { 1.0 } else { sq };
        let (ow, oh) = (out_w as f64, out_h as f64);
        out.faces = masks
            .faces
            .iter()
            .map(|f| {
                let (cx, cy) = forward((f.x + f.w / 2.0) * w0, (f.y + f.h / 2.0) * h0);
                let size = (f.w * w0).max(f.h * h0) / scale;
                Face { x: cx / ow - size / 2.0 / ow, y: cy / oh - size / 2.0 / oh, w: size / ow, h: size / oh, score: f.score }
            })
            .filter(|f| f.x + f.w > 0.0 && f.y + f.h > 0.0 && f.x < 1.0 && f.y < 1.0)
            .collect();
    }
    out
}
