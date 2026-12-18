//! Port of the pure pixel math in editor-photos-by-vincent/app/src/raw.js.
//! Precision mirrors JS: Float32Array → Vec<f32>, every JS `number` → f64 (values are read
//! from f32 storage as f64, computed in f64 and rounded to f32 when stored).

// Index loops mirror the JS line by line (the bit-exactness of the port depends on the order of
// every operation), so they stay as they are
#![allow(clippy::needless_range_loop, clippy::too_many_arguments)]

use crate::jsm::{hypot2, hypot3, js_round};
use crate::Img;

const GRID_W: usize = 16;
const GRID_H: usize = 12;
const KNOTS: usize = 48;
const LBINS: usize = 8;

// ---- Gain maps, warp, gain table, orientation ---------------------------------------

pub struct GainMap {
    pub top: u32,
    pub left: u32,
    pub points_v: usize,
    pub points_h: usize,
    pub spacing_v: f64,
    pub spacing_h: f64,
    pub origin_v: f64,
    pub origin_h: f64,
    pub gains: Vec<f32>,
}

fn gain_at(m: &GainMap, u: f64, v: f64) -> f64 {
    let gy = ((m.points_v - 1) as f64).min(0f64.max((v - m.origin_v) / m.spacing_v));
    let gx = ((m.points_h - 1) as f64).min(0f64.max((u - m.origin_h) / m.spacing_h));
    let y0 = gy.floor() as usize;
    let x0 = gx.floor() as usize;
    let y1 = (m.points_v - 1).min(y0 + 1);
    let x1 = (m.points_h - 1).min(x0 + 1);
    let ay = gy - y0 as f64;
    let ax = gx - x0 as f64;
    let g = |y: usize, x: usize| m.gains[y * m.points_h + x] as f64;
    let top = g(y0, x0) + (g(y0, x1) - g(y0, x0)) * ax;
    let bottom = g(y1, x0) + (g(y1, x1) - g(y1, x0)) * ax;
    top + (bottom - top) * ay
}

pub fn apply_gain_maps(img: &mut Img, maps: &[GainMap]) {
    if maps.len() < 3 {
        return;
    }
    let mut by_phase: Vec<&GainMap> = maps.iter().collect();
    by_phase.sort_by_key(|m| (m.top % 2) * 2 + (m.left % 2)); // stable, like Array#sort
    let last = *by_phase.last().unwrap();
    let mut g_list = vec![by_phase[1]];
    if let Some(m) = by_phase.get(2) {
        g_list.push(m);
    }
    let channel_maps: [Vec<&GainMap>; 3] = [vec![by_phase[0]], g_list, vec![*by_phase.get(3).unwrap_or(&last)]];
    let (width, height) = (img.w, img.h);
    let data = &mut img.d;
    for y in 0..height {
        for x in 0..width {
            let u = (x as f64 + 0.5) / width as f64;
            let v = (y as f64 + 0.5) / height as f64;
            let j = (y * width + x) * 3;
            for c in 0..3 {
                let list = &channel_maps[c];
                let mut s = 0.0;
                for m in list {
                    s += gain_at(m, u, v);
                }
                let gain = s / list.len() as f64;
                data[j + c] = (data[j + c] as f64 * gain) as f32;
            }
        }
    }
}

pub struct Warp {
    pub kr: [f64; 4],
    pub kt: [f64; 2],
    pub cx: f64,
    pub cy: f64,
}

pub fn apply_warp(img: Img, warp: &Warp) -> Img {
    let (w, h) = (img.w, img.h);
    let (wf, hf) = (w as f64, h as f64);
    let cx = warp.cx * (wf - 1.0);
    let cy = warp.cy * (hf - 1.0);
    let m = hypot2(cx, cy).max(hypot2(wf - 1.0 - cx, cy)).max(hypot2(cx, hf - 1.0 - cy)).max(hypot2(wf - 1.0 - cx, hf - 1.0 - cy));
    let [k0, k1, k2, k3] = warp.kr;
    let [t0, t1] = warp.kt;
    let mut shift: f64 = 0.0;
    let mut r = 0.0f64;
    while r <= 1.0001 {
        let r2 = r * r;
        shift = shift.max(((k0 + r2 * (k1 + r2 * (k2 + r2 * k3)) - 1.0) * r * m).abs() + (t0.abs() + t1.abs()) * 3.0 * r2 * m);
        r += 0.05;
    }
    if shift < 0.5 {
        return img;
    }
    let data = &img.d;
    let mut out = vec![0f32; data.len()];
    for y in 0..h {
        let dy = (y as f64 - cy) / m;
        for x in 0..w {
            let dx = (x as f64 - cx) / m;
            let r2 = dx * dx + dy * dy;
            let f = k0 + r2 * (k1 + r2 * (k2 + r2 * k3));
            let sx = cx + m * (f * dx + 2.0 * t0 * dx * dy + t1 * (r2 + 2.0 * dx * dx));
            let sy = cy + m * (f * dy + 2.0 * t1 * dx * dy + t0 * (r2 + 2.0 * dy * dy));
            if sx < 0.0 || sy < 0.0 || sx > wf - 1.0 || sy > hf - 1.0 {
                continue;
            }
            let x0 = sx.floor() as usize;
            let y0 = sy.floor() as usize;
            let x1 = (w - 1).min(x0 + 1);
            let y1 = (h - 1).min(y0 + 1);
            let ax = sx - x0 as f64;
            let ay = sy - y0 as f64;
            let d = (y * w + x) * 3;
            for c in 0..3 {
                let a = data[(y0 * w + x0) * 3 + c] as f64;
                let b = data[(y0 * w + x1) * 3 + c] as f64;
                let e = data[(y1 * w + x0) * 3 + c] as f64;
                let g = data[(y1 * w + x1) * 3 + c] as f64;
                out[d + c] = ((a + (b - a) * ax) * (1.0 - ay) + (e + (g - e) * ax) * ay) as f32;
            }
        }
    }
    Img { w, h, d: out }
}

pub struct GainTable {
    pub points_v: usize,
    pub points_h: usize,
    pub spacing_v: f64,
    pub spacing_h: f64,
    pub origin_v: f64,
    pub origin_h: f64,
    pub points: usize,
    pub weights: [f64; 5],
    pub gains: Vec<f32>,
}

