//! Saving edits as Immich versions, switching the shown version and discarding them
//! (src/edits.js). Layout in Immich:
//! - the original keeps metadata `editor-photos` = { v: 1, edits: [{ id, createdAt, source, renderedAssetId, recipe, from }] }
//! - each rendered version is a JPEG with metadata `editor-photos-render` = { v: 1, originalId, editId }
//! - original, versions (and a RAW sibling) share one stack; its primary is the version shown

use crate::error::{AppError, AppResult};
use crate::immich::{js_string, truthy, Auth, Immich, Upload};
use crate::mask_store::MaskStore;
use crate::raw_service::{RawService, RAW_KEY};
use crate::render::{decode, encode_jpeg, exif_dates, Rgb16};
use crate::suggest::Suggester;
use ep_math::recipe;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

pub const EDITS_KEY: &str = "editor-photos";
pub const RENDER_KEY: &str = "editor-photos-render";

/// `stripExtension`: the file name without extension, safe characters only, ≤ 120
pub fn strip_extension(name: &str) -> String {
    let name = if name.is_empty() { "photo" } else { name };
    let base = match name.rfind('.') {
        Some(i) if i + 1 < name.len() => &name[..i],
        _ => name,
    };
    let mut out = String::new();
    let mut in_run = false;
    for c in base.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    let cut: String = out.chars().take(120).collect();
    if cut.is_empty() {
        "photo".into()
    } else {
        cut
    }
}

fn s<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str())
}
fn stack_id(a: &Value) -> Option<String> {
    a.get("stack").and_then(|st| st.get("id")).filter(|v| truthy(v)).map(js_string)
}

#[derive(Clone)]
struct Job {
    id: String,
    user_id: String,
    status: &'static str,
    step: String,
    result: Value,
    error: Value,
    created_at: i64,
    unauthorized: Option<bool>,
}

impl Job {
    fn json(&self) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), json!(self.id));
        o.insert("userId".into(), json!(self.user_id));
        o.insert("status".into(), json!(self.status));
        o.insert("step".into(), json!(self.step));
        o.insert("result".into(), self.result.clone());
        o.insert("error".into(), self.error.clone());
        o.insert("createdAt".into(), json!(self.created_at));
        if let Some(u) = self.unauthorized {
            o.insert("unauthorized".into(), json!(u));
        }
        Value::Object(o)
    }
}

/// Runs after a successful save with its result (accepting the suggestion, retiring trashed photos)
pub type OnDone = Box<dyn FnOnce(&Value) -> Result<(), String> + Send + Sync>;

/// What a save needs; `on_done` runs after a successful save
pub struct SaveRequest {
    pub token: String,
    pub user_id: String,
    pub original_id: String,
    pub recipe: Value,
    pub source: String,
    pub replace: bool,
    pub trash: Vec<String>,
    pub keep_raw: bool,
    pub on_done: Option<OnDone>,
}

struct Source {
    decoded: Rgb16,
    from: &'static str,
    raw: Option<crate::raw_service::RawSource>,
    raw_id: Option<String>,
}

pub struct Editor {
    immich: Immich,
    mask_store: Arc<MaskStore>,
    raw_service: Option<Arc<RawService>>,
    suggester: Arc<Suggester>,
    jobs: Mutex<Vec<Job>>,
    queue: tokio::sync::Mutex<()>,
    render_lock: Arc<Mutex<()>>,
}

impl Editor {
    pub fn new(immich: Immich, mask_store: Arc<MaskStore>, raw_service: Option<Arc<RawService>>, suggester: Arc<Suggester>) -> Editor {
        Editor { immich, mask_store, raw_service, suggester, jobs: Mutex::new(Vec::new()), queue: tokio::sync::Mutex::new(()), render_lock: Arc::new(Mutex::new(())) }
    }

    /// The edit events main.js forwards to the suggester
    fn on_event(&self, kind: &str, user_id: &str, original_id: &str, recipe: &Value, source: &str, edit_id: &str) {
        if user_id.is_empty() {
            return;
        }
        match kind {
            "manual-edit" => self.suggester.manual_edit(user_id, original_id, recipe),
            "version-discarded" => self.suggester.discarded_version(user_id, original_id, source, edit_id),
            _ => {}
        }
    }

