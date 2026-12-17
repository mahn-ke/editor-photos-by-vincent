//! RAW sources (src/raw-service.js): finds the DNG paired with a JPEG, develops it, fits and
//! caches the baseline (RAW → camera-JPEG look), renders full-resolution sources for saving and
//! previews for RAWs kept as the original. Same cache files as JS (`CACHE_DIR/raw`).

use crate::immich::{js_string, Auth, Immich};
use crate::raw_pairs::{match_pair, pair_key};
use crate::render::{decode_rgb8, encode_plain_jpeg};
use ep_raw::{Baseline, MAX_DELTA_E};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const INFO_VERSION: u32 = 5;
pub const RAW_KEY: &str = "editor-photos-raw";
const MIN_RESOLUTION: f64 = 0.85;

pub struct RawService {
    immich: Immich,
    dir: PathBuf,
    /// One RAW job at a time (each needs ~1 GB at 12 MP), like the single worker in JS
    worker: tokio::sync::Mutex<()>,
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// A RAW to render a JPEG's edit from
pub struct RawSource {
    pub raw_id: String,
    pub baseline: Value,
    pub size: Value,
    pub quality: Value,
}

fn s<'a>(a: &'a Value, k: &str) -> &'a str {
    a.get(k).and_then(|v| v.as_str()).unwrap_or("")
}

impl RawService {
    pub fn new(immich: Immich, cache_dir: &Path) -> RawService {
        let dir = cache_dir.join("raw");
        let _ = std::fs::create_dir_all(&dir);
        RawService { immich, dir, worker: tokio::sync::Mutex::new(()), inflight: Mutex::new(HashMap::new()) }
    }