pub fn apply_gain_table(img: &mut Img, t: &GainTable, input_scale: f64) {
    let (w, h) = (img.w, img.h);
    let [wr, wg, wb, wmin, wmax] = t.weights;
    let (pv, ph, pts) = (t.points_v, t.points_h, t.points);
    let gains = &t.gains;
    let data = &mut img.d;
    for y in 0..h {
        let gy = ((pv - 1) as f64).min(0f64.max(((y as f64 + 0.5) / h as f64 - t.origin_v) / t.spacing_v));
        let y0 = ((pv - 2) as f64).min(gy.floor());
        let ay = gy - y0;
        let y0 = y0 as usize;
        for x in 0..w {
            let gx = ((ph - 1) as f64).min(0f64.max(((x as f64 + 0.5) / w as f64 - t.origin_h) / t.spacing_h));
            let x0 = ((ph - 2) as f64).min(gx.floor());
            let ax = gx - x0;
            let x0 = x0 as usize;
            let j = (y * w + x) * 3;
            let r = data[j] as f64;
            let g = data[j + 1] as f64;
            let b = data[j + 2] as f64;
            let mix = (wr * r + wg * g + wb * b + wmin * r.min(g).min(b) + wmax * r.max(g).max(b)) * input_scale;
            let tt = 1f64.min(0f64.max(mix)) * (pts - 1) as f64;
            let t0 = ((pts - 2) as f64).min(tt.floor());
            let at = tt - t0;
            let t0 = t0 as usize;
            let cell = |yy: usize, xx: usize| {
                let o = (yy * ph + xx) * pts + t0;
                gains[o] as f64 + (gains[o + 1] as f64 - gains[o] as f64) * at
            };
            let top = cell(y0, x0) + (cell(y0, x0 + 1) - cell(y0, x0)) * ax;
            let bottom = cell(y0 + 1, x0) + (cell(y0 + 1, x0 + 1) - cell(y0 + 1, x0)) * ax;
            let k = top + (bottom - top) * ay;
            data[j] = (r * k) as f32;
            data[j + 1] = (g * k) as f32;
            data[j + 2] = (b * k) as f32;
        }
    }
}

pub fn orient(img: Img, o: u32) -> Img {
    if ![3, 6, 8].contains(&o) {
        return img;
    }
    let (w, h) = (img.w, img.h);
    let (ow, oh) = if o == 3 { (w, h) } else { (h, w) };
    let data = &img.d;
    let mut out = vec![0f32; data.len()];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match o {
                3 => (w - 1 - x, h - 1 - y),
                6 => (h - 1 - y, x),
                _ => (y, w - 1 - x),
            };
            let s = (y * w + x) * 3;
            let d = (ny * ow + nx) * 3;
            out[d] = data[s];
            out[d + 1] = data[s + 1];
            out[d + 2] = data[s + 2];
        }
    }
    Img { w: ow, h: oh, d: out }
}

// ---- Noise reduction -----------------------------------------------------------------

#[inline]
fn mirror(i: isize, n: isize) -> isize {
    let mut i = i;
    if i < 0 {
        i = -i;
    }
    if i >= n {
        i = 2 * n - 2 - i;
    }
    (n - 1).min(0.max(i))
}

fn atrous_pass(src: &[f32], dst: &mut [f32], w: usize, h: usize, step: usize, horizontal: bool) {
    let (k0, k1, k2) = (0.375f64, 0.25f64, 0.0625f64);
    let (wi, hi, s) = (w as isize, h as isize, step as isize);
    if horizontal {
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let xi = x as isize;
                let inner = xi >= 2 * s && xi < wi - 2 * s;
                let (a, b, c, d) = if inner {
                    (xi - 2 * s, xi - s, xi + s, xi + 2 * s)
                } else {
                    (mirror(xi - 2 * s, wi), mirror(xi - s, wi), mirror(xi + s, wi), mirror(xi + 2 * s, wi))
                };
                let g = |i: isize| src[row + i as usize] as f64;
                dst[row + x] = (k0 * src[row + x] as f64 + k1 * (g(b) + g(c)) + k2 * (g(a) + g(d))) as f32;
            }
        }
    } else {
        for y in 0..h {
            let yi = y as isize;
            let a = mirror(yi - 2 * s, hi) as usize * w;
            let b = mirror(yi - s, hi) as usize * w;
            let c = mirror(yi + s, hi) as usize * w;
            let d = mirror(yi + 2 * s, hi) as usize * w;
            let row = y * w;
            for x in 0..w {
                dst[row + x] = (k0 * src[row + x] as f64
                    + k1 * (src[b + x] as f64 + src[c + x] as f64)
                    + k2 * (src[a + x] as f64 + src[d + x] as f64)) as f32;
            }
        }
    }
}

pub struct Plane {
    pub d: Vec<f32>,
    pub w: usize,
    pub h: usize,
}

pub fn downsample(src: &[f32], w: usize, h: usize) -> Plane {
    let dw = (w + 1) >> 1;
    let dh = (h + 1) >> 1;
    let (wi, hi) = (w as isize, h as isize);
    let mut tmp = vec![0f32; dw * h];
    let mut dst = vec![0f32; dw * dh];
    for y in 0..h {
        let row = y * w;
        let out = y * dw;
        for x in 0..dw {
            let c = 2 * x;
            let l = mirror(c as isize - 1, wi) as usize;
            let r = mirror(c as isize + 1, wi) as usize;
            tmp[out + x] = (0.25 * (src[row + l] as f64 + 2.0 * src[row + c] as f64 + src[row + r] as f64)) as f32;
        }
    }
    for y in 0..dh {
        let c = 2 * y;
        let a = mirror(c as isize - 1, hi) as usize * dw;
        let b = c * dw;
        let d = mirror(c as isize + 1, hi) as usize * dw;
        let out = y * dw;
        for x in 0..dw {
            dst[out + x] = (0.25 * (tmp[a + x] as f64 + 2.0 * tmp[b + x] as f64 + tmp[d + x] as f64)) as f32;
        }
    }
    Plane { d: dst, w: dw, h: dh }
}

