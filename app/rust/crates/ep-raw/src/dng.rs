//! Reading and developing a DNG (raw.js: readTags, develop, the opcode/tag parsers, colour,
//! prepareSource, cropForBaseline). Shells out to exiftool and LibRaw's dcraw_emu like JS.

use crate::raw::{self, Alignment, DenoiseOpts, GainMap, GainTable, Warp};
use crate::Img;
use ep_math::jsm::js_round;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The tags exiftool reports for the DNG (`-j -n -b`): numbers, strings, `base64:` payloads
pub type Tags = serde_json::Map<String, Value>;

fn tool(env: &str, default: &str) -> String {
    std::env::var(env).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn run(program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new(program).args(args).output().map_err(|e| format!("{program} failed to start: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Command failed: {program} ({}): {}", out.status, err.trim()));
    }
    Ok(out.stdout)
}

pub fn read_tags(file: &Path) -> Result<Tags, String> {
    let exiftool = tool("EXIFTOOL", "exiftool");
    let file = file.to_str().ok_or("non-UTF-8 path")?;
    let stdout = run(&exiftool, &[
        "-j", "-n", "-b", "-OpcodeList2", "-OpcodeList3", "-ProfileGainTableMap", "-NoiseProfile",
        "-ColorMatrix1", "-ColorMatrix2", "-CameraCalibration1", "-CameraCalibration2", "-ForwardMatrix1", "-ForwardMatrix2",
        "-CalibrationIlluminant1", "-CalibrationIlluminant2", "-AsShotWhiteXY", "-AsShotNeutral", "-AnalogBalance", "-DefaultCropOrigin", "-DefaultCropSize", "-BaselineExposure", "-ImageWidth", "-ImageHeight", "-Model", "-Orientation", file,
    ])?;
    let parsed: Value = serde_json::from_slice(&stdout).map_err(|e| format!("exiftool output: {e}"))?;
    Ok(match parsed {
        Value::Array(mut a) if !a.is_empty() => match a.swap_remove(0) {
            Value::Object(o) => o,
            _ => Tags::new(),
        },
        _ => Tags::new(),
    })
}

/// `develop`: 16-bit linear TIFF from dcraw_emu → 0..1 floats. `camera`: raw camera channels
/// with unit white balance; otherwise sRGB primaries with the camera's white balance
pub fn develop(file: &Path, camera: bool) -> Result<Img, String> {
    let dcraw = tool("DCRAW_EMU", "dcraw_emu");
    let file = file.to_str().ok_or("non-UTF-8 path")?;
    let mut args = vec!["-T", "-4"];
    if camera {
        args.extend(["-o", "0", "-r", "1", "1", "1", "1"]);
    } else {
        args.extend(["-o", "1", "-w"]);
    }
    args.extend(["-q", "3", "-t", "0", "-Z", "-", file]);
    let tiff = run(&dcraw, &args)?;
    decode_tiff16(&tiff)
}

/// A TIFF as 16-bit RGB (like sharp's `toColourspace('rgb16')`) → floats / 65535
pub fn decode_tiff16(bytes: &[u8]) -> Result<Img, String> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Tiff);
    reader.no_limits();
    let img = reader.decode().map_err(|e| format!("developed TIFF: {e}"))?.into_rgb16();
    let (w, h) = (img.width() as usize, img.height() as usize);
    let d = img.as_raw().iter().map(|&v| (v as f64 / 65535.0) as f32).collect();
    Ok(Img { w, h, d })
}

// ---- tag payloads ------------------------------------------------------------------------

/// `Buffer.from(s.replace(/^base64:/, ''), 'base64')`: lenient (skips anything that is not
/// base64, padding optional)
pub fn base64_payload(value: &Value) -> Vec<u8> {
    let s = match value {
        Value::String(s) => s.as_str(),
        _ => return Vec::new(),
    };
    let s = s.strip_prefix("base64:").unwrap_or(s);
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn is_empty_tag(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Bool(b)) => !b,
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        _ => false,
    }
}