    fn file(&self, id: &str, ext: &str) -> PathBuf {
        self.dir.join(format!("{id}.{ext}"))
    }
    fn info_file(&self, id: &str) -> PathBuf {
        self.file(id, &format!("v{INFO_VERSION}.json"))
    }

    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).entry(key.to_string()).or_default().clone()
    }

    async fn partner(&self, auth: &Auth, jpeg_id: &str) -> Result<Option<(Value, Value)>, String> {
        let jpeg = self.immich.asset(auth, jpeg_id).await.map_err(|e| e.message())?;
        let Some(key) = pair_key(s(&jpeg, "originalFileName")).filter(|k| k.part == "jpeg") else { return Ok(None) };
        let mut candidates: Vec<Value> = Vec::new();
        if let Some(sid) = jpeg.get("stack").and_then(|st| st.get("id")).and_then(|v| v.as_str()) {
            let stack = self.immich.stack(auth, sid).await.map_err(|e| e.message())?;
            candidates = stack.get("assets").and_then(|a| a.as_array()).cloned().unwrap_or_default();
        }
        if !candidates.iter().any(|a| s(a, "originalFileName").to_ascii_lowercase().ends_with(".dng")) {
            let (items, _) = self.immich.search_metadata(auth, json!({ "originalFileName": key.base, "size": 20, "withExif": true })).await.map_err(|e| e.message())?;
            candidates = items;
        }
        let mut list = vec![jpeg.clone()];
        list.extend(candidates.into_iter().filter(|a| a.get("id") != jpeg.get("id")));
        Ok(match_pair(&list, &key).map(|(_, raw)| (jpeg, raw)))
    }

    /// Downloaded DNGs and camera JPEGs are kept for a week
    fn prune_dngs(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let camera_jpeg = name.ends_with(".jpg") && name[..name.len() - 4].chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-');
            if !name.ends_with(".dng") && !camera_jpeg {
                continue;
            }
            if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                if m.elapsed().is_ok_and(|d| d.as_secs() > 7 * 24 * 3600) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    async fn dng_file(&self, auth: &Auth, raw_id: &str) -> Result<PathBuf, String> {
        let dng = self.file(raw_id, "dng");
        if !dng.exists() {
            self.prune_dngs();
            let bytes = self.immich.original(auth, raw_id).await.map_err(|e| e.message())?;
            std::fs::write(&dng, bytes).map_err(|e| e.to_string())?;
        }
        Ok(dng)
    }

    async fn camera_jpeg(&self, auth: &Auth, jpeg_id: &str) -> Result<Option<PathBuf>, String> {
        let f = self.file(jpeg_id, "jpg");
        if !f.exists() {
            match self.immich.original(auth, jpeg_id).await {
                Ok(bytes) => std::fs::write(&f, bytes).map_err(|e| e.to_string())?,
                Err(e) if e.status().is_some() => return Ok(None),
                Err(e) => return Err(e.message()),
            }
        }
        Ok(Some(f))
    }

    async fn build(&self, auth: &Auth, jpeg_id: &str) -> Result<Value, String> {
        let Some((_, raw)) = self.partner(auth, jpeg_id).await? else { return Ok(json!({ "available": false, "reason": "no-raw" })) };
        let raw_id = s(&raw, "id").to_string();
        let dng = self.dng_file(auth, &raw_id).await?;
        let bytes = self.immich.preview_bytes(auth, jpeg_id).await?;
        let (jw, jh, rgb) = decode_rgb8(&bytes)?;
        let jpeg_file = self.camera_jpeg(auth, jpeg_id).await?;
        let preview_file = self.file(jpeg_id, "preview.f32");
        let fitted = {
            let _one = self.worker.lock().await;
            tokio::task::spawn_blocking(move || ep_raw::fit(&dng, &rgb, jw, jh, jpeg_file.as_deref(), &preview_file)).await.map_err(|e| e.to_string())??
        };
        for line in &fitted.log {
            log::info!("{line}");
        }
        let b = &fitted.baseline;
        let confidence = b.alignment.map_or(0.0, |a| a.confidence);
        let ok = b.median <= MAX_DELTA_E && confidence >= 0.2;
        let bj = b.to_json();
        let info = json!({
            "available": ok,
            "reason": if ok { Value::Null } else { json!("poor-match") },
            "rawAssetId": raw_id,
            "quality": bj["quality"],
            "alignment": bj.get("alignment").cloned().unwrap_or(Value::Null),
            "width": fitted.width,
            "height": fitted.height,
            "cropWidth": fitted.crop_width,
            "cropHeight": fitted.crop_height,
            "baseline": bj,
        });
        std::fs::write(self.info_file(jpeg_id), info.to_string()).map_err(|e| e.to_string())?;
        Ok(info)
    }

    /// The cached match of a JPEG (fitted on first use)
    pub async fn info(&self, auth: &Auth, jpeg_id: &str) -> Result<Value, String> {
        let cached = self.info_file(jpeg_id);
        let read = |f: &Path| std::fs::read_to_string(f).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if let Some(v) = read(&cached) {
            return Ok(v);
        }
        let lock = self.key_lock(jpeg_id);
        let _guard = lock.lock().await;
        if let Some(v) = read(&cached) {
            return Ok(v);
        }
        self.build(auth, jpeg_id).await
    }

    pub fn preview_binary(&self, jpeg_id: &str) -> Option<Vec<u8>> {
        std::fs::read(self.file(jpeg_id, "preview.f32")).ok()
    }

    /// The RAW to render a JPEG's edit from, or None (no RAW, poor match, or a zoom crop)
    pub async fn source_for(&self, auth: &Auth, jpeg: &Value) -> Result<Option<RawSource>, String> {
        let meta = self.info(auth, s(jpeg, "id")).await?;
        if !meta.get("available").is_some_and(crate::immich::truthy) {
            return Ok(None);
        }
        let (crop_w, crop_h) = (meta["cropWidth"].as_f64().unwrap_or(0.0), meta["cropHeight"].as_f64().unwrap_or(0.0));
        let (w, h) = jpeg_size(jpeg, crop_w, crop_h);
        if crop_w != 0.0 && crop_w.max(crop_h) < MIN_RESOLUTION * w.max(h) {
            return Ok(None);
        }
        Ok(Some(RawSource { raw_id: meta.get("rawAssetId").map(js_string).unwrap_or_default(), baseline: meta["baseline"].clone(), size: json!({ "width": w, "height": h }), quality: meta["quality"].clone() }))
    }

    /// Full-resolution 16-bit pixels of the RAW with the camera look, at the JPEG's size
    pub async fn render(&self, auth: &Auth, raw_id: &str, baseline: &Value, size: &Value, jpeg_id: Option<&str>) -> Result<crate::render::Rgb16, String> {
        let jpeg_file = match jpeg_id {
            Some(id) => match self.camera_jpeg(auth, id).await {
                Ok(f) => f,
                Err(e) => {
                    log::warn!("Camera JPEG {id} for RAW detail unavailable: {e}");
                    None
                }
            },
            None => None,
        };
        let dng = self.dng_file(auth, raw_id).await?;
        let baseline = Baseline::from_json(baseline)?;
        let size = match (size.get("width").and_then(|v| v.as_f64()), size.get("height").and_then(|v| v.as_f64())) {
            (Some(w), Some(h)) => Some((w as usize, h as usize)),
            _ => None,
        };
        let _one = self.worker.lock().await;
        let out = tokio::task::spawn_blocking(move || ep_raw::render(&dng, &baseline, size, jpeg_file.as_deref())).await.map_err(|e| e.to_string())??;
        Ok(crate::render::Rgb16 { width: out.width, height: out.height, data: out.data })
    }

    /// A RAW kept as the original: its look as a JPEG preview (cached), or None
    pub async fn preview(&self, auth: &Auth, raw_id: &str) -> Result<Option<Vec<u8>>, String> {
        let cached = self.file(raw_id, &format!("v{INFO_VERSION}.preview.jpg"));
        if let Ok(b) = std::fs::read(&cached) {
            return Ok(Some(b));
        }
        let meta = self.immich.metadata(auth, raw_id).await.map_err(|e| e.message())?;
        let Some(stored) = meta.get(RAW_KEY).filter(|v| v.get("baseline").is_some_and(crate::immich::truthy)) else { return Ok(None) };
        let lock = self.key_lock(&cached.to_string_lossy());
        let _guard = lock.lock().await;
        if let Ok(b) = std::fs::read(&cached) {
            return Ok(Some(b));
        }
        let jpeg_id = stored.get("jpegId").and_then(|v| v.as_str()).map(String::from);
        let px = self.render(auth, raw_id, &stored["baseline"], &stored["size"], jpeg_id.as_deref()).await?;
        let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
            let rgb: Vec<u8> = px.data.iter().map(|v| (v >> 8) as u8).collect();
            // sharp resize({ width: 2048, height: 2048, fit: 'inside' }) also enlarges
            let (nw, nh) = crate::suggest::fit_inside(px.width, px.height, 2048, 2048, true);
            let rgb = if (nw, nh) != (px.width, px.height) { ep_raw::resample::resize_rgb8(&rgb, px.width, px.height, nw, nh) } else { rgb };
            encode_plain_jpeg(&rgb, nw, nh, 90)
        })
        .await
        .map_err(|e| e.to_string())??;
        std::fs::write(&cached, &bytes).map_err(|e| e.to_string())?;
        Ok(Some(bytes))
    }
}

/// The JPEG's pixel size, upright (Immich's width/height may be the sensor's)
fn jpeg_size(jpeg: &Value, crop_w: f64, crop_h: f64) -> (f64, f64) {
    let exif = jpeg.get("exifInfo");
    let pick = |a: Option<&Value>, b: Option<&Value>, fallback: f64| -> f64 {
        let v = a.filter(|v| !v.is_null()).or(b);
        let n = ep_math::js::number(v);
        if n == 0.0 || n.is_nan() {
            fallback
        } else {
            n
        }
    };
    let w = pick(exif.and_then(|e| e.get("exifImageWidth")), jpeg.get("width"), crop_w);
    let h = pick(exif.and_then(|e| e.get("exifImageHeight")), jpeg.get("height"), crop_h);
    if crop_h > crop_w {
        (w.min(h), w.max(h))
    } else {
        (w.max(h), w.min(h))
    }
}
