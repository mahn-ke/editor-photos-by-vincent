// Grades whether an edit improves a photo (port of src/ml/grader.js).
//
// General aesthetic models are weak at ranking near-identical variants of one photo, so no
// single score decides: a candidate must (1) pass cheap guards (no extra clipping, colours not
// pushed into oversaturation), (2) improve both the LAION aesthetic score and CLIP-IQA-style
// "good vs bad photo" prompts, averaged over crops and a mirror image, and (3) clear a minimum
// gain. Personal preference is added later by the learner.
use crate::{hypot, jsnum, models, session, Img};
use ep_math::jsm::{hypot2, js_round};
use ep_math::pipeline::{luminance, resize};
use ort::session::Session;
use ort::value::Tensor;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const MEAN: [f64; 3] = [0.48145466, 0.4578275, 0.40821073];
const STD: [f64; 3] = [0.26862954, 0.26130258, 0.27577711];
pub const SIZE: usize = 224;

struct Head {
    weight: Vec<f64>,
    bias: f64,
}

struct Prompts {
    // (positive, negative) text embeddings per prompt pair
    pairs: Vec<(String, Vec<f64>, Vec<f64>)>,
}

fn floats(v: &Value) -> Vec<f64> {
    v.as_array().map(|a| a.iter().filter_map(Value::as_f64).collect()).unwrap_or_default()
}

fn head() -> &'static Head {
    static HEAD: OnceLock<Head> = OnceLock::new();
    HEAD.get_or_init(|| {
        let v: Value = serde_json::from_str(include_str!("../data/laion-aesthetic-vit-b-32.json")).expect("aesthetic head JSON");
        Head { weight: floats(&v["weight"]), bias: v["bias"].as_f64().unwrap_or(0.0) }
    })
}

fn prompts() -> &'static Prompts {
    static PROMPTS: OnceLock<Prompts> = OnceLock::new();
    PROMPTS.get_or_init(|| {
        let v: Value = serde_json::from_str(include_str!("../data/clip-prompts.json")).expect("CLIP prompts JSON");
        let pairs = v["pairs"]
            .as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, p)| (k.clone(), floats(&p["embeddings"][0]), floats(&p["embeddings"][1])))
                    .collect()
            })
            .unwrap_or_default();
        Prompts { pairs }
    })
}

impl Prompts {
    fn get(&self, key: &str) -> Option<(&[f64], &[f64])> {
        self.pairs.iter().find(|(k, _, _)| k == key).map(|(_, p, n)| (p.as_slice(), n.as_slice()))
    }
}

/// The grader's scores of one image. Stored score objects (SQLite `scores` column) may lack
/// keys: a missing key is NaN here, `get` answers None for it (JS `undefined`), `to_json` omits it.
#[derive(Clone, Debug, PartialEq)]
pub struct Scores {
    pub aesthetic: f64,
    pub quality: f64,
    pub beauty: f64,
    pub natural: f64,
    pub exposure: f64,
    pub level: f64,
    pub screen: f64,
    pub night: f64,
    pub clipped: f64,
    pub colourfulness: f64,
    pub embedding: Option<Vec<f64>>,
}

pub const SCORE_KEYS: [&str; 10] = ["aesthetic", "quality", "beauty", "natural", "exposure", "level", "screen", "night", "clipped", "colourfulness"];

impl Default for Scores {
    fn default() -> Self {
        Scores {
            aesthetic: f64::NAN,
            quality: f64::NAN,
            beauty: f64::NAN,
            natural: f64::NAN,
            exposure: f64::NAN,
            level: f64::NAN,
            screen: f64::NAN,
            night: f64::NAN,
            clipped: f64::NAN,
            colourfulness: f64::NAN,
            embedding: None,
        }
    }
}

impl Scores {
    fn slot(&mut self, key: &str) -> Option<&mut f64> {
        Some(match key {
            "aesthetic" => &mut self.aesthetic,
            "quality" => &mut self.quality,
            "beauty" => &mut self.beauty,
            "natural" => &mut self.natural,
            "exposure" => &mut self.exposure,
            "level" => &mut self.level,
            "screen" => &mut self.screen,
            "night" => &mut self.night,
            "clipped" => &mut self.clipped,
            "colourfulness" => &mut self.colourfulness,
            _ => return None,
        })
    }