struct Be<'a>(&'a [u8]);
impl Be<'_> {
    fn bytes<const N: usize>(&self, o: usize, le: bool) -> Result<[u8; N], String> {
        let mut b: [u8; N] = self.0.get(o..o + N).ok_or("Offset is outside the bounds of the DataView")?.try_into().unwrap();
        if le {
            b.reverse();
        }
        Ok(b)
    }
    fn u32(&self, o: usize) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.bytes(o, false)?))
    }
    fn f64(&self, o: usize) -> Result<f64, String> {
        Ok(f64::from_be_bytes(self.bytes(o, false)?))
    }
    fn f32(&self, o: usize) -> Result<f32, String> {
        Ok(f32::from_be_bytes(self.bytes(o, false)?))
    }
    fn u32e(&self, o: usize, le: bool) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.bytes(o, le)?))
    }
    fn f64e(&self, o: usize, le: bool) -> Result<f64, String> {
        Ok(f64::from_be_bytes(self.bytes(o, le)?))
    }
    fn f32e(&self, o: usize, le: bool) -> Result<f32, String> {
        Ok(f32::from_be_bytes(self.bytes(o, le)?))
    }
}

/// OpcodeList2 GainMaps (opcode 9), big-endian
pub fn parse_gain_maps(value: Option<&Value>) -> Result<Vec<GainMap>, String> {
    if is_empty_tag(value) {
        return Ok(Vec::new());
    }
    let buf = base64_payload(value.unwrap());
    let v = Be(&buf);
    let mut maps = Vec::new();
    let mut o = 0usize;
    let count = v.u32(o)?;
    o += 4;
    let mut i = 0;
    while i < count && o + 16 <= buf.len() {
        let id = v.u32(o)?;
        o += 12;
        let size = v.u32(o)? as usize;
        o += 4;
        if id == 9 {
            let mut q = o;
            let mut r = || -> Result<u32, String> {
                let x = v.u32(q)?;
                q += 4;
                Ok(x)
            };
            let top = r()?;
            let left = r()?;
            for _ in 0..6 {
                r()?; // bottom, right, plane, planes, rowPitch, colPitch
            }
            let points_v = r()? as usize;
            let points_h = r()? as usize;
            let spacing_v = v.f64(q)?;
            let spacing_h = v.f64(q + 8)?;
            let origin_v = v.f64(q + 16)?;
            let origin_h = v.f64(q + 24)?;
            q += 32;
            let map_planes = v.u32(q)? as usize;
            q += 4;
            let n = points_v * points_h * map_planes;
            let mut gains = Vec::with_capacity(n);
            for k in 0..n {
                gains.push(v.f32(q + k * 4)?);
            }
            maps.push(GainMap { top, left, points_v, points_h, spacing_v, spacing_h, origin_v, origin_h, gains });
        }
        o += size;
        i += 1;
    }
    Ok(maps)
}

/// OpcodeList3 WarpRectilinear (opcode 1): first plane's coefficients and the centre
pub fn parse_warp(value: Option<&Value>) -> Result<Option<Warp>, String> {
    if is_empty_tag(value) {
        return Ok(None);
    }
    let buf = base64_payload(value.unwrap());
    let v = Be(&buf);
    let mut o = 0usize;
    let count = v.u32(o)?;
    o += 4;
    let mut warp = None;
    let mut i = 0;
    while i < count && o + 16 <= buf.len() {
        let id = v.u32(o)?;
        o += 12;
        let size = v.u32(o)? as usize;
        o += 4;
        if id == 1 {
            let q = o + 4;
            let kr = [v.f64(q)?, v.f64(q + 8)?, v.f64(q + 16)?, v.f64(q + 24)?];
            let kt = [v.f64(q + 32)?, v.f64(q + 40)?];
            let planes = v.u32(o)? as usize;
            let q = o + 4 + planes * 48;
            warp = Some(Warp { kr, kt, cx: v.f64(q)?, cy: v.f64(q + 8)? });
        }
        o += size;
        i += 1;
    }
    Ok(warp)
}

