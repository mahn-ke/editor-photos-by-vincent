// Masks for the Tools tab, computed once per photo on the server and cached: depth (Depth
// Anything V2 Small), sky (U²-Net skyseg), subject matte (MODNet) and face boxes (YuNet;
// locations only, nothing about who it is). Port of src/ml/masks.js.
use crate::{models, session, Img};
use ep_math::jsm::js_round;
use ep_math::pipeline::resize;
use ort::session::Session;
use ort::value::Tensor;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const MASK_SIZE: usize = 768;
const IMAGENET_MEAN: [f64; 3] = [0.485, 0.456, 0.406];
const IMAGENET_STD: [f64; 3] = [0.229, 0.224, 0.225];

#[derive(Clone, Debug, PartialEq)]
pub struct Face {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub score: f64,
}

impl Face {
    /// `{ x, y, w, h, score }` as stored in the mask cache's info.json
    pub fn to_json(&self) -> serde_json::Value {
        let n = crate::jsnum;
        serde_json::json!({ "x": n(self.x), "y": n(self.y), "w": n(self.w), "h": n(self.h), "score": n(self.score) })
    }
}

/// All masks resampled to one size (≤ MASK_SIZE on the long side), 0..1 per pixel
#[derive(Clone, Debug, Default)]
pub struct MaskSet {
    pub width: usize,
    pub height: usize,
    pub depth: Option<Vec<f32>>,
    pub sky: Option<Vec<f32>>,
    pub subject: Option<Vec<f32>>,
    pub faces: Vec<Face>,
}

/// One model output: a single-channel map
pub struct Channel {
    pub data: Vec<f32>,
    pub width: usize,
    pub height: usize,
}

/// CHW float32: `(v - mean) / std`, or BGR scaled to 0..255 (YuNet)
fn to_chw(img: &Img, norm: Option<([f64; 3], [f64; 3])>) -> Vec<f32> {
    let n = img.w * img.h;
    let mut out = vec![0f32; 3 * n];
    for p in 0..n {
        let j = p * 3;
        for c in 0..3 {
            out[c * n + p] = match norm {
                Some((mean, std)) => ((img.d[j + c] as f64 - mean[c]) / std[c]) as f32,
                None => (img.d[j + 2 - c] as f64 * 255.0) as f32,
            };
        }
    }
    out
}

fn round_to(v: f64, m: f64) -> usize {
    m.max(js_round(v / m) * m) as usize
}

fn normalise(arr: &[f32]) -> Vec<f32> {
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for &v in arr {
        let v = v as f64;
        if v < min {
            min = v;
        }
        if v > max {
            max = v;
        }
    }
    let span = max - min;
    let span = if span == 0.0 || span.is_nan() { 1.0 } else { span };
    arr.iter().map(|&v| ((v as f64 - min) / span) as f32).collect()
}