fn add_correction(plane: &mut [f32], w: usize, h: usize, denoised: &[f32], down: &[f32], dw: usize, dh: usize) {
    for y in 0..h {
        let fy = y as f64 / 2.0;
        let y0 = ((dh - 1) as f64).min(fy.floor()) as usize;
        let y1 = (dh - 1).min(y0 + 1);
        let ty = fy - fy.floor();
        for x in 0..w {
            let fx = x as f64 / 2.0;
            let x0 = ((dw - 1) as f64).min(fx.floor()) as usize;
            let x1 = (dw - 1).min(x0 + 1);
            let tx = fx - fx.floor();
            let (i00, i01, i10, i11) = (y0 * dw + x0, y0 * dw + x1, y1 * dw + x0, y1 * dw + x1);
            let d00 = denoised[i00] as f64 - down[i00] as f64;
            let d01 = denoised[i01] as f64 - down[i01] as f64;
            let d10 = denoised[i10] as f64 - down[i10] as f64;
            let d11 = denoised[i11] as f64 - down[i11] as f64;
            let p = &mut plane[y * w + x];
            *p = (*p as f64 + ((d00 * (1.0 - tx) + d01 * tx) * (1.0 - ty) + (d10 * (1.0 - tx) + d11 * tx) * ty)) as f32;
        }
    }
}

/// Sigma filter on one plane. `variance`: noise variance as a function of the centre value.
pub fn sigma_filter<F: Fn(f64) -> f64>(src: &[f32], w: usize, h: usize, radius: usize, variance: F, revert: f64) -> Vec<f32> {
    let mut dst = vec![0f32; src.len()];
    let outlier = (radius + 1) as f64;
    let r = radius as isize;
    let mut offsets: Vec<(isize, isize)> = Vec::new();
    for dy in 0..=r {
        for dx in -r..=r {
            if dy > 0 || dx > 0 {
                offsets.push((dx, dy));
            }
        }
    }
    let (wi, hi) = (w as isize, h as isize);
    for y in 0..hi {
        let inner = y >= r && y < hi - r;
        for x in 0..wi {
            let fast = inner && x >= r && x < wi - r;
            let c = src[(y * wi + x) as usize] as f64;
            let vn = variance(c);
            let (mut s0, mut s1, mut n0, mut n1) = (0f64, 0f64, 0f64, 0f64);
            let mut take = |v: f64| {
                let d = (c - v) * (c - v);
                if d <= vn {
                    s0 += v;
                    n0 += 1.0;
                }
                if d <= 4.0 * vn {
                    s1 += v;
                    n1 += 1.0;
                }
            };
            for &(dx, dy) in &offsets {
                let (a, b) = if fast {
                    (src[((y + dy) * wi + x + dx) as usize] as f64, src[((y - dy) * wi + x - dx) as usize] as f64)
                } else {
                    (
                        src[(mirror(y + dy, hi) * wi + mirror(x + dx, wi)) as usize] as f64,
                        src[(mirror(y - dy, hi) * wi + mirror(x - dx, wi)) as usize] as f64,
                    )
                };
                if radius == 1 {
                    take(0.5 * (a + b));
                } else {
                    take(0.75 * a + 0.25 * b);
                    take(0.25 * a + 0.75 * b);
                }
            }
            if radius == 1 {
                n0 = 2.0 * n0 + 1.0;
                s0 = 2.0 * s0 + c;
                n1 = 2.0 * n1 + 1.0;
                s1 = 2.0 * s1 + c;
            } else {
                n0 += 1.0;
                s0 += c;
                n1 += 1.0;
                s1 += c;
            }
            let f = if n0 > outlier { s0 / n0 } else { s1 / n1 };
            dst[(y * wi + x) as usize] = (if revert != 0.0 { f + (c - f) * revert } else { f }) as f32;
        }
    }
    dst
}

pub fn sigma_filter_chroma<F: Fn(f64) -> f64>(lum: &[f32], u: &[f32], v: &[f32], w: usize, h: usize, radius: isize, step: isize, variance: F) -> (Vec<f32>, Vec<f32>) {
    let mut ou = vec![0f32; u.len()];
    let mut ov = vec![0f32; v.len()];
    let outlier = radius as f64;
    let (wi, hi) = (w as isize, h as isize);
    for y in 0..hi {
        for x in 0..wi {
            let i = (y * wi + x) as usize;
            let (cl, cu, cv) = (lum[i] as f64, u[i] as f64, v[i] as f64);
            let vn = variance(cl);
            let (mut su0, mut sv0, mut su1, mut sv1, mut n0, mut n1) = (cu, cv, cu, cv, 1f64, 1f64);
            for j in -radius..=radius {
                let yy = mirror(y + j * step, hi) * wi;
                for k in -radius..=radius {
                    if j == 0 && k == 0 {
                        continue;
                    }
                    let s = (yy + mirror(x + k * step, wi)) as usize;
                    let (us, vs) = (u[s] as f64, v[s] as f64);
                    let dl = cl - lum[s] as f64;
                    let du = cu - us;
                    let dv = cv - vs;
                    let d = dl * dl + du * du + dv * dv;
                    if d <= vn {
                        su0 += us;
                        sv0 += vs;
                        n0 += 1.0;
                    }
                    if d <= 4.0 * vn {
                        su1 += us;
                        sv1 += vs;
                        n1 += 1.0;
                    }
                }
            }
            let (su, sv, n) = if n0 > outlier { (su0, sv0, n0) } else { (su1, sv1, n1) };
            ou[i] = (su / n) as f32;
            ov[i] = (sv / n) as f32;
        }
    }
    (ou, ov)
}

/// Noise σ by brightness: piecewise-linear lookup through (brightness, σ) knots
pub struct NoiseCurve {
    knots: Vec<(f64, f64)>,
}

impl NoiseCurve {
    pub fn eval(&self, v: f64) -> f64 {
        let k = &self.knots;
        if k.is_empty() {
            return 1.0;
        }
        if v <= k[0].0 {
            return k[0].1;
        }
        for i in 1..k.len() {
            if v <= k[i].0 {
                let t = (v - k[i - 1].0) / 1e-9f64.max(k[i].0 - k[i - 1].0);
                return k[i - 1].1 + t * (k[i].1 - k[i - 1].1);
            }
        }
        k[k.len() - 1].1
    }
}