/// ProfileGainTableMap (DNG 1.6), in the file's byte order
pub fn parse_gain_table(value: Option<&Value>) -> Result<Option<GainTable>, String> {
    if is_empty_tag(value) {
        return Ok(None);
    }
    let buf = base64_payload(value.unwrap());
    if buf.len() < 64 {
        return Ok(None);
    }
    let v = Be(&buf);
    let le = u32::from_le_bytes(buf[0..4].try_into().unwrap()) < 65536;
    let points_v = v.u32e(0, le)? as usize;
    let points_h = v.u32e(4, le)? as usize;
    let points = v.u32e(40, le)? as usize;
    let n = points_v * points_h * points;
    if buf.len() < 64 + n * 4 {
        return Ok(None);
    }
    let mut gains = Vec::with_capacity(n);
    for i in 0..n {
        gains.push(v.f32e(64 + i * 4, le)?);
    }
    let mut weights = [0f64; 5];
    for (i, w) in weights.iter_mut().enumerate() {
        *w = v.f32e(44 + i * 4, le)? as f64;
    }
    Ok(Some(GainTable {
        points_v, points_h,
        spacing_v: v.f64e(8, le)?, spacing_h: v.f64e(16, le)?, origin_v: v.f64e(24, le)?, origin_h: v.f64e(32, le)?,
        points, weights, gains,
    }))
}

// ---- colour ------------------------------------------------------------------------------

/// `nums`: `String(v ?? '').trim().split(/\s+/).map(Number).filter(Number.isFinite)`
pub fn nums(v: Option<&Value>) -> Vec<f64> {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Array(a)) => a.iter().map(|x| match x {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    };
    s.split_whitespace()
        .map(js_number_of)
        .chain(if s.trim().is_empty() { Some(0.0) } else { None })
        .filter(|v| v.is_finite())
        .collect()
}

/// `Number(str)` for one whitespace-free token
fn js_number_of(t: &str) -> f64 {
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).map(|v| v as f64).unwrap_or(f64::NAN);
    }
    let lower = t.to_ascii_lowercase();
    if lower.contains("inf") || lower.contains("nan") {
        return if t == "Infinity" || t == "+Infinity" { f64::INFINITY } else if t == "-Infinity" { f64::NEG_INFINITY } else { f64::NAN };
    }
    let t = t.strip_suffix('.').map(|s| format!("{s}.0")).unwrap_or_else(|| t.to_string());
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn tag<'a>(tags: &'a Tags, k: &str) -> Option<&'a Value> {
    tags.get(k)
}

type M3 = [[f64; 3]; 3];