/// Single-channel bilinear resize (masks.js resizeChannel)
pub fn resize_channel(src: &[f32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<f32> {
    let mut out = vec![0f32; dw * dh];
    let fx = sw as f64 / dw as f64;
    let fy = sh as f64 / dh as f64;
    let (sw1, sh1) = ((sw - 1) as f64, (sh - 1) as f64);
    for y in 0..dh {
        let sy = sh1.min(0f64.max((y as f64 + 0.5) * fy - 0.5));
        let y0 = sy.floor() as usize;
        let y1 = (sh - 1).min(y0 + 1);
        let ay = sy - y0 as f64;
        for x in 0..dw {
            let sx = sw1.min(0f64.max((x as f64 + 0.5) * fx - 0.5));
            let x0 = sx.floor() as usize;
            let x1 = (sw - 1).min(x0 + 1);
            let ax = sx - x0 as f64;
            let at = |yy: usize, xx: usize| src[yy * sw + xx] as f64;
            let top = at(y0, x0) + (at(y0, x1) - at(y0, x0)) * ax;
            let bottom = at(y1, x0) + (at(y1, x1) - at(y1, x0)) * ax;
            out[y * dw + x] = (top + (bottom - top) * ay) as f32;
        }
    }
    out
}

fn iou(a: &Face, b: &Face) -> f64 {
    let (x1, y1) = (a.x.max(b.x), a.y.max(b.y));
    let (x2, y2) = ((a.x + a.w).min(b.x + b.w), (a.y + a.h).min(b.y + b.h));
    let inter = 0f64.max(x2 - x1) * 0f64.max(y2 - y1);
    inter / (a.w * a.h + b.w * b.h - inter)
}

/// YuNet outputs (cls/obj/bbox per stride 8, 16, 32 on a 640×640 input) → face boxes normalised
/// to the fitted iw×ih image: score ≥ 0.75, NMS at IoU 0.3, at most 8, values rounded to 3 decimals
pub fn decode_faces(outputs: &HashMap<String, Vec<f32>>, iw: usize, ih: usize) -> Result<Vec<Face>, String> {
    let (w, h) = (640usize, 640usize);
    let (iw, ih) = (iw as f64, ih as f64);
    let mut found = Vec::new();
    for stride in [8usize, 16, 32] {
        let cols = w.div_ceil(stride);
        let rows = h.div_ceil(stride);
        let get = |k: &str| outputs.get(&format!("{k}_{stride}")).ok_or_else(|| format!("YuNet output {k}_{stride} missing"));
        let (cls, obj, bbox) = (get("cls")?, get("obj")?, get("bbox")?);
        let s = stride as f64;
        for r in 0..rows {
            for c in 0..cols {
                let i = r * cols + c;
                let score = (1f64.min(0f64.max(cls[i] as f64)) * 1f64.min(0f64.max(obj[i] as f64))).sqrt();
                if score < 0.75 {
                    continue;
                }
                let cx = (c as f64 + bbox[i * 4] as f64) * s;
                let cy = (r as f64 + bbox[i * 4 + 1] as f64) * s;
                let bw = (bbox[i * 4 + 2] as f64).exp() * s;
                let bh = (bbox[i * 4 + 3] as f64).exp() * s;
                found.push(Face { x: (cx - bw / 2.0) / iw, y: (cy - bh / 2.0) / ih, w: bw / iw, h: bh / ih, score });
            }
        }
    }
    // Stable, like Array.prototype.sort
    found.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    let mut kept: Vec<Face> = Vec::new();
    for f in found {
        if kept.iter().all(|k| iou(k, &f) < 0.3) {
            kept.push(f);
        }
    }
    let r3 = |v: f64| js_round(v * 1000.0) / 1000.0;
    Ok(kept.into_iter().take(8).map(|f| Face { x: r3(f.x), y: r3(f.y), w: r3(f.w), h: r3(f.h), score: r3(f.score) }).collect())
}

type Shared = Arc<Mutex<Session>>;
type MaskFn = fn(&Masker, &Img) -> Result<Channel, String>;

pub struct Masker {
    model_dir: PathBuf,
    sessions: Mutex<HashMap<&'static str, Shared>>,
}

fn run_first(session: &Shared, input: Tensor<f32>) -> Result<(Vec<f32>, Vec<i64>), String> {
    let mut s = session.lock().unwrap_or_else(|e| e.into_inner());
    let name = s.inputs()[0].name().to_string();
    let out_name = s.outputs()[0].name().to_string();
    let out = s.run(ort::inputs![name => input]).map_err(|e| e.to_string())?;
    let (shape, data) = out[out_name.as_str()].try_extract_tensor::<f32>().map_err(|e| e.to_string())?;
    Ok((data.to_vec(), shape.to_vec()))
}

fn last_two(shape: &[i64]) -> Result<(usize, usize), String> {
    match shape {
        [.., h, w] => Ok((*h as usize, *w as usize)),
        _ => Err("model output has fewer than 2 dimensions".into()),
    }
}

impl Masker {
    pub fn new(model_dir: PathBuf) -> Masker {
        Masker { model_dir, sessions: Mutex::new(HashMap::new()) }
    }

    // Unlike masks.js (which caches a failed load for good), a failed download is retried on next use
    fn session(&self, name: &'static str) -> Result<Shared, String> {
        if let Some(s) = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).get(name) {
            return Ok(s.clone());
        }
        let file = models::ensure_model(name, &self.model_dir)?;
        let created = Arc::new(Mutex::new(session::create(&file, 2)?));
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        Ok(map.entry(name).or_insert(created).clone())
    }

    /// Relative depth, 1 = near
    pub fn depth(&self, img: &Img) -> Result<Channel, String> {
        let s = self.session("depth")?;
        let scale = 518.0 / img.w.min(img.h) as f64;
        let (w, h) = (round_to(img.w as f64 * scale, 14.0), round_to(img.h as f64 * scale, 14.0));
        let input = resize(img, w, h);
        let tensor = Tensor::from_array(([1usize, 3, h, w], to_chw(&input, Some((IMAGENET_MEAN, IMAGENET_STD))))).map_err(|e| e.to_string())?;
        let (data, shape) = run_first(&s, tensor)?;
        let (oh, ow) = last_two(&shape)?;
        Ok(Channel { data: normalise(&data), width: ow, height: oh })
    }

    pub fn sky(&self, img: &Img) -> Result<Channel, String> {
        let s = self.session("sky")?;
        let input = resize(img, 320, 320);
        let tensor = Tensor::from_array(([1usize, 3, 320, 320], to_chw(&input, Some((IMAGENET_MEAN, IMAGENET_STD))))).map_err(|e| e.to_string())?;
        let (mut data, _) = run_first(&s, tensor)?;
        // Some exports return logits: squash to 0..1 if needed
        if data.iter().any(|&v| (v as f64) < -0.01 || v as f64 > 1.01) {
            for v in data.iter_mut() {
                *v = (1.0 / (1.0 + (-(*v as f64)).exp())) as f32;
            }
        }
        Ok(Channel { data, width: 320, height: 320 })
    }

    pub fn matte(&self, img: &Img) -> Result<Channel, String> {
        let s = self.session("matte")?;
        let scale = 512.0 / img.w.min(img.h) as f64;
        let (w, h) = (round_to(img.w as f64 * scale, 32.0), round_to(img.h as f64 * scale, 32.0));
        let input = resize(img, w, h);
        let tensor = Tensor::from_array(([1usize, 3, h, w], to_chw(&input, Some(([0.5; 3], [0.5; 3]))))).map_err(|e| e.to_string())?;
        let (data, shape) = run_first(&s, tensor)?;
        let (oh, ow) = last_two(&shape)?;
        Ok(Channel { data, width: ow, height: oh })
    }

    pub fn faces(&self, img: &Img) -> Result<Vec<Face>, String> {
        let s = self.session("face")?;
        // The model takes a fixed 640×640 input: letterbox the photo into its top-left
        let scale = 640.0 / img.w.max(img.h) as f64;
        let iw = js_round(img.w as f64 * scale) as usize;
        let ih = js_round(img.h as f64 * scale) as usize;
        let fitted = to_chw(&resize(img, iw, ih), None);
        let plane = 640 * 640;
        let mut canvas = vec![0f32; 3 * plane];
        for c in 0..3 {
            for y in 0..ih {
                let src = c * iw * ih + y * iw;
                canvas[c * plane + y * 640..c * plane + y * 640 + iw].copy_from_slice(&fitted[src..src + iw]);
            }
        }
        let tensor = Tensor::from_array(([1usize, 3, 640, 640], canvas)).map_err(|e| e.to_string())?;
        let mut session = s.lock().unwrap_or_else(|e| e.into_inner());
        let out = session.run(ort::inputs!["input" => tensor]).map_err(|e| e.to_string())?;
        let mut outputs = HashMap::new();
        for (name, value) in out.iter() {
            if let Ok((_, data)) = value.try_extract_tensor::<f32>() {
                outputs.insert(name.to_string(), data.to_vec());
            }
        }
        decode_faces(&outputs, iw, ih)
    }

    /// All masks at one size; a failing model only drops its own mask
    pub fn compute(&self, img: &Img) -> MaskSet {
        let scale = 1f64.min(MASK_SIZE as f64 / img.w.max(img.h) as f64);
        let width = js_round(img.w as f64 * scale) as usize;
        let height = js_round(img.h as f64 * scale) as usize;
        let mut result = MaskSet { width, height, ..Default::default() };
        let jobs: [(&str, MaskFn); 3] = [("depth", Masker::depth), ("sky", Masker::sky), ("subject", Masker::matte)];
        for (name, f) in jobs {
            match f(self, img) {
                Ok(m) => {
                    let resized = resize_channel(&m.data, m.width, m.height, width, height);
                    match name {
                        "depth" => result.depth = Some(resized),
                        "sky" => result.sky = Some(resized),
                        _ => result.subject = Some(resized),
                    }
                }
                Err(e) => log::warn!("Mask {name} failed: {e}"),
            }
        }
        result.faces = self.faces(img).unwrap_or_else(|e| {
            log::warn!("Face detection failed: {e}");
            Vec::new()
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_channel_is_bilinear_with_half_pixel_centres() {
        let src = [0.0f32, 1.0, 2.0, 3.0];
        assert_eq!(resize_channel(&src, 2, 2, 2, 2), src.to_vec());
        let up = resize_channel(&src, 2, 2, 4, 4);
        assert_eq!(up[0], 0.0);
        assert_eq!(up[1], 0.25);
        assert_eq!(up[15], 3.0);
        assert_eq!(resize_channel(&[0.0, 1.0], 2, 1, 1, 1), vec![0.5]);
    }

    #[test]
    fn normalise_spans_zero_to_one() {
        assert_eq!(normalise(&[2.0, 4.0, 3.0]), vec![0.0, 1.0, 0.5]);
        assert_eq!(normalise(&[5.0, 5.0]), vec![0.0, 0.0]);
    }

    #[test]
    fn chw_layout_and_yunet_bgr() {
        let mut img = Img::new(2, 1);
        img.d.copy_from_slice(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        assert_eq!(to_chw(&img, Some(([0.0; 3], [1.0; 3]))), vec![0.1, 0.4, 0.2, 0.5, 0.3, 0.6]);
        let bgr = to_chw(&img, None);
        assert_eq!(bgr[0], (0.3f32 as f64 * 255.0) as f32);
        assert_eq!(bgr[5], (0.4f32 as f64 * 255.0) as f32);
        assert_eq!((round_to(517.4, 14.0), round_to(3.0, 32.0)), (518, 32));
    }

    fn yunet_outputs(hits: &[(usize, usize, f32, [f32; 4])]) -> HashMap<String, Vec<f32>> {
        let mut out = HashMap::new();
        for stride in [8usize, 16, 32] {
            let n = (640 / stride) * (640 / stride);
            let mut cls = vec![0f32; n];
            let obj = vec![1f32; n];
            let mut bbox = vec![0f32; n * 4];
            for &(s, i, score, b) in hits {
                if s == stride {
                    cls[i] = score;
                    bbox[i * 4..i * 4 + 4].copy_from_slice(&b);
                }
            }
            out.insert(format!("cls_{stride}"), cls);
            out.insert(format!("obj_{stride}"), obj);
            out.insert(format!("bbox_{stride}"), bbox);
        }
        out
    }

    #[test]
    fn yunet_decoding_thresholds_suppresses_overlaps_and_rounds() {
        // Two overlapping detections at stride 32 (cell 2,3) and one separate at stride 16
        let cols32 = 20;
        let out = yunet_outputs(&[
            (32, 3 * cols32 + 2, 0.9, [0.5, 0.5, 0.0, 0.2]),
            (32, 3 * cols32 + 3, 0.81, [0.0, 0.5, 0.0, 0.2]),
            (16, 10 * 40 + 30, 0.64, [0.5, 0.5, 0.0, 0.0]), // score 0.8
            (8, 5, 0.5, [0.0; 4]),                          // below 0.75
        ]);
        let faces = decode_faces(&out, 640, 480).unwrap();
        assert_eq!(faces.len(), 2);
        assert_eq!(faces[0].score, 0.949);
        // cx = 2.5 × 32 = 80, bw = 32 → x = 64 / 640
        assert_eq!(faces[0].x, 0.1);
        assert_eq!(faces[0].w, 0.05);
        assert_eq!(faces[1].score, 0.8);
        assert!(decode_faces(&HashMap::new(), 640, 640).is_err());
    }

    #[test]
    #[ignore = "needs MODEL_DIR with depth/sky/matte/face models"]
    fn computes_masks_for_a_synthetic_image() {
        let dir = PathBuf::from(std::env::var("MODEL_DIR").expect("MODEL_DIR"));
        let mut img = Img::new(400, 300);
        for (i, v) in img.d.iter_mut().enumerate() {
            let y = (i / 3) / 400;
            *v = if y < 120 { 0.8 } else { 0.3 };
        }
        let m = Masker::new(dir).compute(&img);
        assert_eq!((m.width, m.height), (400, 300));
        assert!(m.depth.is_some() && m.sky.is_some() && m.subject.is_some());
    }
}