pub fn noise_curve(plane: &[f32], lum: &[f32], w: usize, h: usize) -> NoiseCurve {
    const B: usize = 16;
    let mut blocks: Vec<(f64, f64)> = Vec::new();
    let mut by = 0;
    while by + B <= h {
        let mut bx = 0;
        while bx + B <= w {
            let (mut e, mut m) = (0f64, 0f64);
            let mut y = by;
            while y < by + B {
                let mut x = bx;
                while x < bx + B {
                    let i = y * w + x;
                    let r = (plane[i] as f64 - plane[i + 1] as f64 - plane[i + w] as f64 + plane[i + w + 1] as f64) / 2.0;
                    e += r * r;
                    m += lum[i] as f64 + lum[i + 1] as f64 + lum[i + w] as f64 + lum[i + w + 1] as f64;
                    x += 2;
                }
                y += 2;
            }
            blocks.push((m / (B * B) as f64, (e / (B * B / 4) as f64).sqrt()));
            bx += B;
        }
        by += B;
    }
    if blocks.len() < 4 {
        return NoiseCurve { knots: Vec::new() };
    }
    blocks.sort_by(|p, q| p.0.partial_cmp(&q.0).unwrap());
    let groups = 1.max(8.min(blocks.len() / 32));
    let mut knots = Vec::with_capacity(groups);
    for g in 0..groups {
        let part = &blocks[g * blocks.len() / groups..(g + 1) * blocks.len() / groups];
        let mut rms: Vec<f64> = part.iter().map(|p| p.1).collect();
        rms.sort_by(|p, q| p.partial_cmp(q).unwrap());
        knots.push((part[part.len() >> 1].0, rms[(rms.len() as f64 * 0.2).floor() as usize]));
    }
    NoiseCurve { knots }
}

pub struct DenoiseOpts {
    pub luma: f64,
    pub chroma: f64,
    pub revert: f64,
    pub second: f64,
    pub levels: usize,
}

fn denoise_luma(plane: &[f32], w: usize, h: usize, level: usize, o: &DenoiseOpts) -> Vec<f32> {
    let mut y: Vec<f32> = plane.to_vec();
    if level + 1 < o.levels && w >= 32 && h >= 32 {
        let down = downsample(plane, w, h);
        let denoised = denoise_luma(&down.d, down.w, down.h, level + 1, o);
        add_correction(&mut y, w, h, &denoised, &down.d, down.w, down.h);
    }
    let sigma = noise_curve(plane, plane, w, h);
    let variance = |c: f64| {
        let s = o.luma * sigma.eval(c);
        s * s
    };
    let radius = if level == 0 { 1 } else { 2 };
    let first = sigma_filter(&y, w, h, radius, variance, 0.0);
    // The original passes `variance * o.second` (a function times a number = NaN), so the
    // second pass accepts no neighbour and copies its input; ported as-is
    let _ = o.second;
    let mut second = sigma_filter(&first, w, h, radius, |_| f64::NAN, 0.0);
    if level > 0 || o.revert == 0.0 {
        return second;
    }
    for i in 0..second.len() {
        second[i] = (second[i] as f64 + (y[i] as f64 - second[i] as f64) * o.revert) as f32;
    }
    second
}

#[allow(clippy::too_many_arguments)]
fn denoise_chroma(lum: &[f32], noisy: &[f32], u: &[f32], v: &[f32], w: usize, h: usize, level: usize, o: &DenoiseOpts) -> (Vec<f32>, Vec<f32>) {
    let mut cu = u.to_vec();
    let mut cv = v.to_vec();
    if level + 1 < o.levels && w >= 32 && h >= 32 {
        let dl = downsample(lum, w, h);
        let dn = downsample(noisy, w, h);
        let du = downsample(u, w, h);
        let dv = downsample(v, w, h);
        let (eu, ev) = denoise_chroma(&dl.d, &dn.d, &du.d, &dv.d, dl.w, dl.h, level + 1, o);
        add_correction(&mut cu, w, h, &eu, &du.d, du.w, du.h);
        add_correction(&mut cv, w, h, &ev, &dv.d, dv.w, dv.h);
    }
    let sigma = noise_curve(noisy, noisy, w, h);
    sigma_filter_chroma(lum, &cu, &cv, w, h, 2, 2, |l| {
        let s = o.chroma * sigma.eval(l);
        s * s
    })
}

pub fn denoise(img: &mut Img, profile: [[f64; 2]; 3], o: &DenoiseOpts) {
    let (w, h) = (img.w, img.h);
    let n = w * h;
    let inv_sqrt3 = 1.0 / 3f64.sqrt();
    let inv_sqrt2 = 1.0 / std::f64::consts::SQRT_2;
    let inv_sqrt6 = 1.0 / 6f64.sqrt();
    let [[s0, o0], [s1, o1], [s2, o2]] = profile;
    let gat = |x: f64, s: f64, off: f64| (2.0 / s) * (0f64.max(s * x + 0.375 * s * s + off)).sqrt();
    let mut p0 = vec![0f32; n];
    let mut p1 = vec![0f32; n];
    let mut p2 = vec![0f32; n];
    let data = &mut img.d;
    for p in 0..n {
        let j = p * 3;
        let r = gat(data[j] as f64, s0, o0);
        let g = gat(data[j + 1] as f64, s1, o1);
        let b = gat(data[j + 2] as f64, s2, o2);
        p0[p] = ((r + g + b) * inv_sqrt3) as f32;
        p1[p] = ((r - b) * inv_sqrt2) as f32;
        p2[p] = ((r - 2.0 * g + b) * inv_sqrt6) as f32;
    }
    let noisy = p0;
    let luma = if o.luma > 0.0 { denoise_luma(&noisy, w, h, 0, o) } else { noisy.clone() };
    if o.chroma > 0.0 {
        let (u, v) = denoise_chroma(&luma, &noisy, &p1, &p2, w, h, 0, o);
        p1 = u;
        p2 = v;
    }
    let inv = |v: f64, s: f64, off: f64| {
        let half = v * s / 2.0;
        0f64.max((half * half - 0.375 * s * s - off) / s)
    };
    for p in 0..n {
        let j = p * 3;
        let y = luma[p] as f64 * inv_sqrt3;
        let c1 = p1[p] as f64 * inv_sqrt2;
        let c2 = p2[p] as f64 * inv_sqrt6;
        data[j] = inv(y + c1 + c2, s0, o0) as f32;
        data[j + 1] = inv(y - 2.0 * c2, s1, o1) as f32;
        data[j + 2] = inv(y - c1 + c2, s2, o2) as f32;
    }
}

// ---- Sharpening and camera detail ---------------------------------------------------

fn luma_plane(img: &Img) -> Vec<f32> {
    let n = img.w * img.h;
    let d = &img.d;
    let mut out = vec![0f32; n];
    for p in 0..n {
        let j = p * 3;
        out[p] = (0.2126 * d[j] as f64 + 0.7152 * d[j + 1] as f64 + 0.0722 * d[j + 2] as f64) as f32;
    }
    out
}