fn mat3(v: Option<&Value>) -> Option<M3> {
    let a = nums(v);
    (a.len() == 9).then(|| [[a[0], a[1], a[2]], [a[3], a[4], a[5]], [a[6], a[7], a[8]]])
}
fn mul3(a: &M3, b: &M3) -> M3 {
    let mut out = [[0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}
fn mulv(a: &M3, v: &[f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|i| a[i][0] * v[0] + a[i][1] * v[1] + a[i][2] * v[2])
}
fn mix3(a: &M3, b: &M3, w: f64) -> M3 {
    let mut out = [[0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][j] * w + b[i][j] * (1.0 - w);
        }
    }
    out
}

fn illuminant_k(v: Option<&Value>) -> Option<f64> {
    let n = match v {
        Some(Value::Number(n)) => n.as_f64()?,
        Some(Value::String(s)) => js_number_of(s.trim()),
        _ => return None,
    };
    Some(match n as i64 {
        _ if n.fract() != 0.0 => return None,
        1 => 5500.0, 2 => 4200.0, 3 => 2850.0, 4 => 5500.0, 10 => 6500.0, 11 => 7500.0, 12 => 6400.0, 13 => 5000.0,
        14 => 4200.0, 15 => 3450.0, 17 => 2856.0, 18 => 4874.0, 19 => 6774.0, 20 => 5503.0, 21 => 6504.0, 22 => 7504.0,
        23 => 5003.0, 24 => 3200.0,
        _ => return None,
    })
}

const XYZ50_TO_SRGB: M3 = [[3.1338561, -1.6168667, -0.4906146], [-0.9787684, 1.9161415, 0.0334540], [0.0719453, -0.2289914, 1.4052427]];

/// Camera RGB (unit white balance) → linear sRGB, with the camera neutral it was built from
#[derive(Clone, Debug)]
pub struct CameraToSrgb {
    pub m: M3,
    pub neutral: Vec<f64>,
}

pub fn camera_to_srgb(tags: &Tags) -> Option<CameraToSrgb> {
    let identity = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    let cc1 = mat3(tag(tags, "CameraCalibration1")).unwrap_or(identity);
    let cc2 = mat3(tag(tags, "CameraCalibration2")).unwrap_or(cc1);
    let cm1 = mat3(tag(tags, "ColorMatrix1"));
    let cm2 = mat3(tag(tags, "ColorMatrix2")).or(cm1);
    let fm1 = mat3(tag(tags, "ForwardMatrix1"));
    let fm2 = mat3(tag(tags, "ForwardMatrix2")).or(fm1);
    let (cm1, cm2, fm1, fm2) = (cm1?, cm2?, fm1?, fm2?);
    let t1 = illuminant_k(tag(tags, "CalibrationIlluminant1")).unwrap_or(2856.0);
    let t2 = illuminant_k(tag(tags, "CalibrationIlluminant2")).unwrap_or(6504.0);
    let weight = |cct: f64| 1f64.min(0f64.max((1.0 / cct - 1.0 / t2) / (1.0 / t1 - 1.0 / t2)));
    let mut neutral = nums(tag(tags, "AsShotNeutral"));
    let mut w = 0.5;
    if neutral.len() != 3 {
        let xy = nums(tag(tags, "AsShotWhiteXY"));
        let x = xy.first().copied().unwrap_or(f64::NAN);
        let y = xy.get(1).copied().unwrap_or(f64::NAN);
        let truthy = |v: f64| v != 0.0 && !v.is_nan();
        let has = truthy(x) && truthy(y);
        let xyz = if has { [x / y, 1.0, (1.0 - x - y) / y] } else { [0.9642, 1.0, 0.8249] };
        let n = (x - 0.332) / (0.1858 - y); // McCamy
        w = weight(if has { 449.0 * n.powf(3.0) + 3525.0 * n.powf(2.0) + 6823.3 * n + 5520.33 } else { 5000.0 });
        neutral = mulv(&mix3(&mul3(&cc1, &cm1), &mul3(&cc2, &cm2), w), &xyz).to_vec();
    }
    let fm = mix3(&fm1, &fm2, w);
    let g = neutral[1];
    let balance = [[g / neutral[0], 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, g / neutral[2]]];
    let m = mul3(&XYZ50_TO_SRGB, &mul3(&fm, &balance));
    Some(CameraToSrgb { m, neutral })
}

pub fn clip_to_white(img: &mut Img, neutral: &[f64]) {
    if neutral.len() != 3 {
        return;
    }
    let top = neutral.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let limit = [neutral[0] / top, neutral[1] / top, neutral[2] / top];
    for px in img.d.as_chunks_mut::<3>().0 {
        for c in 0..3 {
            if px[c] as f64 > limit[c] {
                px[c] = limit[c] as f32;
            }
        }
    }
}

pub fn apply_matrix(img: &mut Img, m: &M3) {
    for px in img.d.as_chunks_mut::<3>().0 {
        let (r, g, b) = (px[0] as f64, px[1] as f64, px[2] as f64);
        px[0] = (m[0][0] * r + m[0][1] * g + m[0][2] * b) as f32;
        px[1] = (m[1][0] * r + m[1][1] * g + m[1][2] * b) as f32;
        px[2] = (m[2][0] * r + m[2][1] * g + m[2][2] * b) as f32;
    }
}

pub fn parse_noise_profile(v: Option<&Value>) -> Option<[[f64; 2]; 3]> {
    let a = nums(v);
    if a.len() >= 6 {
        return Some([[a[0], a[1]], [a[2], a[3]], [a[4], a[5]]]);
    }
    if a.len() >= 2 {
        return Some([[a[0], a[1]], [a[0], a[1]], [a[0], a[1]]]);
    }
    None
}

/// The DENOISE defaults of raw.js, overridden by RAW_DENOISE="luma,chroma,revert,second"
/// ("0": off)
pub fn denoise_defaults() -> Option<DenoiseOpts> {
    let v = std::env::var("RAW_DENOISE").ok();
    if v.as_deref() == Some("0") {
        return None;
    }
    let mut o = DenoiseOpts { luma: 3.0, chroma: 3.0, revert: 0.15, second: 1.0, levels: 5 };
    if let Some(v) = v.filter(|v| !v.is_empty()) {
        let parts: Vec<f64> = v.split(',').map(|p| {
            let p = p.trim();
            if p.is_empty() { 0.0 } else { js_number_of(p) }
        }).collect();
        let set = |i: usize, slot: &mut f64| {
            if let Some(x) = parts.get(i).filter(|x| x.is_finite()) {
                *slot = *x;
            }
        };
        set(0, &mut o.luma);
        set(1, &mut o.chroma);
        set(2, &mut o.revert);
        set(3, &mut o.second);
    }
    Some(o)
}

fn orientation(tags: &Tags) -> u32 {
    let n = match tag(tags, "Orientation") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => js_number_of(s.trim()),
        _ => 0.0,
    };
    if n.is_finite() && n.fract() == 0.0 && n > 0.0 { n as u32 } else { 1 }
}