    /// `scores[key]`: None when the key is missing (or not a number)
    pub fn get(&self, key: &str) -> Option<f64> {
        let v = match key {
            "aesthetic" => self.aesthetic,
            "quality" => self.quality,
            "beauty" => self.beauty,
            "natural" => self.natural,
            "exposure" => self.exposure,
            "level" => self.level,
            "screen" => self.screen,
            "night" => self.night,
            "clipped" => self.clipped,
            "colourfulness" => self.colourfulness,
            _ => return None,
        };
        (!v.is_nan()).then_some(v)
    }

    /// JSON in the JS key order: aesthetic … colourfulness[, embedding]
    pub fn to_json(&self, with_embedding: bool) -> Value {
        let mut m = Map::new();
        for k in SCORE_KEYS {
            if let Some(v) = self.get(k) {
                m.insert(k.to_string(), jsnum(v));
            }
        }
        if with_embedding {
            if let Some(e) = &self.embedding {
                m.insert("embedding".into(), Value::Array(e.iter().map(|&v| jsnum(v)).collect()));
            }
        }
        Value::Object(m)
    }

    /// A stored score object; unknown keys are ignored, missing ones stay missing
    pub fn from_json(v: &Value) -> Scores {
        let mut s = Scores::default();
        if let Some(o) = v.as_object() {
            for (k, val) in o {
                if let (Some(slot), Some(x)) = (s.slot(k), val.as_f64()) {
                    *slot = x;
                }
            }
            s.embedding = o.get("embedding").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect());
        }
        s
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub improved: bool,
    pub gain: f64,
    pub reasons: Vec<String>,
    pub aesthetic: f64,
    pub prompts: f64,
}

impl Verdict {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "improved": self.improved,
            "gain": jsnum(self.gain),
            "reasons": self.reasons,
            "aesthetic": jsnum(self.aesthetic),
            "prompts": jsnum(self.prompts),
        })
    }
}

fn crop_square(img: &Img, cx: f64, cy: f64, side: usize) -> Img {
    let mut out = Img::new(side, side);
    let x0 = js_round(cx - side as f64 / 2.0) as isize;
    let y0 = js_round(cy - side as f64 / 2.0) as isize;
    for y in 0..side {
        let src = ((y0 + y as isize) * img.w as isize + x0) * 3;
        if src < 0 {
            continue;
        }
        let src = src as usize;
        let end = (src + side * 3).min(img.d.len());
        if src >= end {
            continue;
        }
        out.d[y * side * 3..y * side * 3 + (end - src)].copy_from_slice(&img.d[src..end]);
    }
    out
}

/// CLIP-style views: centre crop plus the two ends along the long side
pub fn views(img: &Img) -> Vec<Img> {
    let side = img.w.min(img.h) as f64;
    let scale = SIZE as f64 / side;
    let w = (SIZE as f64).max(js_round(img.w as f64 * scale)) as usize;
    let h = (SIZE as f64).max(js_round(img.h as f64 * scale)) as usize;
    let small = resize(img, w, h);
    let s = SIZE as f64;
    let (sw, sh) = (small.w as f64, small.h as f64);
    let centres = if small.w > small.h {
        [(sw / 2.0, s / 2.0), (s / 2.0, s / 2.0), (sw - s / 2.0, s / 2.0)]
    } else {
        [(s / 2.0, sh / 2.0), (s / 2.0, s / 2.0), (s / 2.0, sh - s / 2.0)]
    };
    centres.iter().map(|&(cx, cy)| crop_square(&small, cx, cy, SIZE)).collect()
}