    async fn edits_of(&self, auth: &Auth, original_id: &str) -> AppResult<Vec<Value>> {
        let meta = self.immich.metadata(auth, original_id).await?;
        Ok(meta.get(EDITS_KEY).and_then(|v| v.get("edits")).and_then(|e| e.as_array()).cloned().unwrap_or_default())
    }

    async fn write_edits(&self, auth: &Auth, original_id: &str, edits: &[Value]) -> AppResult<()> {
        if edits.is_empty() {
            self.immich.delete_metadata(auth, original_id, EDITS_KEY).await?;
        } else {
            self.immich.set_metadata(auth, original_id, EDITS_KEY, json!({ "v": 1, "edits": edits })).await?;
        }
        Ok(())
    }

    /// Any asset of a stack (original or rendered version) leads to the original
    pub async fn resolve_original(&self, auth: &Auth, asset_id: &str) -> AppResult<String> {
        let meta = self.immich.metadata(auth, asset_id).await?;
        let pointer = meta.get(RENDER_KEY).and_then(|p| p.get("originalId")).filter(|v| truthy(v)).map(js_string);
        Ok(match pointer {
            Some(p) if p != asset_id => p,
            _ => asset_id.to_string(),
        })
    }

    async fn raw_source(&self, auth: &Auth, original: &Value) -> Option<Source> {
        let rs = self.raw_service.as_ref()?;
        let id = s(original, "id").unwrap_or_default().to_string();
        let attempt = async {
            let meta = self.immich.metadata(auth, &id).await.map_err(|e| e.message())?;
            if let Some(stored) = meta.get(RAW_KEY).filter(|v| v.get("baseline").is_some_and(truthy)) {
                let jpeg = stored.get("jpegId").and_then(|v| v.as_str()).map(String::from);
                let decoded = rs.render(auth, &id, &stored["baseline"], &stored["size"], jpeg.as_deref()).await?;
                return Ok::<_, String>(Some(Source { decoded, from: "raw", raw: None, raw_id: Some(id.clone()) }));
            }
            if s(original, "originalFileName").unwrap_or("").to_ascii_lowercase().ends_with(".dng") {
                return Ok(None);
            }
            let Some(raw) = rs.source_for(auth, original).await? else { return Ok(None) };
            let decoded = rs.render(auth, &raw.raw_id, &raw.baseline, &raw.size, Some(&id)).await?;
            let raw_id = raw.raw_id.clone();
            Ok(Some(Source { decoded, from: "raw", raw: Some(raw), raw_id: Some(raw_id) }))
        };
        match attempt.await {
            Ok(src) => src,
            Err(e) => {
                log::warn!("RAW source for {id} failed, using the JPEG: {e}");
                None
            }
        }
    }

    async fn source_pixels(&self, auth: &Auth, original: &Value) -> AppResult<Source> {
        if let Some(raw) = self.raw_source(auth, original).await {
            return Ok(raw);
        }
        let id = s(original, "id").unwrap_or_default().to_string();
        let first = async {
            let bytes = self.immich.original(auth, &id).await.map_err(|e| e.message())?;
            tokio::task::spawn_blocking(move || decode(&bytes)).await.map_err(|e| e.to_string())?
        };
        match first.await {
            Ok(decoded) => Ok(Source { decoded, from: "original", raw: None, raw_id: None }),
            Err(e) => {
                // HEIC/RAW originals we can't read: Immich's largest derivative instead
                log::warn!("Rendering {id} from Immich's preview: {e}");
                let response = self.immich.media(auth, &id, "preview", None, None).await?;
                if !response.status().is_success() {
                    return Err(AppError::other(format!("No usable source image ({})", response.status().as_u16())));
                }
                let bytes = response.bytes().await.map_err(|e| AppError::other(e.to_string()))?.to_vec();
                let decoded = tokio::task::spawn_blocking(move || decode(&bytes)).await.map_err(|e| AppError::other(e.to_string()))??;
                Ok(Source { decoded, from: "preview", raw: None, raw_id: None })
            }
        }
    }