/// Developed, denoised, lens-shading corrected and upright linear sRGB, ready to align
pub fn prepare_source(file: &Path, noise: Option<&DenoiseOpts>) -> Result<Img, String> {
    let tags = read_tags(file)?;
    prepare_from(develop(file, camera_to_srgb(&tags).is_some())?, &tags, noise)
}

/// prepareSource after dcraw_emu: the corrections driven by the DNG's tags
pub fn prepare_from(mut dev: Img, tags: &Tags, noise: Option<&DenoiseOpts>) -> Result<Img, String> {
    let to_srgb = camera_to_srgb(tags);
    if let (Some(_), Some(o)) = (&to_srgb, noise) {
        if let Some(profile) = parse_noise_profile(tag(tags, "NoiseProfile")) {
            raw::denoise(&mut dev, profile, o);
        }
    }
    if let Some(t) = &to_srgb {
        clip_to_white(&mut dev, &t.neutral);
    }
    raw::apply_gain_maps(&mut dev, &parse_gain_maps(tag(tags, "OpcodeList2"))?);
    if let Some(t) = &to_srgb {
        apply_matrix(&mut dev, &t.m);
    }
    let mut warped = match parse_warp(tag(tags, "OpcodeList3"))? {
        Some(w) => raw::apply_warp(dev, &w),
        None => dev,
    };
    if let Some(table) = parse_gain_table(tag(tags, "ProfileGainTableMap"))? {
        raw::apply_gain_table(&mut warped, &table, 1.0);
    }
    Ok(raw::orient(warped, orientation(tags)))
}

/// Crops the developed image to the region that matches the JPEG frame (moves it through
/// unchanged when the frames match)
pub fn crop_for_baseline(dev: Img, a: &Alignment) -> Img {
    let x0 = 0f64.max(js_round(a.dx * dev.w as f64)) as usize;
    let y0 = 0f64.max(js_round(a.dy * dev.h as f64)) as usize;
    let w = ((dev.w as f64 - x0 as f64).min(js_round(dev.w as f64 * a.scale))).max(0.0) as usize;
    let h = ((dev.h as f64 - y0 as f64).min(js_round(dev.h as f64 * a.scale))).max(0.0) as usize;
    if x0 == 0 && y0 == 0 && w == dev.w && h == dev.h {
        return dev;
    }
    let mut d = vec![0f32; w * h * 3];
    for y in 0..h {
        let s = ((y0 + y) * dev.w + x0) * 3;
        d[y * w * 3..(y + 1) * w * 3].copy_from_slice(&dev.d[s..s + w * 3]);
    }
    Img { w, h, d }
}