pub fn luma_bands(img: &Img, count: usize) -> Vec<Vec<f32>> {
    let (w, h) = (img.w, img.h);
    let n = w * h;
    let mut current = luma_plane(img);
    let mut tmp = vec![0f32; n];
    let mut bands = Vec::with_capacity(count);
    for k in 0..count {
        let mut next = vec![0f32; n];
        atrous_pass(&current, &mut tmp, w, h, 1 << k, true);
        atrous_pass(&tmp, &mut next, w, h, 1 << k, false);
        for i in 0..n {
            current[i] = (current[i] as f64 - next[i] as f64) as f32;
        }
        bands.push(std::mem::replace(&mut current, next));
    }
    bands
}

#[inline]
pub(crate) fn core(v: f64, t: f64) -> f64 {
    if v > t {
        v - t
    } else if v < -t {
        v + t
    } else {
        0.0
    }
}

pub fn sharpen(img: &mut Img, gains: &[f64], cores: &[f64]) {
    if !gains.iter().any(|g| g.abs() > 0.01) {
        return;
    }
    let bands = luma_bands(img, gains.len());
    let n = img.w * img.h;
    let d = &mut img.d;
    for p in 0..n {
        let j = p * 3;
        let mut add = 0f64;
        for k in 0..gains.len() {
            add += gains[k] * core(bands[k][p] as f64, *cores.get(k).unwrap_or(&0.0));
        }
        d[j] = (d[j] as f64 + add) as f32;
        d[j + 1] = (d[j + 1] as f64 + add) as f32;
        d[j + 2] = (d[j + 2] as f64 + add) as f32;
    }
}

#[inline]
fn ramp(v: f64, a: f64, b: f64) -> f64 {
    1f64.min(0f64.max((v - a) / (b - a)))
}

pub fn transfer_detail(img: &mut Img, jpeg: &Img, scales: usize) {
    let (w, h) = (img.w, img.h);
    assert!(jpeg.w == w && jpeg.h == h, "transferDetail: sizes differ");
    let n = w * h;
    let mut co = luma_plane(img);
    let mut cj = luma_plane(jpeg);
    let mut trust = vec![0f32; n];
    for p in 0..n {
        let j = p * 3;
        trust[p] = jpeg.d[j].max(jpeg.d[j + 1]).max(jpeg.d[j + 2]);
    }
    let mut no = vec![0f32; n];
    let mut nj = vec![0f32; n];
    let mut tmp = vec![0f32; n];
    let mut add = vec![0f32; n];
    for k in 0..3 {
        atrous_pass(&trust, &mut tmp, w, h, 1 << k, true);
        atrous_pass(&tmp, &mut no, w, h, 1 << k, false);
        trust.copy_from_slice(&no);
    }
    for p in 0..n {
        trust[p] = ((1.0 - ramp(trust[p] as f64, 0.975, 0.995)) * ramp(cj[p] as f64, 0.004, 0.015)) as f32;
    }
    for k in 0..scales {
        atrous_pass(&co, &mut tmp, w, h, 1 << k, true);
        atrous_pass(&tmp, &mut no, w, h, 1 << k, false);
        atrous_pass(&cj, &mut tmp, w, h, 1 << k, true);
        atrous_pass(&tmp, &mut nj, w, h, 1 << k, false);
        for i in 0..n {
            add[i] = (add[i] as f64 + ((cj[i] as f64 - nj[i] as f64) - (co[i] as f64 - no[i] as f64)) * trust[i] as f64) as f32;
        }
        std::mem::swap(&mut co, &mut no);
        std::mem::swap(&mut cj, &mut nj);
    }
    let d = &mut img.d;
    for p in 0..n {
        let j = p * 3;
        let a = add[p] as f64;
        d[j] = (d[j] as f64 + a) as f32;
        d[j + 1] = (d[j + 1] as f64 + a) as f32;
        d[j + 2] = (d[j + 2] as f64 + a) as f32;
    }
}

// ---- Alignment ----------------------------------------------------------------------

fn fft1d(re: &mut [f64], im: &mut [f64], invert: bool) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = (2.0 * std::f64::consts::PI / len as f64) * (if invert { -1.0 } else { 1.0 });
        let (wr, wi) = (ang.cos(), ang.sin());
        let half = len / 2;
        let mut i = 0;
        while i < n {
            let (mut cr, mut ci) = (1f64, 0f64);
            for k in 0..half {
                let (ar, ai) = (re[i + k], im[i + k]);
                let br = re[i + k + half] * cr - im[i + k + half] * ci;
                let bi = re[i + k + half] * ci + im[i + k + half] * cr;
                re[i + k] = ar + br;
                im[i + k] = ai + bi;
                re[i + k + half] = ar - br;
                im[i + k + half] = ai - bi;
                let nr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = nr;
            }
            i += len;
        }
        len <<= 1;
    }
}

fn fft2d(re: &mut [f64], im: &mut [f64], n: usize, invert: bool) {
    let mut rr = vec![0f64; n];
    let mut ri = vec![0f64; n];
    for y in 0..n {
        rr.copy_from_slice(&re[y * n..y * n + n]);
        ri.copy_from_slice(&im[y * n..y * n + n]);
        fft1d(&mut rr, &mut ri, invert);
        re[y * n..y * n + n].copy_from_slice(&rr);
        im[y * n..y * n + n].copy_from_slice(&ri);
    }
    for x in 0..n {
        for y in 0..n {
            rr[y] = re[y * n + x];
            ri[y] = im[y * n + x];
        }
        fft1d(&mut rr, &mut ri, invert);
        for y in 0..n {
            re[y * n + x] = rr[y];
            im[y * n + x] = ri[y];
        }
    }
}

fn gradient_canvas(lum: &[f32], w: usize, h: usize, n: usize) -> Vec<f64> {
    let mut out = vec![0f64; n * n];
    for y in 1..h.min(n).saturating_sub(1) {
        for x in 1..w.min(n).saturating_sub(1) {
            let gx = lum[y * w + x + 1] as f64 - lum[y * w + x - 1] as f64;
            let gy = lum[(y + 1) * w + x] as f64 - lum[(y - 1) * w + x] as f64;
            out[y * n + x] = hypot2(gx, gy);
        }
    }
    out
}