/// NCHW float32 tensor data of (view, mirrored?) pairs, normalised like CLIP
pub fn to_tensor_data(batch: &[(&Img, bool)]) -> Vec<f32> {
    let mut data = vec![0f32; batch.len() * 3 * SIZE * SIZE];
    for (b, (img, mirror)) in batch.iter().enumerate() {
        for y in 0..SIZE {
            for x in 0..SIZE {
                let sx = if *mirror { SIZE - 1 - x } else { x };
                let j = (y * SIZE + sx) * 3;
                for c in 0..3 {
                    data[((b * 3 + c) * SIZE + y) * SIZE + x] = ((img.d[j + c] as f64 - MEAN[c]) / STD[c]) as f32;
                }
            }
        }
    }
    data
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).fold(0.0, |s, (v, w)| s + v * w)
}

fn normalise(v: &[f64]) -> Vec<f64> {
    let n = hypot(v);
    let n = if n == 0.0 || n.is_nan() { 1.0 } else { n };
    v.iter().map(|x| x / n).collect()
}

/// Cheap, deterministic guard statistics: (clipped share, Hasler–Süsstrunk colourfulness)
pub fn pixel_stats(img: &Img) -> (f64, f64) {
    let l = luminance(img);
    let d = &img.d;
    let n = l.len();
    let mut clipped = 0usize;
    let (mut rg2, mut yb2, mut rgm, mut ybm) = (0f64, 0f64, 0f64, 0f64);
    for (p, &lp) in l.iter().enumerate() {
        let j = p * 3;
        if lp as f64 > 0.985 || (lp as f64) < 0.01 {
            clipped += 1;
        }
        let (r, g, b) = (d[j] as f64, d[j + 1] as f64, d[j + 2] as f64);
        let rg = r - g;
        let yb = 0.5 * (r + g) - b;
        rgm += rg;
        ybm += yb;
        rg2 += rg * rg;
        yb2 += yb * yb;
    }
    let nf = n as f64;
    rgm /= nf;
    ybm /= nf;
    let srg = 0f64.max(rg2 / nf - rgm * rgm).sqrt();
    let syb = 0f64.max(yb2 / nf - ybm * ybm).sqrt();
    (clipped as f64 / nf, hypot2(srg, syb) + 0.3 * hypot2(rgm, ybm))
}

/// Scores from the six normalised view embeddings (no pixel statistics, no embedding)
pub fn score_embeddings(embeddings: &[Vec<f64>]) -> Scores {
    let len = embeddings.len() as f64;
    let mean = |f: &dyn Fn(&[f64]) -> f64| embeddings.iter().fold(0.0, |s, e| s + f(e)) / len;
    let p = prompts();
    let prompt = |key: &str| match p.get(key) {
        Some((pos, neg)) => mean(&|e: &[f64]| {
            let a = 100.0 * dot(e, pos);
            let b = 100.0 * dot(e, neg);
            1.0 / (1.0 + (b - a).exp())
        }),
        None => 0.0,
    };
    let h = head();
    Scores {
        aesthetic: mean(&|e: &[f64]| dot(e, &h.weight) + h.bias),
        quality: prompt("quality"),
        beauty: prompt("beauty"),
        natural: prompt("natural"),
        exposure: prompt("exposure"),
        level: prompt("level"),
        screen: prompt("screen"),
        night: prompt("night"),
        clipped: f64::NAN,
        colourfulness: f64::NAN,
        embedding: None,
    }
}

/// Decides whether `candidate` improves on `original`
pub fn judge(original: &Scores, candidate: &Scores, mono: bool, straighten: bool) -> Verdict {
    let val = |s: &Scores, k: &str| s.get(k).unwrap_or(f64::NAN);
    let d = |k: &str| val(candidate, k) - val(original, k);
    let mut reasons = Vec::new();
    if d("clipped") > 0.01 {
        reasons.push("clips highlights or shadows".to_string());
    }
    if !mono && d("natural") < -0.15 {
        reasons.push("colours look unnatural".to_string());
    }
    let (oc, cc) = (val(original, "colourfulness"), val(candidate, "colourfulness"));
    if !mono && cc > (oc * 1.6).max(oc + 0.12) {
        reasons.push("oversaturated".to_string());
    }
    let aesthetic = d("aesthetic");
    let prompts = (d("quality") + d("beauty") + d("exposure")) / 3.0;
    if aesthetic <= 0.0 {
        reasons.push("lower aesthetic score".to_string());
    }
    if prompts <= 0.0 {
        reasons.push("CLIP prompts prefer the original".to_string());
    }
    if straighten && d("level") < 0.0 {
        reasons.push("not more level".to_string());
    }
    let gain = aesthetic + prompts * 4.0 + if straighten { 0f64.max(d("level")) * 2.0 } else { 0.0 };
    let r3 = |v: f64| js_round(v * 1000.0) / 1000.0;
    Verdict { improved: reasons.is_empty() && gain >= 0.04, gain: r3(gain), reasons, aesthetic: r3(aesthetic), prompts: r3(prompts) }
}

