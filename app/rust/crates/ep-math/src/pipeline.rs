//! Port of public/edit/pipeline.js (render → applyGeometry + applyTone), with the parts of
//! geometry.js, advanced.js and filters.js it uses. The recipe is taken as already normalised
//! (normalizeRecipe is identity for the benchmark recipe).

use crate::jsm::{hypot2, js_round};
use crate::Img;
use std::f64::consts::PI;

const C_WARMTH: f64 = 0.22;
const C_TINT: f64 = 0.16;
const C_BRIGHTNESS: f64 = 0.85;
const C_CONTRAST: f64 = 0.9;
const C_WHITE: f64 = 0.22;
const C_BLACK: f64 = 0.12;
const C_HIGHLIGHTS: f64 = 0.55;
const C_SHADOWS: f64 = 0.75;
const C_HDR: f64 = 0.6;
const C_SAT_UP: f64 = 0.85;
const C_SAT_DOWN: f64 = 1.0;
const C_SKIN: f64 = 0.6;
const C_BLUE: f64 = 0.7;
const C_POP: f64 = 1.4;
const C_POP_VIB: f64 = 0.15;
const C_VIGNETTE: f64 = 0.65;
const C_BASE_RADIUS: f64 = 0.035;
const C_DETAIL_RADIUS: f64 = 0.006;
const MAX_CHROMA_GAIN: f64 = 2.5;
const LUT_SIZE: usize = 4096;

// ---- Recipe --------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
pub struct Adjust {
    pub hdr: f64,
    pub brightness: f64,
    pub contrast: f64,
    pub white_point: f64,
    pub highlights: f64,
    pub shadows: f64,
    pub black_point: f64,
    pub saturation: f64,
    pub warmth: f64,
    pub tint: f64,
    pub skin_tone: f64,
    pub blue_tone: f64,
    pub pop: f64,
    pub vignette: f64,
}

pub struct Split {
    pub shadows: [f64; 3],
    pub highlights: [f64; 3],
    pub amount: f64,
}

pub struct Filter {
    /// (key, value) in ADJUST_KEYS order
    pub adjust: Vec<(&'static str, f64)>,
    pub mono: bool,
    pub split: Option<Split>,
}

#[derive(Clone, Copy, Default)]
pub struct Geometry {
    pub rotate90: u32,
    pub angle: f64,
    /// Normalised crop (geometry.js `crop`): centre and size as fractions of the rotated image
    pub crop: Option<Crop>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Crop {
    pub cx: f64,
    pub cy: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Copy)]
pub struct Hsl {
    pub h: f64,
    pub s: f64,
    pub l: f64,
}

pub struct Advanced {
    pub exposure: f64,
    pub clarity: f64,
    pub dehaze: f64,
    pub in_black: f64,
    pub in_white: f64,
    pub gamma: f64,
    pub out_black: f64,
    pub out_white: f64,
    pub curves: [Vec<[f64; 2]>; 4], // rgb, r, g, b
    pub hsl: [Hsl; 8],             // HSL_BANDS order
    pub grading: [(f64, f64); 3],  // (hue, sat) shadows, midtones, highlights
    pub balance: f64,
    pub blending: f64,
    pub sharpen_amount: f64,
    pub sharpen_radius: f64,
    pub noise: f64,
    pub grain: f64,
    pub vig_amount: f64,
    pub vig_midpoint: f64,
    pub vig_roundness: f64,
    pub vig_feather: f64,
}

pub struct Recipe {
    pub geometry: Geometry,
    pub adjust: Adjust,
    pub filter: Option<Filter>,
    pub filter_strength: f64,
    pub advanced: Advanced,
    pub tools: crate::tools::Tools,
}

const HSL_CENTRES: [f64; 8] = [0.0, 30.0, 60.0, 120.0, 180.0, 220.0, 270.0, 315.0];

fn adjust_slot<'a>(a: &'a mut Adjust, key: &str) -> &'a mut f64 {
    match key {
        "hdr" => &mut a.hdr,
        "brightness" => &mut a.brightness,
        "contrast" => &mut a.contrast,
        "whitePoint" => &mut a.white_point,
        "highlights" => &mut a.highlights,
        "shadows" => &mut a.shadows,
        "blackPoint" => &mut a.black_point,
        "saturation" => &mut a.saturation,
        "warmth" => &mut a.warmth,
        "tint" => &mut a.tint,
        "skinTone" => &mut a.skin_tone,
        "blueTone" => &mut a.blue_tone,
        "pop" => &mut a.pop,
        "vignette" => &mut a.vignette,
        _ => unreachable!("unknown adjust key {key}"),
    }
}

/// Effective adjust values: sliders plus the filter scaled by strength
fn effective_adjust(r: &Recipe) -> (Adjust, f64, Option<Split>) {
    let mut adjust = r.adjust;
    let Some(f) = &r.filter else { return (adjust, 0.0, None) };
    let strength = r.filter_strength;
    for &(key, v) in &f.adjust {
        if v != 0.0 {
            let lo: f64 = if key == "hdr" || key == "pop" || key == "vignette" { 0.0 } else { -1.0 };
            let slot = adjust_slot(&mut adjust, key);
            *slot = 1f64.min(lo.max(*slot + v * strength));
        }
    }
    let split = f.split.as_ref().map(|s| Split { shadows: s.shadows, highlights: s.highlights, amount: s.amount * strength });
    (adjust, if f.mono { strength } else { 0.0 }, split)
}