    pub async fn context(&self, token: &str, asset_id: &str) -> AppResult<Value> {
        let auth = Auth::from(token);
        let original_id = self.resolve_original(&auth, asset_id).await?;
        let original = self.immich.asset(&auth, &original_id).await?;
        let edits = self.edits_of(&auth, &original_id).await?;
        let stack = match stack_id(&original) {
            Some(sid) => self.immich.stack(&auth, &sid).await.ok(),
            None => None,
        };
        let primary = stack.as_ref().and_then(|st| st.get("primaryAssetId")).filter(|v| !v.is_null()).map(js_string).unwrap_or_else(|| original_id.clone());
        let shown = edits.iter().find(|e| e.get("renderedAssetId").map(js_string).as_deref() == Some(primary.as_str()));
        let names = recipe::filter_names();
        let mut o = Map::new();
        let pick = |a: &Value, keys: &[(&str, Option<&str>)]| -> Option<Value> {
            for (k, sub) in keys {
                let v = match sub {
                    Some(sk) => a.get(*k).and_then(|x| x.get(*sk)),
                    None => a.get(*k),
                };
                if let Some(v) = v.filter(|v| !v.is_null()) {
                    return Some(v.clone());
                }
            }
            None
        };
        let mut orig = Map::new();
        for (key, src) in [("id", "id"), ("fileName", "originalFileName"), ("type", "type")] {
            if let Some(v) = original.get(src) {
                orig.insert(key.into(), v.clone());
            }
        }
        orig.insert("width".into(), pick(&original, &[("width", None), ("exifInfo", Some("exifImageWidth"))]).unwrap_or(Value::Null));
        orig.insert("height".into(), pick(&original, &[("height", None), ("exifInfo", Some("exifImageHeight"))]).unwrap_or(Value::Null));
        // `localDateTime ?? fileCreatedAt`: undefined leaves the key out, like JSON.stringify
        let taken = original.get("localDateTime").filter(|v| !v.is_null()).or_else(|| original.get("fileCreatedAt"));
        if let Some(t) = taken {
            orig.insert("takenAt".into(), t.clone());
        }
        if let Some(m) = original.get("originalMimeType") {
            orig.insert("mime".into(), m.clone());
        }
        o.insert("original".into(), Value::Object(orig));
        o.insert("editable".into(), json!(s(&original, "type") == Some("IMAGE")));
        let oid = original.get("id").map(js_string).unwrap_or_default();
        let raw_meta = self.immich.metadata(&auth, &oid).await?;
        let preview_url = if raw_meta.get(RAW_KEY).and_then(|r| r.get("baseline")).is_some_and(truthy) { format!("/api/edit/{oid}/look.jpg") } else { format!("/media/{oid}/preview") };
        o.insert("previewUrl".into(), json!(preview_url));
        o.insert("stackId".into(), stack.as_ref().and_then(|st| st.get("id")).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null));
        o.insert("shownEditId".into(), shown.and_then(|e| e.get("id")).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null));
        let base = shown.or(edits.last()).and_then(|e| e.get("recipe")).filter(|v| !v.is_null()).cloned().unwrap_or(json!({}));
        o.insert("recipe".into(), recipe::normalize(&base));
        let list: Vec<Value> = edits
            .iter()
            .map(|e| {
                let mut m = Map::new();
                for k in ["id", "createdAt", "source", "renderedAssetId"] {
                    if let Some(v) = e.get(k) {
                        m.insert(k.into(), v.clone());
                    }
                }
                m.insert("summary".into(), json!(recipe::describe(e.get("recipe").unwrap_or(&Value::Null), Some(&names))));
                Value::Object(m)
            })
            .collect();
        o.insert("edits".into(), Value::Array(list));
        Ok(Value::Object(o))
    }

    /// Trashes `ids` (and the rest of their stacks); members of the original's own stack leave it
    /// first; `keep` is never touched. Returns what was trashed.
    async fn trash_others(&self, auth: &Auth, ids: &[String], keep: &HashSet<String>, own_stack_id: Option<&str>) -> AppResult<Vec<String>> {
        let mut targets: Vec<String> = Vec::new();
        for id in ids {
            if keep.contains(id) || targets.contains(id) {
                continue;
            }
            let Some(asset) = self.immich.asset(auth, id).await.ok().filter(|a| !a.get("isTrashed").is_some_and(truthy)) else { continue };
            targets.push(id.clone());
            let Some(sid) = stack_id(&asset) else { continue };
            if Some(sid.as_str()) == own_stack_id {
                self.immich.remove_from_stack(auth, &sid, id).await?;
                continue;
            }
            if let Ok(stack) = self.immich.stack(auth, &sid).await {
                for m in stack.get("assets").and_then(|a| a.as_array()).into_iter().flatten() {
                    let mid = m.get("id").map(js_string).unwrap_or_default();
                    if !keep.contains(&mid) && !targets.contains(&mid) {
                        targets.push(mid);
                    }
                }
            }
        }
        if !targets.is_empty() {
            self.immich.trash(auth, &targets).await?;
        }
        Ok(targets)
    }

    pub async fn save(&self, req: &SaveRequest, report: &(dyn Fn(String) + Send + Sync)) -> AppResult<Value> {
        let auth = Auth::from(&req.token);
        let original_id = req.original_id.as_str();
        let r = recipe::normalize(&req.recipe);
        if recipe::is_identity(&r) {
            return Err(AppError::new(400, "Nothing to save: the edit makes no changes"));
        }
        report("Loading the original".into());
        let original = self.immich.asset(&auth, original_id).await?;
        if s(&original, "type") != Some("IMAGE") {
            return Err(AppError::new(400, "Only photos can be edited"));
        }
        let src = self.source_pixels(&auth, &original).await?;
        let from = src.from;
        let promote = req.keep_raw && !req.replace && from == "raw" && src.raw_id.as_deref() != Some(original_id);
        let history_id = if promote { src.raw_id.clone().unwrap_or_default() } else { original_id.to_string() };
        report(format!("Rendering {}×{}", src.decoded.width, src.decoded.height));
        let t = &r["tools"];
        let st = |a: &str| t[a]["strength"].as_f64().unwrap_or(0.0) != 0.0;
        let uses_tools = st("sky") || st("colorFocus") || st("portraitLight") || st("blur");
        let masks = if uses_tools { Some(self.mask_store.load(&auth, original_id).await?) } else { None };
        let dates = exif_dates(original.get("fileCreatedAt").and_then(|v| v.as_str()), original.get("localDateTime").and_then(|v| v.as_str()));
        let make = original.get("exifInfo").and_then(|e| e.get("make")).filter(|v| truthy(v)).map(js_string);
        let model = original.get("exifInfo").and_then(|e| e.get("model")).filter(|v| truthy(v)).map(js_string);
        let typed = recipe::to_recipe(&r);
        let decoded = src.decoded;
        let lock = self.render_lock.clone();
        let dates_for_encode = dates.as_ref().map(|d| (d.exif.clone(), d.offset.clone(), d.iso.clone()));
        let (width, height, jpeg) = tokio::task::spawn_blocking(move || -> Result<(usize, usize, Vec<u8>), String> {
            let _one = lock.lock().unwrap_or_else(|e| e.into_inner());
            let img = ep_math::pipeline::from_rgb(&decoded.data, decoded.width, decoded.height, 65535.0);
            drop(decoded);
            let out = ep_math::pipeline::render_with(&img, &typed, masks.as_ref());
            drop(img);
            let rgb = ep_math::pipeline::to_rgb8(&out);
            let d = dates_for_encode.map(|(exif, offset, iso)| crate::render::ExifDates { exif, offset, iso });
            let jpeg = encode_jpeg(&rgb, out.w, out.h, make.as_deref(), model.as_deref(), d.as_ref(), 92)?;
            Ok((out.w, out.h, jpeg))
        })
        .await
        .map_err(|e| AppError::other(e.to_string()))??;

        report("Uploading to Immich".into());
        let mut edits = self.edits_of(&auth, original_id).await?;
        let edit_id = uuid::Uuid::new_v4().to_string();
        let filename = format!("{}-edit-{}.jpg", strip_extension(s(&original, "originalFileName").unwrap_or("")), edits.len() + 1);
        let created = original.get("fileCreatedAt").map(js_string).unwrap_or_else(|| "undefined".into());
        let modified = original.get("fileModifiedAt").filter(|v| !v.is_null()).map(js_string).unwrap_or_else(|| created.clone());
        let pointer = json!({ "v": 1, "originalId": history_id, "editId": edit_id });
        let uploaded = self
            .immich
            .upload(&auth, Upload { bytes: jpeg, filename: &filename, file_created_at: &created, file_modified_at: &modified, metadata: Some(json!([{ "key": RENDER_KEY, "value": pointer }])), content_type: "image/jpeg" })
            .await?;
        let rendered_id = uploaded.get("id").map(js_string).unwrap_or_else(|| "undefined".into());
        if s(&uploaded, "status") == Some("duplicate") {
            self.immich.set_metadata(&auth, &rendered_id, RENDER_KEY, pointer.clone()).await?;
        }
        // Same place in the timeline, same albums, favourite and shared links as the original
        let exif = original.get("exifInfo").cloned().unwrap_or(json!({}));
        let mut update = Map::new();
        if let Some(d) = &dates {
            update.insert("dateTimeOriginal".into(), json!(d.iso));
        }
        if let (Some(lat), Some(lon)) = (exif.get("latitude").and_then(|v| v.as_f64()), exif.get("longitude").and_then(|v| v.as_f64())) {
            update.insert("latitude".into(), ep_math::js::num(lat));
            update.insert("longitude".into(), ep_math::js::num(lon));
        }
        if !update.is_empty() {
            self.immich.update_asset(&auth, &rendered_id, Value::Object(update)).await?;
        }
        self.immich.copy_asset(&auth, json!({ "sourceId": original_id, "targetId": rendered_id, "albums": true, "sharedLinks": true, "favorite": true, "sidecar": true, "stack": false })).await?;

        let source = if req.source == "manual" || req.source == "suggestion" { req.source.as_str() } else { "manual" };
        let entry = json!({ "id": edit_id, "createdAt": crate::render::iso(crate::db::now_ms()), "source": source, "renderedAssetId": rendered_id, "recipe": r, "from": from });
        report("Stacking the new version".into());
        let fresh = self.immich.asset(&auth, original_id).await?;
        let rendered_of = |e: &Value| e.get("renderedAssetId").map(js_string).unwrap_or_default();
        if promote {
            report("Keeping the RAW as the original".into());
            let raw_id = src.raw_id.clone().unwrap_or_default();
            if let Some(sid) = stack_id(&fresh) {
                self.immich.delete_stack(&auth, &sid).await?;
            }
            let mut members = vec![rendered_id.clone(), raw_id.clone(), original_id.to_string()];
            members.extend(edits.iter().map(rendered_of));
            self.immich.create_stack(&auth, &members).await?;
            let raw = src.raw.as_ref();
            self.immich
                .set_metadata(
                    &auth,
                    &raw_id,
                    RAW_KEY,
                    json!({ "v": 1, "baseline": raw.map(|r| r.baseline.clone()), "size": raw.map(|r| r.size.clone()), "quality": raw.map(|r| r.quality.clone()), "jpegId": original_id }),
                )
                .await?;
            for e in &edits {
                self.immich.set_metadata(&auth, &rendered_of(e), RENDER_KEY, json!({ "v": 1, "originalId": raw_id, "editId": e.get("id") })).await?;
            }
            let mut all = edits.clone();
            all.push(entry);
            self.write_edits(&auth, &raw_id, &all).await?;
            self.write_edits(&auth, original_id, &[]).await?;
            let trashed = if req.trash.is_empty() {
                Vec::new()
            } else {
                let mut keep: HashSet<String> = [raw_id.clone(), original_id.to_string(), rendered_id.clone()].into_iter().collect();
                keep.extend(edits.iter().map(rendered_of));
                let own = stack_id(&self.immich.asset(&auth, &raw_id).await?);
                self.trash_others(&auth, &req.trash, &keep, own.as_deref()).await?
            };
            return Ok(json!({ "editId": edit_id, "renderedAssetId": rendered_id, "width": width, "height": height, "from": from, "trashed": trashed, "keptRawId": raw_id }));
        }
        let current_primary = fresh.get("stack").and_then(|st| st.get("primaryAssetId")).filter(|v| !v.is_null()).map(js_string).unwrap_or_else(|| original_id.to_string());
        self.immich.create_stack(&auth, &[rendered_id.clone(), current_primary]).await?;

        if req.replace {
            report("Replacing the original".into());
            let mut with_replaced = entry.clone();
            with_replaced["replacedOriginalId"] = json!(original_id);
            let mut all = edits.clone();
            all.push(with_replaced);
            self.immich.set_metadata(&auth, &rendered_id, EDITS_KEY, json!({ "v": 1, "edits": all })).await?;
            self.immich.set_metadata(&auth, &rendered_id, RENDER_KEY, json!({ "v": 1, "originalId": rendered_id, "editId": edit_id, "replacedOriginalId": original_id })).await?;
            let stacked = self.immich.asset(&auth, &rendered_id).await?;
            if let Some(sid) = stack_id(&stacked) {
                let members: Vec<String> = match self.immich.stack(&auth, &sid).await {
                    Ok(st) => st.get("assets").and_then(|a| a.as_array()).map(|a| a.iter().map(|x| x.get("id").map(js_string).unwrap_or_default()).collect()).unwrap_or_default(),
                    Err(_) => Vec::new(),
                };
                if members.iter().filter(|m| *m != original_id).count() < 2 {
                    self.immich.delete_stack(&auth, &sid).await?;
                } else {
                    self.immich.remove_from_stack(&auth, &sid, original_id).await?;
                }
            }
            self.immich.trash(&auth, &[original_id.to_string()]).await?;
            if req.source != "suggestion" {
                self.on_event("manual-edit", &req.user_id, original_id, &r, source, &edit_id);
            }
            return Ok(json!({ "editId": edit_id, "renderedAssetId": rendered_id, "width": width, "height": height, "from": from, "replaced": true }));
        }
        edits.push(entry);
        self.write_edits(&auth, original_id, &edits).await?;
        if req.source != "suggestion" {
            self.on_event("manual-edit", &req.user_id, original_id, &r, source, &edit_id);
        }
        let mut trashed = Vec::new();
        if !req.trash.is_empty() {
            let n = req.trash.len();
            report(format!("Moving {n} similar photo{} to the trash", if n == 1 { "" } else { "s" }));
            let stacked = self.immich.asset(&auth, original_id).await?;
            let mut keep: HashSet<String> = [original_id.to_string(), rendered_id.clone()].into_iter().collect();
            keep.extend(edits.iter().map(rendered_of));
            trashed = self.trash_others(&auth, &req.trash, &keep, stack_id(&stacked).as_deref()).await?;
        }
        Ok(json!({ "editId": edit_id, "renderedAssetId": rendered_id, "width": width, "height": height, "from": from, "trashed": trashed }))
    }

    pub async fn discard(&self, token: &str, original_id: &str, edit_id: &str, user_id: &str) -> AppResult<Value> {
        let auth = Auth::from(token);
        let edits = self.edits_of(&auth, original_id).await?;
        let id_of = |e: &Value| e.get("id").map(js_string).unwrap_or_default();
        let targets: Vec<Value> = if edit_id == "all" { edits.iter().rev().cloned().collect() } else { edits.iter().filter(|e| id_of(e) == edit_id).cloned().collect() };
        if targets.is_empty() {
            return Err(AppError::new(404, "No such edit"));
        }
        let rendered_of = |e: &Value| e.get("renderedAssetId").map(js_string).unwrap_or_default();
        let mut remaining = edits.clone();
        for edit in &targets {
            remaining.retain(|e| id_of(e) != id_of(edit));
            let rendered = rendered_of(edit);
            let original = self.immich.asset(&auth, original_id).await?;
            if let Some(sid) = stack_id(&original) {
                if let Ok(stack) = self.immich.stack(&auth, &sid).await {
                    let members: Vec<String> = stack.get("assets").and_then(|a| a.as_array()).map(|a| a.iter().map(|x| x.get("id").map(js_string).unwrap_or_default()).collect()).unwrap_or_default();
                    if members.contains(&rendered) {
                        let others: Vec<&String> = members.iter().filter(|m| **m != rendered).collect();
                        if others.len() <= 1 {
                            self.immich.delete_stack(&auth, &sid).await?;
                        } else if stack.get("primaryAssetId").map(js_string).as_deref() == Some(rendered.as_str()) {
                            // Trashing the primary would hide the whole stack: hand over first
                            let fallback = remaining.iter().rev().map(rendered_of).find(|r| others.contains(&r)).unwrap_or_else(|| original_id.to_string());
                            self.immich.set_stack_primary(&auth, &sid, &fallback).await?;
                            self.immich.remove_from_stack(&auth, &sid, &rendered).await?;
                        } else {
                            self.immich.remove_from_stack(&auth, &sid, &rendered).await?;
                        }
                    }
                }
            }
            self.immich.trash(&auth, &[rendered]).await?;
            self.write_edits(&auth, original_id, &remaining).await?;
            let source = edit.get("source").map(js_string).unwrap_or_default();
            self.on_event("version-discarded", user_id, original_id, edit.get("recipe").unwrap_or(&Value::Null), &source, &id_of(edit));
        }
        Ok(json!({ "remaining": remaining.len() }))
    }

    pub async fn show(&self, token: &str, original_id: &str, edit_id: Option<&str>) -> AppResult<()> {
        let auth = Auth::from(token);
        let edits = self.edits_of(&auth, original_id).await?;
        let target = match edit_id.filter(|e| !e.is_empty()) {
            Some(eid) => edits.iter().find(|e| e.get("id").map(js_string).as_deref() == Some(eid)).and_then(|e| e.get("renderedAssetId")).filter(|v| truthy(v)).map(js_string),
            None => Some(original_id.to_string()),
        };
        let Some(target) = target else { return Err(AppError::new(404, "No such edit")) };
        let original = self.immich.asset(&auth, original_id).await?;
        let Some(sid) = stack_id(&original) else { return Err(AppError::new(400, "This photo has no versions")) };
        self.immich.set_stack_primary(&auth, &sid, &target).await?;
        Ok(())
    }

    /// Saves run one at a time; the browser polls the job
    pub fn start_save(self: &Arc<Self>, mut req: SaveRequest) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let now = crate::db::now_ms();
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            jobs.push(Job { id: id.clone(), user_id: req.user_id.clone(), status: "queued", step: "Waiting".into(), result: Value::Null, error: Value::Null, created_at: now, unauthorized: None });
            // Forget finished jobs after 10 minutes
            jobs.retain(|j| !(now - j.created_at > 600_000 && j.status != "running"));
        }
        let editor = self.clone();
        let job_id = id.clone();
        tokio::spawn(async move {
            let _turn = editor.queue.lock().await;
            editor.update(&job_id, |j| j.status = "running");
            let reporter = {
                let editor = editor.clone();
                let job_id = job_id.clone();
                move |step: String| editor.update(&job_id, |j| j.step = step.clone())
            };
            let on_done = req.on_done.take();
            match editor.save(&req, &reporter).await {
                Ok(result) => {
                    editor.update(&job_id, |j| {
                        j.result = result.clone();
                        j.status = "done";
                        j.step = "Saved".into();
                    });
                    if let Some(f) = on_done {
                        if let Err(e) = f(&result) {
                            log::warn!("After-save hook failed: {e}");
                        }
                    }
                }
                Err(e) => {
                    editor.update(&job_id, |j| {
                        j.status = "error";
                        j.error = json!(if e.client_status().is_some() { e.message.clone() } else { "Saving failed".into() });
                        j.unauthorized = Some(e.unauthorized);
                    });
                    log::error!("Saving an edit of {} failed: {}", req.original_id, e.message);
                }
            }
        });
        id
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Job)) {
        if let Some(j) = self.jobs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|j| j.id == id) {
            f(j);
        }
    }

    pub fn job(&self, id: &str, user_id: &str) -> Option<Value> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|j| j.id == id && j.user_id == user_id).map(Job::json)
    }

    /// Whether a save of this user is queued or running (it may be trashing photos)
    pub fn busy(&self, user_id: &str) -> bool {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|j| j.user_id == user_id && (j.status == "queued" || j.status == "running"))
    }
}

#[cfg(test)]
mod tests {
    use super::strip_extension;

    #[test]
    fn strips_extensions_like_edits_js() {
        assert_eq!(strip_extension("IMG_1234.jpg"), "IMG_1234");
        assert_eq!(strip_extension("PXL_1.RAW-01.MP.COVER.jpg"), "PXL_1.RAW-01.MP.COVER");
        assert_eq!(strip_extension("Café au lait (2).HEIC"), "Caf_au_lait_2_");
        assert_eq!(strip_extension(""), "photo");
        assert_eq!(strip_extension("###.jpg"), "_");
        assert_eq!(strip_extension("name."), "name.");
    }
}