pub struct Grader {
    model_dir: PathBuf,
    session: Mutex<Option<Session>>,
}

impl Grader {
    pub fn new(model_dir: PathBuf) -> Grader {
        Grader { model_dir, session: Mutex::new(None) }
    }

    /// Loads the CLIP vision model (downloading it on first use)
    pub fn load(&self) -> Result<(), String> {
        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let file = models::ensure_model("clip-vision", &self.model_dir)?;
            *guard = Some(session::create(&file, 2)?);
        }
        Ok(())
    }

    /// Normalised CLIP embeddings over 3 crops × 2 mirrors
    pub fn embed(&self, img: &Img) -> Result<Vec<Vec<f64>>, String> {
        self.load()?;
        let v = views(img);
        let batch: Vec<(&Img, bool)> = v.iter().flat_map(|img| [(img, false), (img, true)]).collect();
        let data = to_tensor_data(&batch);
        let tensor = Tensor::from_array(([batch.len(), 3, SIZE, SIZE], data)).map_err(|e| e.to_string())?;
        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let s = guard.as_mut().ok_or("CLIP session not loaded")?;
        let input = s.inputs()[0].name().to_string();
        let first_output = s.outputs()[0].name().to_string();
        let out = s.run(ort::inputs![input => tensor]).map_err(|e| e.to_string())?;
        let value = out.get("image_embeds").unwrap_or(&out[first_output.as_str()]);
        let (shape, flat) = value.try_extract_tensor::<f32>().map_err(|e| e.to_string())?;
        let dim = *shape.last().ok_or("CLIP output has no shape")? as usize;
        Ok((0..batch.len()).map(|b| normalise(&flat[b * dim..(b + 1) * dim].iter().map(|&x| x as f64).collect::<Vec<_>>())).collect())
    }

    pub fn score(&self, img: &Img) -> Result<Scores, String> {
        let embeddings = self.embed(img)?;
        Ok(scores_of(img, &embeddings))
    }
}