// ---- Geometry (geometry.js) ------------------------------------------------------------

const DEG: f64 = PI / 180.0;

#[derive(Clone, Copy)]
struct Rect {
    cx: f64,
    cy: f64,
    w: f64,
    h: f64,
}

fn rotated_extent(w: f64, h: f64, angle: f64) -> (f64, f64) {
    let c = (angle * DEG).cos().abs();
    let s = (angle * DEG).sin().abs();
    (w * c + h * s, w * s + h * c)
}

fn max_rect_at(w: f64, h: f64, angle: f64, aspect: f64, cx: f64, cy: f64) -> (f64, f64) {
    let c = (angle * DEG).cos().abs();
    let s = (angle * DEG).sin().abs();
    let half_x = 0f64.max(cx.min(w - cx));
    let half_y = 0f64.max(cy.min(h - cy));
    let hh = ((2.0 * half_x) / (aspect * c + s)).min((2.0 * half_y) / (aspect * s + c));
    (aspect * hh, hh)
}

fn fits_inside(r: &Rect, w: f64, h: f64, angle: f64) -> bool {
    let eps = 0.5;
    let (bw, bh) = rotated_extent(r.w, r.h, angle);
    r.cx - bw / 2.0 >= -eps && r.cx + bw / 2.0 <= w + eps && r.cy - bh / 2.0 >= -eps && r.cy + bh / 2.0 <= h + eps
}

fn constrain_rect(rect: Rect, w: f64, h: f64, angle: f64) -> Rect {
    let mut out = rect;
    let (bw, bh) = rotated_extent(out.w, out.h, angle);
    if bw <= w {
        out.cx = out.cx.max(bw / 2.0).min(w - bw / 2.0);
    }
    if bh <= h {
        out.cy = out.cy.max(bh / 2.0).min(h - bh / 2.0);
    }
    if !fits_inside(&out, w, h, angle) {
        let (mw, _) = max_rect_at(w, h, angle, out.w / out.h, out.cx, out.cy);
        let scale = 1f64.min(mw / out.w);
        out.w *= scale;
        out.h *= scale;
    }
    out
}

/// (W, H, rect): the stored crop, or the largest centred rect at this angle, always constrained
fn effective_rect(g: &Geometry, w0: f64, h0: f64) -> (f64, f64, Rect) {
    let (w, h) = if g.rotate90 % 2 == 1 { (h0, w0) } else { (w0, h0) };
    let angle = g.angle;
    let rect = match g.crop {
        Some(c) => Rect { cx: c.cx * w, cy: c.cy * h, w: c.w * w, h: c.h * h },
        None => {
            let ratio = w / h;
            let (mw, mh) = max_rect_at(w, h, angle, ratio, w / 2.0, h / 2.0);
            Rect { cx: w / 2.0, cy: h / 2.0, w: mw, h: mh }
        }
    };
    (w, h, constrain_rect(rect, w, h, angle))
}

pub(crate) struct Mapping {
    w: f64,
    h: f64,
    rect: Rect,
    cos: f64,
    sin: f64,
    sx: f64,
    sy: f64,
    k: u32,
}

impl Mapping {
    pub(crate) fn new(g: &Geometry, w0: f64, h0: f64, out_w: usize, out_h: usize) -> Self {
        let (w, h, rect) = effective_rect(g, w0, h0);
        let angle = g.angle * DEG;
        Mapping { w, h, rect, cos: (-angle).cos(), sin: (-angle).sin(), sx: rect.w / out_w as f64, sy: rect.h / out_h as f64, k: g.rotate90 }
    }
    #[inline]
    pub(crate) fn map(&self, u: f64, v: f64) -> (f64, f64) {
        let dx = (u + 0.5) * self.sx - self.rect.w / 2.0;
        let dy = (v + 0.5) * self.sy - self.rect.h / 2.0;
        let x = self.rect.cx + dx * self.cos - dy * self.sin;
        let y = self.rect.cy + dx * self.sin + dy * self.cos;
        match self.k {
            0 => (x, y),
            1 => (y, self.w - x),
            2 => (self.w - x, self.h - y),
            _ => (self.h - y, x),
        }
    }
}

fn output_size(g: &Geometry, w0: f64, h0: f64) -> (usize, usize) {
    let (_, _, rect) = effective_rect(g, w0, h0);
    (1f64.max(js_round(rect.w)) as usize, 1f64.max(js_round(rect.h)) as usize)
}

// ---- Resampling ------------------------------------------------------------------------

#[inline]
fn sample_bilinear(img: &Img, x: f64, y: f64, out: &mut [f32], o: usize) {
    let (width, height) = (img.w, img.h);
    let data = &img.d;
    let fx = (x - 0.5).max(0.0).min((width - 1) as f64);
    let fy = (y - 0.5).max(0.0).min((height - 1) as f64);
    let x0 = fx.floor();
    let y0 = fy.floor();
    let (ax, ay) = (fx - x0, fy - y0);
    let (x0, y0) = (x0 as usize, y0 as usize);
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let i00 = (y0 * width + x0) * 3;
    let i10 = (y0 * width + x1) * 3;
    let i01 = (y1 * width + x0) * 3;
    let i11 = (y1 * width + x1) * 3;
    for c in 0..3 {
        let top = data[i00 + c] as f64 + (data[i10 + c] as f64 - data[i00 + c] as f64) * ax;
        let bottom = data[i01 + c] as f64 + (data[i11 + c] as f64 - data[i01 + c] as f64) * ax;
        out[o + c] = (top + (bottom - top) * ay) as f32;
    }
}

