//! Cached Tools masks per asset (src/mask-store.js): 8-bit PNGs plus a small JSON with face boxes
//! and coverage, computed from Immich's preview (or a kept RAW's camera look).
//!
//! Deliberate difference: sharp wrote the PNGs as 3-channel RGB and mask-store.js read them back
//! interleaved, so the server-side render used a horizontally squashed mask. Rust writes 1-channel
//! PNGs and reads either kind correctly (first channel per pixel).

use crate::immich::{Auth, Immich};
use crate::raw_service::RawService;
use crate::render::{decode_rgb8, encode_grey_png};
use ep_math::js::num;
use ep_math::tools::{Face, Masks};
use ep_ml::masks::Masker;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const MASK_KINDS: [&str; 3] = ["sky", "subject", "depth"];

pub struct MaskStore {
    masker: Arc<Masker>,
    immich: Immich,
    raw: Arc<RawService>,
    dir: PathBuf,
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl MaskStore {
    pub fn new(masker: Arc<Masker>, immich: Immich, cache_dir: &Path, raw: Arc<RawService>) -> MaskStore {
        let dir = cache_dir.join("masks");
        let _ = std::fs::create_dir_all(&dir);
        MaskStore { masker, immich, raw, dir, inflight: Mutex::new(HashMap::new()) }
    }

    fn file(&self, asset_id: &str, name: &str) -> PathBuf {
        self.dir.join(format!("{asset_id}-{name}"))
    }

    async fn build(&self, auth: &Auth, asset_id: &str) -> Result<Value, String> {
        let bytes = match self.raw.preview(auth, asset_id).await? {
            Some(b) => b,
            None => self.immich.preview_bytes(auth, asset_id).await?,
        };
        let masker = self.masker.clone();
        let masks = tokio::task::spawn_blocking(move || -> Result<ep_ml::masks::MaskSet, String> {
            let (w, h, rgb) = decode_rgb8(&bytes)?;
            Ok(masker.compute(&ep_math::pipeline::from_rgb(&rgb, w, h, 255.0)))
        })
        .await
        .map_err(|e| e.to_string())??;
        let mut coverage = Map::new();
        let mut kinds = Vec::new();
        for kind in MASK_KINDS {
            let m = match kind {
                "sky" => &masks.sky,
                "subject" => &masks.subject,
                _ => &masks.depth,
            };
            let Some(m) = m else { continue };
            let px: Vec<u8> = m.iter().map(|&v| ep_math::jsm::js_round(1f64.min(0f64.max(v as f64)) * 255.0) as u8).collect();
            std::fs::write(self.file(asset_id, &format!("{kind}.png")), encode_grey_png(&px, masks.width, masks.height)?).map_err(|e| e.to_string())?;
            let over = m.iter().filter(|&&v| v > 0.5).count();
            coverage.insert(kind.into(), num(over as f64 / m.len() as f64));
            kinds.push(kind);
        }
        let info = json!({
            "width": masks.width,
            "height": masks.height,
            "faces": masks.faces.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
            "kinds": kinds,
            "coverage": coverage,
        });
        std::fs::write(self.file(asset_id, "info.json"), info.to_string()).map_err(|e| e.to_string())?;
        let pct = |k: &str| ep_math::jsm::js_round(coverage.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0) * 100.0);
        log::info!("Masks ready for {asset_id}: sky {}%, subject {}%, {} face(s)", pct("sky"), pct("subject"), masks.faces.len());
        Ok(info)
    }

    /// The masks' info (computed on first use)
    pub async fn info(&self, auth: &Auth, asset_id: &str) -> Result<Value, String> {
        let cached = self.file(asset_id, "info.json");
        let read = |f: &Path| std::fs::read_to_string(f).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if let Some(v) = read(&cached) {
            return Ok(v);
        }
        let lock = self.inflight.lock().unwrap_or_else(|e| e.into_inner()).entry(asset_id.to_string()).or_default().clone();
        let _guard = lock.lock().await;
        if let Some(v) = read(&cached) {
            return Ok(v);
        }
        self.build(auth, asset_id).await
    }

    pub fn png(&self, asset_id: &str, kind: &str) -> Option<Vec<u8>> {
        if !MASK_KINDS.contains(&kind) {
            return None;
        }
        std::fs::read(self.file(asset_id, &format!("{kind}.png"))).ok()
    }

    /// Masks as floats for the renderer
    pub async fn load(&self, auth: &Auth, asset_id: &str) -> Result<Masks, String> {
        let meta = self.info(auth, asset_id).await?;
        let mut masks = Masks { width: meta["width"].as_u64().unwrap_or(0) as usize, height: meta["height"].as_u64().unwrap_or(0) as usize, ..Default::default() };
        masks.faces = meta["faces"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|f| {
                        let g = |k: &str| f.get(k).and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
                        Face { x: g("x"), y: g("y"), w: g("w"), h: g("h"), score: g("score") }
                    })
                    .collect()
            })
            .unwrap_or_default();
        for kind in meta["kinds"].as_array().into_iter().flatten().filter_map(|k| k.as_str()) {
            let bytes = self.png(asset_id, kind).ok_or_else(|| format!("Mask {kind} of {asset_id} is missing"))?;
            let img = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
            let grey = img.to_luma8();
            // RGB PNGs written by sharp are grey: luma of equal channels is the first channel
            let first: Vec<f32> = match &img {
                image::DynamicImage::ImageRgb8(b) => b.pixels().map(|p| (p.0[0] as f64 / 255.0) as f32).collect(),
                image::DynamicImage::ImageRgba8(b) => b.pixels().map(|p| (p.0[0] as f64 / 255.0) as f32).collect(),
                _ => grey.as_raw().iter().map(|&v| (v as f64 / 255.0) as f32).collect(),
            };
            match kind {
                "sky" => masks.sky = Some(first),
                "subject" => masks.subject = Some(first),
                "depth" => masks.depth = Some(first),
                _ => {}
            }
        }
        Ok(masks)
    }
}