/// Returns (dx, dy, confidence)
pub fn phase_correlate(a: &[f32], b: &[f32], w: usize, h: usize, n: usize) -> (f64, f64, f64) {
    let mut ar = gradient_canvas(a, w, h, n);
    let mut ai = vec![0f64; n * n];
    let mut br = gradient_canvas(b, w, h, n);
    let mut bi = vec![0f64; n * n];
    fft2d(&mut ar, &mut ai, n, false);
    fft2d(&mut br, &mut bi, n, false);
    let mut cr = vec![0f64; n * n];
    let mut ci = vec![0f64; n * n];
    for i in 0..n * n {
        let re = ar[i] * br[i] + ai[i] * bi[i];
        let im = ai[i] * br[i] - ar[i] * bi[i];
        let m = hypot2(re, im);
        let mag = if m == 0.0 || m.is_nan() { 1.0 } else { m };
        cr[i] = re / mag;
        ci[i] = im / mag;
    }
    fft2d(&mut cr, &mut ci, n, true);
    let mut best = 0;
    for i in 1..n * n {
        if cr[i] > cr[best] {
            best = i;
        }
    }
    let mut dy = (best / n) as f64;
    let mut dx = (best % n) as f64;
    let nf = n as f64;
    if dx > nf / 2.0 {
        dx -= nf;
    }
    if dy > nf / 2.0 {
        dy -= nf;
    }
    let mut sum = 0f64;
    for v in &cr {
        sum += v.abs();
    }
    (dx, dy, cr[best] / (sum / (nf * nf)) / 50.0)
}

// ---- Fitting -----------------------------------------------------------------------

pub(crate) fn luminance_of(data: &[f32], n: usize) -> Vec<f32> {
    let mut l = vec![0f32; n];
    for p in 0..n {
        let j = p * 3;
        l[p] = (0.2126 * data[j] as f64 + 0.7152 * data[j + 1] as f64 + 0.0722 * data[j + 2] as f64) as f32;
    }
    l
}

fn or_eps(v: f64) -> f64 {
    if v == 0.0 || v.is_nan() {
        1e-12
    } else {
        v
    }
}

fn solve3(a: &[[f64; 3]; 3], b: &[f64; 3]) -> [f64; 3] {
    let mut m = [[0f64; 4]; 3];
    for i in 0..3 {
        m[i] = [a[i][0], a[i][1], a[i][2], b[i]];
    }
    for c in 0..3 {
        let mut p = c;
        for r in c + 1..3 {
            if m[r][c].abs() > m[p][c].abs() {
                p = r;
            }
        }
        m.swap(c, p);
        for r in 0..3 {
            if r == c {
                continue;
            }
            let f = m[r][c] / or_eps(m[c][c]);
            for k in c..=3 {
                m[r][k] -= f * m[c][k];
            }
        }
    }
    [m[0][3] / or_eps(m[0][0]), m[1][3] / or_eps(m[1][1]), m[2][3] / or_eps(m[2][2])]
}

fn isotonic(values: &[f64], weights: &[f64]) -> Vec<f64> {
    struct Blk {
        v: f64,
        w: f64,
        n: usize,
    }
    let mut blocks: Vec<Blk> = Vec::new();
    for (i, &v) in values.iter().enumerate() {
        let w = if weights[i] == 0.0 || weights[i].is_nan() { 1e-9 } else { weights[i] };
        blocks.push(Blk { v, w, n: 1 });
        while blocks.len() > 1 && blocks[blocks.len() - 2].v > blocks[blocks.len() - 1].v {
            let b = blocks.pop().unwrap();
            let a = blocks.pop().unwrap();
            blocks.push(Blk { v: (a.v * a.w + b.v * b.w) / (a.w + b.w), w: a.w + b.w, n: a.n + b.n });
        }
    }
    let mut out = Vec::with_capacity(values.len());
    for b in &blocks {
        for _ in 0..b.n {
            out.push(b.v);
        }
    }
    out
}

#[derive(Clone, Copy)]
struct Knot {
    k: f64,
}

impl Knot {
    fn new(top: f64) -> Self {
        Knot { k: (top * 64.0).ln_1p() }
    }
    #[inline]
    fn at(&self, v: f64) -> f64 {
        (0f64.max(v) * 64.0).ln_1p() / self.k
    }
}

#[inline]
fn eval_curve(curve: &[f64], f: f64) -> f64 {
    let last = (KNOTS - 1) as f64;
    if f >= last {
        return curve[KNOTS - 1] + (f - last) * 0.02f64.max(curve[KNOTS - 1] - curve[KNOTS - 2]);
    }
    let fi = 0f64.max(f.floor());
    let i = fi as usize;
    curve[i] + (curve[(KNOTS - 1).min(i + 1)] - curve[i]) * (f - fi)
}

fn fit_curve(xs: &[f32], ys: &[f32], usable: &[u8], n: usize, c: usize, knot: Knot) -> Vec<f64> {
    let mut sums = [0f64; KNOTS];
    let mut weights = [0f64; KNOTS];
    for p in 0..n {
        if usable[p] == 0 {
            continue;
        }
        let k = ((KNOTS - 1) as f64).min(js_round(knot.at(xs[p * 3 + c] as f64) * (KNOTS - 1) as f64)) as usize;
        sums[k] += ys[p * 3 + c] as f64;
        weights[k] += 1.0;
    }
    let raw: Vec<Option<f64>> = (0..KNOTS).map(|k| if weights[k] >= 3.0 { Some(sums[k] / weights[k]) } else { None }).collect();
    let known: Vec<usize> = (0..KNOTS).filter(|&k| raw[k].is_some()).collect();
    let filled: Vec<f64> = (0..KNOTS)
        .map(|k| {
            if let Some(v) = raw[k] {
                return v;
            }
            let lo = known.iter().rev().find(|&&i| i < k).copied();
            let hi = known.iter().find(|&&i| i > k).copied();
            let kf = k as f64;
            match (lo, hi) {
                (None, None) => kf / (KNOTS - 1) as f64,
                (None, Some(hi)) => raw[hi].unwrap() * (kf / hi as f64),
                (Some(lo), None) => raw[lo].unwrap() + (kf - lo as f64) * 0.02,
                (Some(lo), Some(hi)) => {
                    let (rl, rh) = (raw[lo].unwrap(), raw[hi].unwrap());
                    rl + ((rh - rl) * (kf - lo as f64)) / (hi - lo) as f64
                }
            }
        })
        .collect();
    let w: Vec<f64> = weights.iter().map(|&w| w.max(0.5)).collect();
    isotonic(&filled, &w)
}

#[inline]
fn grid_index(gx: usize, gy: usize, gl: usize) -> usize {
    (gy * GRID_W + gx) * LBINS + gl
}