/// `resize` of pipeline.js: box-halving while shrinking ≥2×, then bilinear (a copy when the size is unchanged)
pub fn resize(img: &Img, width: usize, height: usize) -> Img {
    if img.w == width && img.h == height {
        return img.clone();
    }
    let mut shrunk: Option<Img> = None;
    loop {
        let src = shrunk.as_ref().unwrap_or(img);
        if !(src.w >= width * 2 && src.h >= height * 2) {
            break;
        }
        shrunk = Some(halve(src));
    }
    let src = shrunk.as_ref().unwrap_or(img);
    let sx = src.w as f64 / width as f64;
    let sy = src.h as f64 / height as f64;
    let mut out = vec![0f32; width * height * 3];
    for v in 0..height {
        for u in 0..width {
            sample_bilinear(src, (u as f64 + 0.5) * sx, (v as f64 + 0.5) * sy, &mut out, (v * width + u) * 3);
        }
    }
    Img { w: width, h: height, d: out }
}

/// `fromRGB`: interleaved RGB samples (8 or 16 bit) → 0..1 floats
pub fn from_rgb<T: Copy + Into<f64>>(buffer: &[T], width: usize, height: usize, max_value: f64) -> Img {
    let mut d = vec![0f32; width * height * 3];
    for (o, &v) in d.iter_mut().zip(buffer.iter()) {
        *o = (v.into() / max_value) as f32;
    }
    Img { w: width, h: height, d }
}

// Ordered 4×4 dither of toRGB8 (keeps skies free of banding in 8 bits)
const BAYER: [f64; 16] = {
    const ORDER: [f64; 16] = [0.0, 8.0, 2.0, 10.0, 12.0, 4.0, 14.0, 6.0, 3.0, 11.0, 1.0, 9.0, 15.0, 7.0, 13.0, 5.0];
    let mut out = [0f64; 16];
    let mut i = 0;
    while i < 16 {
        out[i] = (ORDER[i] + 0.5) / 16.0 - 0.5;
        i += 1;
    }
    out
};

/// `toRGB8`: dithered 8-bit RGB, exactly as the saved file and the browser preview round
pub fn to_rgb8(img: &Img) -> Vec<u8> {
    let mut out = vec![0u8; img.w * img.h * 3];
    let width = img.w;
    for p in 0..img.w * img.h {
        let x = p % width;
        let y = p / width;
        let dither = BAYER[(y & 3) * 4 + (x & 3)];
        for c in 0..3 {
            let v = js_round(img.d[p * 3 + c] as f64 * 255.0 + dither);
            out[p * 3 + c] = if v < 0.0 { 0 } else if v > 255.0 { 255 } else { v as u8 };
        }
    }
    out
}

fn halve(img: &Img) -> Img {
    let width = img.w / 2;
    let height = img.h / 2;
    let mut d = vec![0f32; width * height * 3];
    let s = &img.d;
    for y in 0..height {
        for x in 0..width {
            let a = ((2 * y) * img.w + 2 * x) * 3;
            let b = a + img.w * 3;
            let o = (y * width + x) * 3;
            for c in 0..3 {
                d[o + c] = ((s[a + c] as f64 + s[a + 3 + c] as f64 + s[b + c] as f64 + s[b + 3 + c] as f64) / 4.0) as f32;
            }
        }
    }
    Img { w: width, h: height, d }
}

fn apply_geometry(img: &Img, g: &Geometry) -> Img {
    let (w0, h0) = (img.w as f64, img.h as f64);
    let (width, height) = output_size(g, w0, h0);
    let map = Mapping::new(g, w0, h0, width, height);
    let mut out = vec![0f32; width * height * 3];
    let kx = img.w as f64 / w0;
    let ky = img.h as f64 / h0;
    let wh = (width * height) as f64;
    let ratio = ((w0 * h0) / wh).min((img.w * img.h) as f64 / wh);
    let mut scale = 1f64;
    let mut shrunk: Option<Img> = None;
    loop {
        let src = shrunk.as_ref().unwrap_or(img);
        if !(ratio / (scale * scale) >= 4.0 && src.w > 2 && src.h > 2) {
            break;
        }
        shrunk = Some(halve(src));
        scale *= 2.0;
    }
    let src = shrunk.as_ref().unwrap_or(img);
    let fx = (src.w as f64 / img.w as f64) * kx;
    let fy = (src.h as f64 / img.h as f64) * ky;
    for v in 0..height {
        for u in 0..width {
            let (px, py) = map.map(u as f64, v as f64);
            sample_bilinear(src, px * fx, py * fy, &mut out, (v * width + u) * 3);
        }
    }
    Img { w: width, h: height, d: out }
}

// ---- Single-channel filters -------------------------------------------------------------

pub fn blur_channel(src: &[f32], width: usize, height: usize, radius: f64) -> Vec<f32> {
    let r = 1f64.max(js_round(radius)) as usize;
    let mut a = src.to_vec();
    let mut b = vec![0f32; src.len()];
    for _ in 0..3 {
        box_h(&a, &mut b, width, height, r);
        box_v(&b, &mut a, width, height, r);
    }
    a
}