/// `score` once the embeddings are known: prompt scores, pixel statistics and the mean
/// embedding (rounded to 3 decimals), which groups photos of the same subject
pub fn scores_of(img: &Img, embeddings: &[Vec<f64>]) -> Scores {
    let mut s = score_embeddings(embeddings);
    let (clipped, colourfulness) = pixel_stats(img);
    s.clipped = clipped;
    s.colourfulness = colourfulness;
    let len = embeddings.len() as f64;
    let mean: Vec<f64> = (0..embeddings[0].len()).map(|i| embeddings.iter().fold(0.0, |acc, e| acc + e[i]) / len).collect();
    s.embedding = Some(normalise(&mean).iter().map(|v| js_round(v * 1000.0) / 1000.0).collect());
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: usize, h: usize) -> Img {
        let mut img = Img::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let j = (y * w + x) * 3;
                img.d[j] = x as f32 / w as f32;
                img.d[j + 1] = y as f32 / h as f32;
                img.d[j + 2] = 0.5;
            }
        }
        img
    }

    fn scores(aesthetic: f64, quality: f64, clipped: f64, colourfulness: f64) -> Scores {
        Scores { aesthetic, quality, beauty: quality, natural: 0.5, exposure: quality, level: 0.5, screen: 0.0, night: 0.0, clipped, colourfulness, embedding: None }
    }

    #[test]
    fn pixel_stats_of_grey_and_colour() {
        let mut grey = Img::new(4, 4);
        grey.d.fill(0.5);
        assert_eq!(pixel_stats(&grey), (0.0, 0.0));
        grey.d.fill(1.0);
        assert_eq!(pixel_stats(&grey).0, 1.0);
        // Values checked against grader.js pixelStats on the same 8×6 gradient
        let (c, f) = pixel_stats(&gradient(8, 6));
        assert_eq!(c, 0.0);
        assert!((f - 0.47420599781298767).abs() < 1e-12, "{f}");
    }

    #[test]
    fn views_are_three_224_squares_along_the_long_side() {
        let img = gradient(448, 300);
        let v = views(&img);
        assert_eq!(v.len(), 3);
        assert!(v.iter().all(|x| x.w == SIZE && x.h == SIZE));
        // Left end starts at x=0 of the resized image; right end at its right edge
        assert!(v[1].d[0] < 0.01 && v[2].d[(SIZE - 1) * 3] > 0.99);
        let tall = views(&gradient(300, 448));
        assert!(tall[1].d[1] < 0.01 && tall[2].d[((SIZE - 1) * SIZE) * 3 + 1] > 0.99);
    }

    #[test]
    fn mirrored_views_flip_horizontally() {
        let img = gradient(224, 224);
        let d = to_tensor_data(&[(&img, false), (&img, true)]);
        let plane = SIZE * SIZE;
        assert_eq!(d[0], d[3 * plane + SIZE - 1]);
        assert_eq!(d[0], ((0.0 - MEAN[0]) / STD[0]) as f32);
    }

    #[test]
    fn judge_follows_the_guards_and_rounds_like_js() {
        let base = scores(5.0, 0.5, 0.0, 0.2);
        let better = scores(5.1, 0.52, 0.0, 0.25);
        let v = judge(&base, &better, false, false);
        assert!(v.improved);
        assert_eq!(v.gain, 0.18);
        assert_eq!(v.prompts, 0.02);
        let clipped = scores(5.1, 0.52, 0.05, 0.25);
        assert_eq!(judge(&base, &clipped, false, false).reasons, vec!["clips highlights or shadows"]);
        let garish = scores(5.1, 0.52, 0.0, 0.5);
        assert!(judge(&base, &garish, false, false).reasons.contains(&"oversaturated".to_string()));
        assert!(judge(&base, &garish, true, false).improved, "mono skips the colour guards");
        let worse = scores(4.9, 0.4, 0.0, 0.2);
        let v = judge(&base, &worse, false, true);
        assert_eq!(v.reasons, vec!["lower aesthetic score", "CLIP prompts prefer the original"]);
    }

    #[test]
    fn score_json_keeps_js_order_and_drops_missing_keys() {
        let mut s = scores(5.0, 0.5, 0.0, 0.25);
        s.embedding = Some(vec![1.0, 0.0]);
        let text = s.to_json(true).to_string();
        assert!(text.starts_with(r#"{"aesthetic":5,"quality":0.5,"beauty":0.5,"natural":0.5,"exposure":0.5,"level":0.5,"screen":0,"night":0,"clipped":0,"colourfulness":0.25,"embedding":[1,0]}"#));
        let stored = Scores::from_json(&serde_json::json!({ "aesthetic": 5.5 }));
        assert_eq!(stored.get("aesthetic"), Some(5.5));
        assert_eq!(stored.get("quality"), None);
        assert_eq!(stored.to_json(true).to_string(), r#"{"aesthetic":5.5}"#);
    }

    #[test]
    fn prompt_and_head_data_are_embedded() {
        assert_eq!(head().weight.len(), 512);
        for k in ["quality", "beauty", "natural", "exposure", "level", "screen", "night"] {
            let (p, n) = prompts().get(k).unwrap();
            assert_eq!((p.len(), n.len()), (512, 512), "{k}");
        }
    }

    #[test]
    #[ignore = "needs MODEL_DIR with clip-vision.onnx"]
    fn scores_a_synthetic_image() {
        let dir = PathBuf::from(std::env::var("MODEL_DIR").expect("MODEL_DIR"));
        let s = Grader::new(dir).score(&gradient(320, 240)).unwrap();
        assert!(s.aesthetic > 0.0 && s.aesthetic < 10.0);
        assert_eq!(s.embedding.unwrap().len(), 512);
    }
}