#[inline]
fn sample_grid(grid: &[f64], x: f64, y: f64, l: f64) -> f64 {
    let gx = ((GRID_W - 1) as f64).min(0f64.max(x * GRID_W as f64 - 0.5));
    let gy = ((GRID_H - 1) as f64).min(0f64.max(y * GRID_H as f64 - 0.5));
    let gl = ((LBINS - 1) as f64).min(0f64.max((0f64.max(1.5f64.min(l)) / 1.5).sqrt() * LBINS as f64 - 0.5));
    let (x0, y0, l0) = (gx.floor(), gy.floor(), gl.floor());
    let (ax, ay, al) = (gx - x0, gy - y0, gl - l0);
    let (x0, y0, l0) = (x0 as usize, y0 as usize, l0 as usize);
    let x1 = (GRID_W - 1).min(x0 + 1);
    let y1 = (GRID_H - 1).min(y0 + 1);
    let l1 = (LBINS - 1).min(l0 + 1);
    let mut v = 0f64;
    for (xx, wx) in [(x0, 1.0 - ax), (x1, ax)] {
        for (yy, wy) in [(y0, 1.0 - ay), (y1, ay)] {
            for (ll, wl) in [(l0, 1.0 - al), (l1, al)] {
                v += grid[grid_index(xx, yy, ll)] * wx * wy * wl;
            }
        }
    }
    v
}

/// The fitted RAW → camera-JPEG look (`baseline` of raw.js). `median`/`p95`/`samples` are its
/// `quality`; `alignment` is added by build_baseline, `sharpen` by the worker's fit. JSON
/// (de)serialisation in `crate::json` keeps the exact shape JS writes and reads.
#[derive(Clone, Debug, PartialEq)]
pub struct Baseline {
    pub top: f64,
    pub curves: [Vec<f64>; 3],
    pub matrix: [[f64; 3]; 3],
    pub grid: Vec<f64>,
    pub median: f64,
    pub p95: f64,
    pub samples: usize,
    pub alignment: Option<Alignment>,
    pub sharpen: Option<SharpenFit>,
    /// `v` and any keys this port does not know, kept so a round trip loses nothing
    pub extra: crate::json::Extra,
}

/// Where the JPEG frame lies in the developed RAW (fractions of its size) and how sure we are
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Alignment {
    pub scale: f64,
    pub dx: f64,
    pub dy: f64,
    pub confidence: f64,
}

/// Sharpening fitted to the camera JPEG's detail (`baseline.sharpen`)
#[derive(Clone, Debug, PartialEq)]
pub struct SharpenFit {
    pub gains: Vec<f64>,
    pub cores: Vec<f64>,
    pub detail: Vec<f64>,
}

impl Baseline {
    pub fn numbers(&self) -> Vec<f64> {
        let mut v = vec![self.top];
        for c in &self.curves {
            v.extend_from_slice(c);
        }
        for r in &self.matrix {
            v.extend_from_slice(r);
        }
        v.extend_from_slice(&self.grid);
        v.extend_from_slice(&[self.median, self.p95, self.samples as f64]);
        v
    }
}

#[inline]
fn round4(v: f64) -> f64 {
    js_round(v * 10000.0) / 10000.0
}