fn box_h(src: &[f32], dst: &mut [f32], width: usize, height: usize, r: usize) {
    let norm = 1.0 / (2 * r + 1) as f64;
    for y in 0..height {
        let row = y * width;
        let mut acc = src[row] as f64 * (r + 1) as f64;
        for x in 1..=r {
            acc += src[row + x.min(width - 1)] as f64;
        }
        for x in 0..width {
            dst[row + x] = (acc * norm) as f32;
            acc += src[row + (x + r + 1).min(width - 1)] as f64 - src[row + x.saturating_sub(r)] as f64;
        }
    }
}

fn box_v(src: &[f32], dst: &mut [f32], width: usize, height: usize, r: usize) {
    let norm = 1.0 / (2 * r + 1) as f64;
    for x in 0..width {
        let mut acc = src[x] as f64 * (r + 1) as f64;
        for y in 1..=r {
            acc += src[y.min(height - 1) * width + x] as f64;
        }
        for y in 0..height {
            dst[y * width + x] = (acc * norm) as f32;
            acc += src[(y + r + 1).min(height - 1) * width + x] as f64 - src[y.saturating_sub(r) * width + x] as f64;
        }
    }
}

pub fn luminance(img: &Img) -> Vec<f32> {
    let n = img.w * img.h;
    let d = &img.d;
    let mut l = vec![0f32; n];
    for p in 0..n {
        let j = p * 3;
        l[p] = (0.2126 * d[j] as f64 + 0.7152 * d[j + 1] as f64 + 0.0722 * d[j + 2] as f64) as f32;
    }
    l
}

#[inline]
fn smoothstep(a: f64, b: f64, x: f64) -> f64 {
    let t = 1f64.min(0f64.max((x - a) / (b - a)));
    t * t * (3.0 - 2.0 * t)
}

// ---- Tone curve -----------------------------------------------------------------------

fn build_tone_lut(a: &Adjust) -> Vec<f32> {
    let mut lut = vec![0f32; LUT_SIZE + 1];
    let b = a.brightness * C_BRIGHTNESS;
    let c = a.contrast * C_CONTRAST;
    let wp = a.white_point * C_WHITE;
    let bp = a.black_point * C_BLACK;
    let gamma = 2f64.powf(-b);
    for (i, slot) in lut.iter_mut().enumerate() {
        let mut v = i as f64 / LUT_SIZE as f64;
        v = if bp >= 0.0 { 0f64.max((v - bp) / (1.0 - bp)) } else { v * (1.0 + bp) - bp };
        v = if wp >= 0.0 { v / (1.0 - wp) } else { v * (1.0 + wp) };
        v = 1f64.min(0f64.max(v));
        v = v.max(0.0).powf(gamma);
        if c > 0.0 {
            v = if v < 0.5 { 0.5 * (2.0 * v).powf(1.0 + c) } else { 1.0 - 0.5 * (2.0 * (1.0 - v)).powf(1.0 + c) };
        } else if c < 0.0 {
            v = 0.5 + (v - 0.5) * (1.0 + c * 0.6);
        }
        *slot = 1f64.min(0f64.max(v)) as f32;
    }
    lut
}

#[inline]
fn apply_lut(lut: &[f32], v: f64) -> f64 {
    if v <= 0.0 {
        return lut[0] as f64;
    }
    if v >= 1.0 {
        return lut[LUT_SIZE] as f64;
    }
    let f = v * LUT_SIZE as f64;
    let fi = f.floor();
    let i = fi as usize;
    lut[i] as f64 + (lut[i + 1] as f64 - lut[i] as f64) * (f - fi)
}

fn hue_of(r: f64, g: f64, b: f64, max: f64, chroma: f64) -> f64 {
    let mut h = if max == r {
        ((g - b) / chroma) % 6.0
    } else if max == g {
        (b - r) / chroma + 2.0
    } else {
        (r - g) / chroma + 4.0
    };
    h *= 60.0;
    if h < 0.0 {
        h + 360.0
    } else {
        h
    }
}

#[inline]
fn band_weight(hue: f64, centre: f64, half_width: f64) -> f64 {
    let mut d = (hue - centre).abs();
    if d > 180.0 {
        d = 360.0 - d;
    }
    if d >= half_width {
        0.0
    } else {
        0.5 + 0.5 * ((PI * d) / half_width).cos()
    }
}

// ---- advanced.js ------------------------------------------------------------------------

fn apply_exposure(img: &mut Img, a: &Advanced) {
    if a.exposure == 0.0 {
        return;
    }
    let k = 2f64.powf(a.exposure / 2.2);
    for v in img.d.iter_mut() {
        *v = (*v as f64 * k) as f32;
    }
}

fn apply_clarity_dehaze(img: &mut Img, a: &Advanced) {
    let (width, height) = (img.w, img.h);
    let n = width * height;
    let diag = hypot2(width as f64, height as f64);
    if a.clarity != 0.0 {
        let l = luminance(img);
        let b = blur_channel(&l, width, height, diag * 0.02);
        let data = &mut img.d;
        for p in 0..n {
            let j = p * 3;
            let lp = l[p] as f64;
            let mid = 1.0 - (2.0 * lp - 1.0).abs();
            let d = (lp - b[p] as f64) * a.clarity * 1.6 * mid;
            data[j] = (data[j] as f64 + d) as f32;
            data[j + 1] = (data[j + 1] as f64 + d) as f32;
            data[j + 2] = (data[j + 2] as f64 + d) as f32;
        }
    }
    if a.dehaze != 0.0 {
        let mut dark = vec![0f32; n];
        {
            let data = &img.d;
            for p in 0..n {
                let j = p * 3;
                dark[p] = data[j].min(data[j + 1]).min(data[j + 2]);
            }
        }
        let veil = blur_channel(&dark, width, height, diag * 0.015);
        let air = 0.95;
        let k = a.dehaze * 0.85;
        let data = &mut img.d;
        for p in 0..n {
            let j = p * 3;
            let vp = veil[p] as f64;
            let t = 0.15f64.max(1.0 - k * vp);
            for c in 0..3 {
                let d = data[j + c] as f64;
                data[j + c] = (if k >= 0.0 { (d - air * (1.0 - t)) / t } else { d * (1.0 + k * 0.5) - k * 0.5 * air * vp }) as f32;
            }
        }
    }
}

fn curve_lut(points: &[[f64; 2]]) -> Vec<f32> {
    let mut pts: Vec<[f64; 2]> = vec![[0.0, 0.0]];
    pts.extend(points.iter().filter(|p| p[0] > 0.005 && p[0] < 0.995).copied());
    pts.push([1.0, 1.0]);
    for p in points {
        if p[0] <= 0.005 {
            pts[0] = [0.0, p[1]];
        }
        if p[0] >= 0.995 {
            let last = pts.len() - 1;
            pts[last] = [1.0, p[1]];
        }
    }
    let n = pts.len();
    let mut dx = Vec::with_capacity(n);
    let mut dy = Vec::with_capacity(n);
    for i in 0..n - 1 {
        dx.push(pts[i + 1][0] - pts[i][0]);
        dy.push((pts[i + 1][1] - pts[i][1]) / dx[i]);
    }
    let mut t = vec![0f64; n];
    t[0] = dy[0];
    t[n - 1] = dy[n - 2];
    for i in 1..n - 1 {
        t[i] = if dy[i - 1] * dy[i] <= 0.0 { 0.0 } else { (dy[i - 1] + dy[i]) / 2.0 };
    }
    for i in 0..n - 1 {
        if dy[i] == 0.0 {
            t[i] = 0.0;
            t[i + 1] = 0.0;
            continue;
        }
        let a = t[i] / dy[i];
        let b = t[i + 1] / dy[i];
        let s = a * a + b * b;
        if s > 9.0 {
            let k = 3.0 / s.sqrt();
            t[i] = k * a * dy[i];
            t[i + 1] = k * b * dy[i];
        }
    }
    let mut lut = vec![0f32; 1025];
    let mut seg = 0;
    for (k, slot) in lut.iter_mut().enumerate() {
        let x = k as f64 / 1024.0;
        while seg < n - 2 && x > pts[seg + 1][0] {
            seg += 1;
        }
        let h = dx[seg];
        let u = (x - pts[seg][0]) / h;
        let (u2, u3) = (u.powf(2.0), u.powf(3.0));
        let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
        let h10 = u3 - 2.0 * u2 + u;
        let h01 = -2.0 * u3 + 3.0 * u2;
        let h11 = u3 - u2;
        *slot = 1f64.min(0f64.max(h00 * pts[seg][1] + h10 * h * t[seg] + h01 * pts[seg + 1][1] + h11 * h * t[seg + 1])) as f32;
    }
    lut
}

#[inline]
fn lookup(lut: &[f32], v: f64) -> f64 {
    let f = 1f64.min(0f64.max(v)) * 1024.0;
    let fi = f.floor();
    let i = fi as usize;
    if i >= 1024 {
        lut[1024] as f64
    } else {
        lut[i] as f64 + (lut[i + 1] as f64 - lut[i] as f64) * (f - fi)
    }
}

fn apply_levels_curves(img: &mut Img, a: &Advanced) {
    let levels_active = a.in_black != 0.0 || a.in_white != 1.0 || a.gamma != 1.0 || a.out_black != 0.0 || a.out_white != 1.0;
    let curves_active = a.curves.iter().any(|c| !c.is_empty());
    if !levels_active && !curves_active {
        return;
    }
    let master = if a.curves[0].is_empty() { None } else { Some(curve_lut(&a.curves[0])) };
    let per: [Option<Vec<f32>>; 3] = [1, 2, 3].map(|c| if a.curves[c].is_empty() { None } else { Some(curve_lut(&a.curves[c])) });
    let span = 1e-3f64.max(a.in_white - a.in_black);
    let level = |v: f64| a.out_black + (a.out_white - a.out_black) * (1f64.min(0f64.max((v - a.in_black) / span))).powf(1.0 / a.gamma);
    for (j, slot) in img.d.iter_mut().enumerate() {
        let mut v = if levels_active { level(*slot as f64) } else { *slot as f64 };
        if let Some(m) = &master {
            v = lookup(m, v);
        }
        if let Some(c) = &per[j % 3] {
            v = lookup(c, v);
        }
        *slot = v as f32;
    }
}