pub fn fit_baseline(lin: &[f32], jpeg: &[f32], w: usize, h: usize) -> Baseline {
    let n = w * h;
    let l = luminance_of(jpeg, n);
    let mut usable = vec![0u8; n];
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let p = y * w + x;
            let edge = (l[p + 1] as f64 - l[p - 1] as f64).abs() + (l[p + w] as f64 - l[p - w] as f64).abs();
            let j = p * 3;
            let mx = jpeg[j].max(jpeg[j + 1]).max(jpeg[j + 2]) as f64;
            usable[p] = if edge < 0.12 && mx < 0.97 && (l[p] as f64) > 0.015 { 1 } else { 0 };
        }
    }
    let mut top = 0f64;
    for &v in lin {
        if v as f64 > top {
            top = v as f64;
        }
    }
    top = top.max(1.0);
    let knot = Knot::new(top);
    let kn = (KNOTS - 1) as f64;
    let mut grid = vec![0f32; GRID_W * GRID_H * LBINS];
    let mut curves: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut matrix = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    // model(false) of the original (the local-gain variant is never called)
    let model = |curves: &[Vec<f64>; 3], matrix: &[[f64; 3]; 3]| -> Vec<f32> {
        let mut out = vec![0f32; n * 3];
        for p in 0..n {
            let j = p * 3;
            let c0 = eval_curve(&curves[0], knot.at(lin[j] as f64) * kn);
            let c1 = eval_curve(&curves[1], knot.at(lin[j + 1] as f64) * kn);
            let c2 = eval_curve(&curves[2], knot.at(lin[j + 2] as f64) * kn);
            out[j] = (matrix[0][0] * c0 + matrix[0][1] * c1 + matrix[0][2] * c2) as f32;
            out[j + 1] = (matrix[1][0] * c0 + matrix[1][1] * c1 + matrix[1][2] * c2) as f32;
            out[j + 2] = (matrix[2][0] * c0 + matrix[2][1] * c1 + matrix[2][2] * c2) as f32;
        }
        out
    };
    for iter in 0..3 {
        let mut target = vec![0f32; n * 3];
        if iter == 0 {
            target.copy_from_slice(jpeg);
        } else {
            let pred = model(&curves, &matrix);
            let g64: Vec<f64> = grid.iter().map(|&v| v as f64).collect();
            for y in 0..h {
                for x in 0..w {
                    let j = (y * w + x) * 3;
                    let lp = 0.2126 * pred[j] as f64 + 0.7152 * pred[j + 1] as f64 + 0.0722 * pred[j + 2] as f64;
                    let k = (-sample_grid(&g64, (x as f64 + 0.5) / w as f64, (y as f64 + 0.5) / h as f64, lp)).exp();
                    for c in 0..3 {
                        target[j + c] = (jpeg[j + c] as f64 * k) as f32;
                    }
                }
            }
        }
        curves = [0, 1, 2].map(|c| fit_curve(lin, &target, &usable, n, c, knot));
        let mut curved = vec![0f32; n * 3];
        for p in 0..n {
            let j = p * 3;
            for c in 0..3 {
                curved[j + c] = eval_curve(&curves[c], knot.at(lin[j + c] as f64) * kn) as f32;
            }
        }
        let mut xtx = [[0f64; 3]; 3];
        let mut xty = [[0f64; 3]; 3];
        let mut count = 0usize;
        for p in 0..n {
            if usable[p] == 0 {
                continue;
            }
            count += 1;
            let j = p * 3;
            for a in 0..3 {
                for b in 0..3 {
                    xtx[a][b] += curved[j + a] as f64 * curved[j + b] as f64;
                }
                for c in 0..3 {
                    xty[c][a] += curved[j + a] as f64 * target[j + c] as f64;
                }
            }
        }
        let lambda = count as f64 * 0.002;
        for a in 0..3 {
            xtx[a][a] += lambda;
            for c in 0..3 {
                xty[c][a] += if c == a { lambda } else { 0.0 };
            }
        }
        matrix = [solve3(&xtx, &xty[0]), solve3(&xtx, &xty[1]), solve3(&xtx, &xty[2])];
        let pred = model(&curves, &matrix);
        let mut sums = vec![0f64; grid.len()];
        let mut weights = vec![0f64; grid.len()];
        for y in 0..h {
            for x in 0..w {
                let p = y * w + x;
                if usable[p] == 0 {
                    continue;
                }
                let j = p * 3;
                let lp = 0.2126 * pred[j] as f64 + 0.7152 * pred[j + 1] as f64 + 0.0722 * pred[j + 2] as f64;
                if lp < 0.02 {
                    continue;
                }
                let gx = ((GRID_W - 1) as f64).min((((x as f64 + 0.5) / w as f64) * GRID_W as f64).floor()) as usize;
                let gy = ((GRID_H - 1) as f64).min((((y as f64 + 0.5) / h as f64) * GRID_H as f64).floor()) as usize;
                let gl = ((LBINS - 1) as f64).min(((1.5f64.min(lp) / 1.5).sqrt() * LBINS as f64).floor()) as usize;
                let i = grid_index(gx, gy, gl);
                sums[i] += (1e-3f64.max(l[p] as f64) / lp).ln();
                weights[i] += 1.0;
            }
        }
        // Empty cells borrow from neighbours (spatial, then brightness), then smooth
        let mut next: Vec<f32> = (0..grid.len()).map(|i| if weights[i] != 0.0 { (sums[i] / weights[i]) as f32 } else { f32::NAN }).collect();
        const NB: [(isize, isize, isize, f64); 7] = [(0, 0, 0, 3.0), (1, 0, 0, 1.0), (-1, 0, 0, 1.0), (0, 1, 0, 1.0), (0, -1, 0, 1.0), (0, 0, 1, 1.0), (0, 0, -1, 1.0)];
        for _ in 0..6 {
            let prev = next;
            next = (0..prev.len())
                .map(|i| {
                    let gl = (i % LBINS) as isize;
                    let cell = i / LBINS;
                    let gx = (cell % GRID_W) as isize;
                    let gy = (cell / GRID_W) as isize;
                    let (mut s, mut ww) = (0f64, 0f64);
                    for &(dx, dy, dl, k) in &NB {
                        let (x, y, l) = (gx + dx, gy + dy, gl + dl);
                        if x < 0 || y < 0 || l < 0 || x >= GRID_W as isize || y >= GRID_H as isize || l >= LBINS as isize {
                            continue;
                        }
                        let gi = grid_index(x as usize, y as usize, l as usize);
                        let u = prev[gi] as f64;
                        if u.is_nan() {
                            continue;
                        }
                        let conf = 1f64.min(weights[gi] / 20.0) + 0.2;
                        s += u * k * conf;
                        ww += k * conf;
                    }
                    if ww != 0.0 {
                        (s / ww) as f32
                    } else {
                        prev[i]
                    }
                })
                .collect();
        }
        grid = next.iter().map(|&v| if v.is_nan() { 0.0 } else { v }).collect();
    }
    let mut baseline = Baseline {
        top,
        curves: [0, 1, 2].map(|c| curves[c].iter().map(|&v| round4(v)).collect()),
        matrix: matrix.map(|r| r.map(round4)),
        grid: grid.iter().map(|&v| round4(v as f64)).collect(),
        median: 0.0,
        p95: 0.0,
        samples: 0,
        alignment: None,
        sharpen: None,
        extra: Default::default(),
    };
    let result = apply_baseline(&Img { w, h, d: lin.to_vec() }, &baseline, 0.0);
    let mut errors = Vec::new();
    let mut p = 0;
    while p < n {
        if usable[p] != 0 {
            let j = p * 3;
            let r = &result.d;
            errors.push(hypot3(r[j] as f64 - jpeg[j] as f64, r[j + 1] as f64 - jpeg[j + 1] as f64, r[j + 2] as f64 - jpeg[j + 2] as f64) * 100.0);
        }
        p += 2;
    }
    errors.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let len = errors.len();
    baseline.median = js_round(errors[len / 2] * 100.0) / 100.0;
    baseline.p95 = js_round(errors[(len as f64 * 0.95).floor() as usize] * 100.0) / 100.0;
    baseline.samples = len;
    baseline
}

pub fn apply_baseline(img: &Img, b: &Baseline, exposure: f64) -> Img {
    let mut out = img.clone();
    apply_baseline_in_place(&mut out, b, exposure);
    out
}

/// `applyBaseline(img, baseline, { inPlace: true })`: same values, no full-size copy
pub fn apply_baseline_in_place(img: &mut Img, b: &Baseline, exposure: f64) {
    let (width, height) = (img.w, img.h);
    let out = &mut img.d;
    let knot = Knot::new(b.top);
    let gain = 2f64.powf(exposure);
    let kn = (KNOTS - 1) as f64;
    let m = &b.matrix;
    for y in 0..height {
        for x in 0..width {
            let j = (y * width + x) * 3;
            let c0 = eval_curve(&b.curves[0], knot.at(out[j] as f64 * gain) * kn);
            let c1 = eval_curve(&b.curves[1], knot.at(out[j + 1] as f64 * gain) * kn);
            let c2 = eval_curve(&b.curves[2], knot.at(out[j + 2] as f64 * gain) * kn);
            let r = m[0][0] * c0 + m[0][1] * c1 + m[0][2] * c2;
            let g = m[1][0] * c0 + m[1][1] * c1 + m[1][2] * c2;
            let bb = m[2][0] * c0 + m[2][1] * c1 + m[2][2] * c2;
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * bb;
            let k = sample_grid(&b.grid, (x as f64 + 0.5) / width as f64, (y as f64 + 0.5) / height as f64, l).exp();
            out[j] = 0f64.max(r * k) as f32;
            out[j + 1] = 0f64.max(g * k) as f32;
            out[j + 2] = 0f64.max(bb * k) as f32;
        }
    }
}