#[inline]
fn rgb_to_hsl(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

#[inline]
fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (f64, f64, f64) {
    if s == 0.0 {
        return (l, l, l);
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |t: f64| {
        let t = ((t % 1.0) + 1.0) % 1.0;
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 1.0 / 2.0 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    let hh = h / 360.0;
    (f(hh + 1.0 / 3.0), f(hh), f(hh - 1.0 / 3.0))
}

fn apply_colour(img: &mut Img, a: &Advanced) {
    let hsl_active = a.hsl.iter().any(|b| b.h != 0.0 || b.s != 0.0 || b.l != 0.0);
    let grading_active = a.grading.iter().any(|g| g.1 != 0.0);
    if !hsl_active && !grading_active {
        return;
    }
    let tints: [[f64; 3]; 3] = a.grading.map(|(hue, sat)| {
        let (cr, cg, cb) = hsl_to_rgb(hue, 1.0, 0.5);
        let lum = 0.2126 * cr + 0.7152 * cg + 0.0722 * cb;
        [(cr - lum) * sat * 0.18, (cg - lum) * sat * 0.18, (cb - lum) * sat * 0.18]
    });
    let bal = a.balance * 0.25;
    let blend = 0.15 + a.blending * 0.35;
    let data = &mut img.d;
    let mut j = 0;
    while j < data.len() {
        let (mut r, mut g, mut b) = (data[j] as f64, data[j + 1] as f64, data[j + 2] as f64);
        if hsl_active {
            let (mut h, mut s, mut l) = rgb_to_hsl(1f64.min(0f64.max(r)), 1f64.min(0f64.max(g)), 1f64.min(0f64.max(b)));
            let (mut dh, mut ds, mut dl, mut wsum) = (0f64, 0f64, 0f64, 0f64);
            for (bi, band) in a.hsl.iter().enumerate() {
                let mut d = (h - HSL_CENTRES[bi]).abs();
                if d > 180.0 {
                    d = 360.0 - d;
                }
                let w = if d >= 45.0 { 0.0 } else { 0.5 + 0.5 * ((PI * d) / 45.0).cos() };
                if w == 0.0 {
                    continue;
                }
                dh += band.h * w;
                ds += band.s * w;
                dl += band.l * w;
                wsum += w;
            }
            if wsum != 0.0 {
                let chroma = 1f64.min(s * 3.0);
                h = (h + dh * 30.0 + 360.0) % 360.0;
                s = 1f64.min(0f64.max(s * (1.0 + ds)));
                l = 1f64.min(0f64.max(l + dl * 0.25 * chroma));
                (r, g, b) = hsl_to_rgb(h, s, l);
            }
        }
        if grading_active {
            let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let shadow = 1f64.min(0f64.max((0.5 - bal - lum) / blend + 0.5));
            let highlight = 1f64.min(0f64.max((lum - 0.5 - bal) / blend + 0.5));
            let mid = 0f64.max(1.0 - shadow - highlight);
            let w = [shadow, mid, highlight];
            for k in 0..3 {
                r += tints[k][0] * w[k];
                g += tints[k][1] * w[k];
                b += tints[k][2] * w[k];
            }
        }
        data[j] = r as f32;
        data[j + 1] = g as f32;
        data[j + 2] = b as f32;
        j += 3;
    }
}

fn apply_finish(img: &mut Img, a: &Advanced) {
    let (width, height) = (img.w, img.h);
    let n = width * height;
    let scale = hypot2(width as f64, height as f64) / 2500.0;
    if a.noise != 0.0 {
        let radius = 1f64.max(1.5 * scale);
        let blurred: Vec<Vec<f32>> = (0..3)
            .map(|c| {
                let ch: Vec<f32> = (0..n).map(|p| img.d[p * 3 + c]).collect();
                blur_channel(&ch, width, height, radius)
            })
            .collect();
        let l = luminance(img);
        let lb = blur_channel(&l, width, height, radius);
        let data = &mut img.d;
        for p in 0..n {
            let j = p * 3;
            let edge = 1f64.min((l[p] as f64 - lb[p] as f64).abs() * 12.0);
            let k = a.noise * (1.0 - edge) * 0.9;
            for c in 0..3 {
                let d = data[j + c] as f64;
                data[j + c] = (d + (blurred[c][p] as f64 - d) * k) as f32;
            }
        }
    }
    if a.sharpen_amount != 0.0 {
        let l = luminance(img);
        let b = blur_channel(&l, width, height, 1f64.max(a.sharpen_radius * scale));
        let data = &mut img.d;
        for p in 0..n {
            let j = p * 3;
            let d = (l[p] as f64 - b[p] as f64) * a.sharpen_amount * 2.0;
            data[j] = (data[j] as f64 + d) as f32;
            data[j + 1] = (data[j + 1] as f64 + d) as f32;
            data[j + 2] = (data[j + 2] as f64 + d) as f32;
        }
    }
    if a.vig_amount != 0.0 {
        let (cx, cy) = (width as f64 / 2.0, height as f64 / 2.0);
        let aspect = width as f64 / height as f64;
        let round = (a.vig_roundness + 1.0) / 2.0;
        let inner = 0.2 + a.vig_midpoint * 0.8;
        let soft = 0.05 + a.vig_feather * 0.9;
        let data = &mut img.d;
        for y in 0..height {
            for x in 0..width {
                let mut dx = (x as f64 + 0.5 - cx) / cx;
                let mut dy = (y as f64 + 0.5 - cy) / cy;
                dx *= 1.0 + (aspect - 1.0) * round * (if aspect > 1.0 { 1.0 } else { 0.0 });
                dy *= 1.0 + (1.0 / aspect - 1.0) * round * (if aspect < 1.0 { 1.0 } else { 0.0 });
                let r = hypot2(dx, dy) / std::f64::consts::SQRT_2 * 1.2;
                let t = 1f64.min(0f64.max((r - inner + soft / 2.0) / soft));
                let w = t * t * (3.0 - 2.0 * t) * a.vig_amount;
                let j = (y * width + x) * 3;
                for c in 0..3 {
                    let d = data[j + c] as f64;
                    data[j + c] = (if w > 0.0 { d * (1.0 - w * 0.8) } else { d + (1.0 - d) * -w * 0.8 }) as f32;
                }
            }
        }
    }
    if a.grain != 0.0 {
        let size = 1f64.max(js_round(scale * 1.5)) as usize;
        let data = &mut img.d;
        for y in 0..height {
            for x in 0..width {
                let gx = (x / size) as i64;
                let gy = (y / size) as i64;
                let mut h = (gx * 374761393 + gy * 668265263) as u32;
                h = (h ^ (h >> 13)).wrapping_mul(1274126177);
                let noise = (((h ^ (h >> 16)) as f64) / 4294967296.0 - 0.5) * a.grain * 0.12;
                let j = (y * width + x) * 3;
                data[j] = (data[j] as f64 + noise) as f32;
                data[j + 1] = (data[j + 1] as f64 + noise) as f32;
                data[j + 2] = (data[j + 2] as f64 + noise) as f32;
            }
        }
    }
}

// ---- applyTone / render -----------------------------------------------------------------

pub fn apply_tone(img: &mut Img, recipe: &Recipe) {
    apply_tone_with(img, recipe, None)
}

/// `applyTone(img, recipe, { masks, tools: applyTools })`: masks already in the image's geometry
pub fn apply_tone_with(img: &mut Img, recipe: &Recipe, masks: Option<&crate::tools::Masks>) {
    let (width, height) = (img.w, img.h);
    let n = width * height;
    let (adjust, mono, split) = effective_adjust(recipe);
    let diag = hypot2(width as f64, height as f64);

    // 1. White balance
    let warm = adjust.warmth * C_WARMTH;
    let tint = adjust.tint * C_TINT;
    if warm != 0.0 || tint != 0.0 {
        let gr = (1.0 + warm).powf(1.0 / 2.2);
        let gg = (1.0 - tint).powf(1.0 / 2.2);
        let gb = (1.0 - warm).powf(1.0 / 2.2);
        let norm = 1.0 / (0.2126 * gr + 0.7152 * gg + 0.0722 * gb);
        let (kr, kg, kb) = (gr * norm, gg * norm, gb * norm);
        let data = &mut img.d;
        let mut j = 0;
        while j < data.len() {
            data[j] = (data[j] as f64 * kr) as f32;
            data[j + 1] = (data[j + 1] as f64 * kg) as f32;
            data[j + 2] = (data[j + 2] as f64 * kb) as f32;
            j += 3;
        }
    }

    let adv = &recipe.advanced;
    apply_exposure(img, adv);

    // 2. Local tone
    if adjust.shadows != 0.0 || adjust.highlights != 0.0 || adjust.hdr != 0.0 {
        let l_plane = luminance(img);
        let b_plane = blur_channel(&l_plane, width, height, C_BASE_RADIUS * diag);
        let sh = adjust.shadows * C_SHADOWS;
        let hi = adjust.highlights * C_HIGHLIGHTS;
        let hdr = adjust.hdr * C_HDR;
        let data = &mut img.d;
        for p in 0..n {
            let j = p * 3;
            let l = l_plane[p] as f64;
            let base = (b_plane[p] as f64).max(1e-4);
            let mut target = l;
            let ws = 1.0 - smoothstep(0.0, 0.55, base);
            let wh = smoothstep(0.45, 1.0, base);
            if sh != 0.0 {
                target += if sh > 0.0 { sh * ws * ws * (1.0 - target) * 0.9 } else { sh * ws * target * 0.9 };
            }
            if hi != 0.0 {
                target += if hi > 0.0 { hi * wh * (1.0 - target) * 0.7 } else { hi * wh * wh * target * 0.6 };
            }
            if hdr != 0.0 {
                let detail = l / base;
                let compressed = base.powf(1.0 - 0.45 * hdr) * 0.45f64.powf(0.45 * hdr);
                target = target * (1.0 - hdr) + compressed * detail.powf(1.0 + 0.25 * hdr) * hdr;
            }
            let kc = if l > 1e-5 { (target / l).min(MAX_CHROMA_GAIN) } else { MAX_CHROMA_GAIN };
            data[j] = (target + (data[j] as f64 - l) * kc) as f32;
            data[j + 1] = (target + (data[j + 1] as f64 - l) * kc) as f32;
            data[j + 2] = (target + (data[j + 2] as f64 - l) * kc) as f32;
        }
    }

    apply_clarity_dehaze(img, adv);

    // 3. Global tone curve
    if adjust.brightness != 0.0 || adjust.contrast != 0.0 || adjust.white_point != 0.0 || adjust.black_point != 0.0 {
        let lut = build_tone_lut(&adjust);
        for v in img.d.iter_mut() {
            *v = apply_lut(&lut, *v as f64) as f32;
        }
    }

    // 4. Pop
    if adjust.pop != 0.0 {
        let l_plane = luminance(img);
        let b_plane = blur_channel(&l_plane, width, height, C_DETAIL_RADIUS * diag * 4.0);
        let amount = adjust.pop * C_POP;
        let data = &mut img.d;
        for p in 0..n {
            let j = p * 3;
            let l = l_plane[p] as f64;
            let midtone = 1.0 - (2.0 * l - 1.0).abs() * 0.7;
            let delta = (l - b_plane[p] as f64) * amount * midtone;
            data[j] = (data[j] as f64 + delta) as f32;
            data[j + 1] = (data[j + 1] as f64 + delta) as f32;
            data[j + 2] = (data[j + 2] as f64 + delta) as f32;
        }
    }

    // 5. Colour
    let sat = adjust.saturation;
    let vib = adjust.pop * C_POP_VIB;
    let skin = adjust.skin_tone * C_SKIN;
    let blue = adjust.blue_tone * C_BLUE;
    if sat != 0.0 || vib != 0.0 || skin != 0.0 || blue != 0.0 || mono != 0.0 || split.is_some() {
        let data = &mut img.d;
        let mut j = 0;
        while j < data.len() {
            let (mut r, mut g, mut b) = (data[j] as f64, data[j + 1] as f64, data[j + 2] as f64);
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            let chroma = max - min;
            let mut factor = 1.0 + if sat > 0.0 { sat * C_SAT_UP } else { sat * C_SAT_DOWN };
            if vib != 0.0 {
                factor += vib * (1.0 - 1f64.min(chroma * 2.0));
            }
            if (skin != 0.0 || blue != 0.0) && chroma > 0.02 {
                let hue = hue_of(r, g, b, max, chroma);
                let sat_weight = 1f64.min(chroma * 4.0);
                if skin != 0.0 {
                    factor += skin * band_weight(hue, 25.0, 22.0) * sat_weight;
                }
                if blue != 0.0 {
                    factor += blue * band_weight(hue, 212.0, 32.0) * sat_weight;
                }
            }
            if factor != 1.0 {
                let mut f = factor;
                if f > 1.0 && chroma > 0.0 {
                    if max > l {
                        f = f.min((1.0 - l) / (max - l));
                    }
                    if min < l {
                        f = f.min(l / (l - min));
                    }
                    f = 1f64.max(f);
                }
                r = l + (r - l) * f;
                g = l + (g - l) * f;
                b = l + (b - l) * f;
            }
            if mono != 0.0 {
                r += (l - r) * mono;
                g += (l - g) * mono;
                b += (l - b) * mono;
            }
            if let Some(s) = &split {
                let t = smoothstep(0.1, 0.9, l);
                let a = s.amount;
                r += a * ((1.0 - t) * s.shadows[0] + t * s.highlights[0]);
                g += a * ((1.0 - t) * s.shadows[1] + t * s.highlights[1]);
                b += a * ((1.0 - t) * s.shadows[2] + t * s.highlights[2]);
            }
            data[j] = r as f32;
            data[j + 1] = g as f32;
            data[j + 2] = b as f32;
            j += 3;
        }
    }

    apply_levels_curves(img, adv);
    apply_colour(img, adv);

    // 6. Tools that need masks (sky, colour focus, portrait light, blur)
    if let Some(m) = masks {
        crate::tools::apply_tools(img, &recipe.tools, m);
    }

    // 7. Vignette
    if adjust.vignette != 0.0 {
        let amount = adjust.vignette * C_VIGNETTE;
        let cx = width as f64 / 2.0;
        let cy = height as f64 / 2.0;
        let data = &mut img.d;
        for y in 0..height {
            let dy = (y as f64 + 0.5 - cy) / cy;
            for x in 0..width {
                let dx = (x as f64 + 0.5 - cx) / cx;
                let r = ((dx * dx + dy * dy) / 2.0).sqrt();
                let k = 1.0 - amount * smoothstep(0.35, 1.05, r);
                let j = (y * width + x) * 3;
                data[j] = (data[j] as f64 * k) as f32;
                data[j + 1] = (data[j + 1] as f64 * k) as f32;
                data[j + 2] = (data[j + 2] as f64 * k) as f32;
            }
        }
    }

    apply_finish(img, adv);

    for v in img.d.iter_mut() {
        *v = if *v < 0.0 {
            0.0
        } else if *v > 1.0 {
            1.0
        } else {
            *v
        };
    }
}

pub fn render(src: &Img, recipe: &Recipe) -> Img {
    render_with(src, recipe, None)
}

/// Full render with the Tools masks (upright source orientation, any resolution)
pub fn render_with(src: &Img, recipe: &Recipe, masks: Option<&crate::tools::Masks>) -> Img {
    let mut geometric = apply_geometry(src, &recipe.geometry);
    let moved = masks.map(|m| crate::tools::transform_masks(m, &recipe.geometry, src.w as f64, src.h as f64, geometric.w, geometric.h));
    apply_tone_with(&mut geometric, recipe, moved.as_ref());
    geometric
}
