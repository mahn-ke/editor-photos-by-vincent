//! Edit suggestions for new uploads (src/suggest.js): learned looks, Enhance/Dynamic and
//! Straighten, kept only when the CLIP grader says they improve the photo, ranked by the learner;
//! the greeting, subjects, cleanup card, notifications bookkeeping and feedback. Same tables.

use crate::db::{now_ms, Db};
use crate::edits::{EDITS_KEY, RENDER_KEY};
use crate::immich::{js_string, truthy, Auth, Immich, ImmichError};
use crate::learn::{features_of, reward_of, FeatureInput, Learner};
use crate::raw_pairs::pair_key;
use crate::raw_service::RawService;
use crate::render::{decode_rgb8, encode_plain_jpeg, parse_date};
use ep_math::js::{num, number_to_string};
use ep_math::jsm::js_round;
use ep_math::presets::{LEARNED_PRESETS, STRAIGHTEN};
use ep_math::recipe::{self, ADJUST_KEYS};
use ep_math::{auto, horizon, pipeline, Img};
use ep_ml::grader::{judge, Grader, Scores, Verdict};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

const WINDOWS: [(i64, &str); 5] = [(2 * 3_600_000, "2 hours"), (24 * 3_600_000, "day"), (3 * 24 * 3_600_000, "3 days"), (7 * 24 * 3_600_000, "week"), (28 * 24 * 3_600_000, "4 weeks")];
const WIDEST: i64 = 28 * 24 * 3_600_000;
const WORK_SIZE: f64 = 768.0;
const SUBJECT_HOURS_MS: i64 = 3 * 3_600_000;
const KEEP: usize = 2;
const CLEANUP_OUTCOMES: [&str; 2] = ["no-improvement", "screen"];
const SAME_SUBJECT: f64 = 0.88;
const NEAR_SUBJECT: f64 = 0.82;

/// The learner's priors: each arm's share of the owner's edits
pub fn arm_priors() -> Vec<(String, f64)> {
    let mut p: Vec<(String, f64)> = LEARNED_PRESETS.iter().map(|p| (p.id.to_string(), p.share)).collect();
    p.push(("enhance".into(), 0.2));
    p.push(("dynamic".into(), 0.1));
    p.push(("neon".into(), 0.08));
    p.push(("straighten".into(), STRAIGHTEN.share));
    for preset in LEARNED_PRESETS.iter() {
        p.push((format!("straighten+{}", preset.id), preset.share.min(STRAIGHTEN.share)));
    }
    p
}

/// A `suggestions` row (JSON columns parsed like `get()` does)
#[derive(Clone, Debug)]
pub struct SuggestionRow {
    pub id: String,
    pub user_id: String,
    pub asset_id: String,
    pub uploaded_at: f64,
    pub computed_at: f64,
    pub status: String,
    pub arm: Option<String>,
    pub name: Option<String>,
    pub recipe_text: Option<String>,
    pub why: Option<String>,
    pub gain: Option<f64>,
    pub features_text: Option<String>,
    pub scores_text: Option<String>,
    pub rank: f64,
    pub embedding: Option<String>,
    pub subject: Option<String>,
    pub subject_at: Option<f64>,
}

fn parse(text: &Option<String>) -> Value {
    // JSON.parse(null) is null; an unparsable column would throw in JS — treat it as null
    text.as_deref().and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null)
}

impl SuggestionRow {
    fn from(r: &Row<'_>) -> rusqlite::Result<SuggestionRow> {
        let f = |name: &str| -> rusqlite::Result<Option<f64>> { r.get::<_, Option<f64>>(name) };
        Ok(SuggestionRow {
            id: r.get("id")?,
            user_id: r.get("user_id")?,
            asset_id: r.get("asset_id")?,
            uploaded_at: f("uploaded_at")?.unwrap_or(0.0),
            computed_at: f("computed_at")?.unwrap_or(0.0),
            status: r.get("status")?,
            arm: r.get("arm")?,
            name: r.get("name")?,
            recipe_text: r.get("recipe")?,
            why: r.get("why")?,
            gain: f("gain")?,
            features_text: r.get("features")?,
            scores_text: r.get("scores")?,
            rank: f("rank")?.unwrap_or(0.0),
            embedding: r.get("embedding")?,
            subject: r.get("subject")?,
            subject_at: f("subject_at")?,
        })
    }
    pub fn recipe(&self) -> Value {
        parse(&self.recipe_text)
    }
    pub fn features(&self) -> Value {
        parse(&self.features_text)
    }
    pub fn scores(&self) -> Value {
        parse(&self.scores_text)
    }
}

/// Feature vector of a row (`JSON.parse(row.features)`), None when it is not an array
fn features_vec(v: &Value) -> Option<Vec<f64>> {
    v.as_array().map(|a| a.iter().map(|x| ep_math::js::number(Some(x))).collect())
}

pub struct Subject {
    pub keep: Value,
    pub ids: Vec<String>,
}

pub struct Pending {
    pub count: usize,
    pub since: Option<f64>,
    pub suggestion_ids: Vec<String>,
    pub cleanup_ids: Vec<String>,
}

pub struct Suggester {
    db: Db,
    immich: Immich,
    grader: Arc<Grader>,
    pub learner: Arc<Learner>,
    preview_dir: PathBuf,
    raw_service: Option<Arc<RawService>>,
}

struct Candidate {
    arm: String,
    name: String,
    recipe: Value,
    mono: bool,
    scores: Scores,
    verdict: Option<Verdict>,
    gain: f64,
    rank_score: f64,
}

fn s<'a>(a: &'a Value, k: &str) -> &'a str {
    a.get(k).and_then(|v| v.as_str()).unwrap_or("")
}
fn is_raw_half(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".dng") && pair_key(name).is_some_and(|k| k.part == "raw")
}

fn cosine(a: &Value, b: &Value) -> f64 {
    match (a.as_array(), b.as_array()) {
        (Some(a), Some(_)) if !b.is_null() => a.iter().enumerate().fold(0.0, |s, (i, v)| s + ep_math::js::number(Some(v)) * b.get(i).map_or(f64::NAN, |x| ep_math::js::number(Some(x)))),
        _ => 0.0,
    }
}

impl Suggester {
    pub fn new(db: Db, immich: Immich, grader: Arc<Grader>, learner: Arc<Learner>, data_dir: PathBuf, raw_service: Option<Arc<RawService>>) -> rusqlite::Result<Suggester> {
        {
            let conn = db.lock();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS suggestions (
                    id TEXT PRIMARY KEY, user_id TEXT NOT NULL, asset_id TEXT NOT NULL, uploaded_at INTEGER NOT NULL,
                    computed_at INTEGER NOT NULL, status TEXT NOT NULL, arm TEXT, name TEXT, recipe TEXT, why TEXT,
                    gain REAL, features TEXT, scores TEXT, shown_at INTEGER, rank INTEGER NOT NULL DEFAULT 0
                );
                CREATE INDEX IF NOT EXISTS suggestions_user ON suggestions (user_id, status, uploaded_at);
                CREATE TABLE IF NOT EXISTS asset_embeddings (
                    user_id TEXT NOT NULL, asset_id TEXT NOT NULL, embedding TEXT NOT NULL,
                    PRIMARY KEY (user_id, asset_id)
                );
                CREATE TABLE IF NOT EXISTS suggestion_assets (
                    user_id TEXT NOT NULL, asset_id TEXT NOT NULL, processed_at INTEGER NOT NULL, outcome TEXT,
                    PRIMARY KEY (user_id, asset_id)
                );
                CREATE TABLE IF NOT EXISTS cleanup_candidates (
                    user_id TEXT NOT NULL, asset_id TEXT NOT NULL, added_at INTEGER NOT NULL,
                    status TEXT NOT NULL DEFAULT 'ready', notified_at INTEGER,
                    PRIMARY KEY (user_id, asset_id)
                );",
            )?;
            for column in ["embedding TEXT", "taken_at INTEGER", "subject TEXT", "subject_at INTEGER", "notified_at INTEGER"] {
                if conn.execute_batch(&format!("ALTER TABLE suggestions ADD COLUMN {column}")).is_ok() && column.starts_with("notified_at") {
                    // Suggestions from before notifications existed don't announce themselves
                    conn.execute_batch("UPDATE suggestions SET notified_at = computed_at")?;
                }
            }
        }
        let preview_dir = data_dir.join("suggestions");
        let _ = std::fs::create_dir_all(&preview_dir);
        Ok(Suggester { db, immich, grader, learner, preview_dir, raw_service })
    }

    fn preview_file(&self, id: &str, which: &str) -> PathBuf {
        self.preview_dir.join(format!("{id}-{which}.jpg"))
    }
    fn drop_previews(&self, id: &str) {
        let _ = std::fs::remove_file(self.preview_file(id, "before"));
        let _ = std::fs::remove_file(self.preview_file(id, "after"));
    }

    fn rows(&self, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Vec<SuggestionRow> {
        let conn = self.db.lock();
        let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new() };
        stmt.query_map(args, SuggestionRow::from).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }
    fn exec(&self, sql: &str, args: &[&dyn rusqlite::ToSql]) -> usize {
        self.db.lock().execute(sql, args).unwrap_or(0)
    }
    fn row(&self, id: &str, user_id: &str) -> Option<SuggestionRow> {
        self.db.lock().query_row("SELECT * FROM suggestions WHERE id = ? AND user_id = ?", params![id, user_id], SuggestionRow::from).optional().ok().flatten()
    }
    pub fn set_status(&self, id: &str, status: &str) {
        self.exec("UPDATE suggestions SET status = ? WHERE id = ?", &[&status, &id]);
    }
    fn cleanup_ready(&self, user_id: &str) -> Vec<String> {
        let conn = self.db.lock();
        let Ok(mut stmt) = conn.prepare("SELECT asset_id FROM cleanup_candidates WHERE user_id = ? AND status = 'ready' ORDER BY added_at DESC, asset_id") else { return Vec::new() };
        stmt.query_map([user_id], |r| r.get::<_, String>(0)).map(|r| r.flatten().collect()).unwrap_or_default()
    }
    fn cleanup_status(&self, status: &str, user_id: &str, asset_id: &str) {
        self.exec("UPDATE cleanup_candidates SET status = ? WHERE user_id = ? AND asset_id = ? AND status = 'ready'", &[&status, &user_id, &asset_id]);
    }

    /// Immich's preview, upright, at most 1440 px (sharp `resize(1440, 1440, inside, withoutEnlargement)`)
    async fn load_preview(&self, auth: &Auth, asset_id: &str) -> Result<Img, String> {
        let bytes = self.immich.preview_bytes(auth, asset_id).await?;
        tokio::task::spawn_blocking(move || -> Result<Img, String> {
            let (w, h, rgb) = decode_rgb8(&bytes)?;
            let (nw, nh) = fit_inside(w, h, 1440, 1440, false);
            let (w, h, rgb) = if (nw, nh) != (w, h) { (nw, nh, ep_raw::resample::resize_rgb8(&rgb, w, h, nw, nh)) } else { (w, h, rgb) };
            Ok(pipeline::from_rgb(&rgb, w, h, 255.0))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn score(&self, img: Img) -> Result<Scores, String> {
        let grader = self.grader.clone();
        tokio::task::spawn_blocking(move || grader.score(&img)).await.map_err(|e| e.to_string())?
    }

    fn candidate_recipes(&self, stats: &auto::Stats, user_id: &str, x: &[f64], base: &Scores) -> Vec<Candidate> {
        let offsets = self.learner.strength_offsets(user_id, x);
        let autos = auto::auto_recipes(stats);
        let adjust_obj = |list: &[(&str, f64)]| -> Value { Value::Object(list.iter().map(|(k, v)| (k.to_string(), num(*v))).collect()) };
        let mut list: Vec<(String, String, Value, bool)> = vec![
            ("enhance".into(), "Enhance".into(), json!({ "adjust": adjust_obj(&autos.enhance) }), false),
            ("dynamic".into(), "Dynamic".into(), json!({ "adjust": adjust_obj(&autos.dynamic) }), false),
        ];
        let night = x.get(11).copied().unwrap_or(0.0);
        if (night != 0.0 && !night.is_nan()) || base.night > 0.5 || stats.p50 < 0.3 {
            list.push(("neon".into(), "Neon night".into(), json!({ "filter": { "id": "neon", "strength": 1 } }), false));
        }
        for p in LEARNED_PRESETS.iter() {
            // mergeAdjust(preset adjust, offsets for the preset's own sliders)
            let mut merged: Vec<(&str, f64)> = Vec::new();
            let mut add = |k: &'static str, v: f64| match merged.iter_mut().find(|(key, _)| *key == k) {
                Some(e) => e.1 = 1f64.min((-1f64).max(e.1 + v)),
                None => merged.push((k, 1f64.min((-1f64).max(v)))),
            };
            for &(k, v) in p.adjust {
                add(k, v);
            }
            for (k, v) in &offsets {
                if let Some(&(key, _)) = p.adjust.iter().find(|(key, _)| key == k) {
                    add(key, *v);
                }
            }
            let filter = p.filter.map_or(json!({ "id": "none", "strength": 1 }), |(id, st)| json!({ "id": id, "strength": num(st) }));
            let mono = p.adjust.iter().any(|&(k, v)| k == "saturation" && v == -1.0) || p.filter.and_then(|(id, _)| recipe::filter(id)).is_some_and(|f| f.mono);
            list.push((p.id.into(), p.name.into(), json!({ "adjust": adjust_obj(&merged), "filter": filter }), mono));
        }
        list.into_iter()
            .map(|(arm, name, r, mono)| Candidate { arm, name, recipe: recipe::normalize(&r), mono, scores: Scores::default(), verdict: None, gain: 0.0, rank_score: 0.0 })
            .collect()
    }

    /// Scores one photo and stores its best one or two suggestions; returns the outcome
    pub async fn process(&self, user_id: &str, auth: &Auth, asset_id: &str) -> Result<String, ImmichOrOther> {
        let processed = self.db.lock().query_row("SELECT 1 FROM suggestion_assets WHERE user_id = ? AND asset_id = ?", params![user_id, asset_id], |_| Ok(())).optional().ok().flatten().is_some();
        if processed {
            return Ok("done-before".into());
        }
        let asset = self.immich.asset(auth, asset_id).await?;
        let uploaded_at = |a: &Value| -> f64 {
            let t = a.get("createdAt").filter(|v| !v.is_null()).or_else(|| a.get("fileCreatedAt")).map(js_string).and_then(|s| parse_date(&s));
            match t {
                Some(t) if t != 0 => t as f64,
                _ => now_ms() as f64,
            }
        };
        let skip = |outcome: &str| -> String {
            self.exec("INSERT OR REPLACE INTO suggestion_assets (user_id, asset_id, processed_at, outcome) VALUES (?, ?, ?, ?)", &[&user_id, &asset_id, &now_ms(), &outcome]);
            if CLEANUP_OUTCOMES.contains(&outcome) {
                self.exec("INSERT OR IGNORE INTO cleanup_candidates (user_id, asset_id, added_at) VALUES (?, ?, ?)", &[&user_id, &asset_id, &(uploaded_at(&asset) as i64)]);
            }
            outcome.to_string()
        };
        let name = s(&asset, "originalFileName");
        if s(&asset, "type") != "IMAGE" || asset.get("isTrashed").is_some_and(truthy) {
            return Ok(skip("not-a-photo"));
        }
        if is_raw_half(name) {
            return Ok(skip("raw-half"));
        }
        let meta = self.immich.metadata(auth, asset_id).await?;
        if meta.get(RENDER_KEY).is_some_and(truthy) || meta.get(EDITS_KEY).is_some_and(truthy) {
            return Ok(skip("already-edited"));
        }
        let lower = name.to_ascii_lowercase();
        let screenshot = lower.starts_with("screenshot") || lower.starts_with("screen_shot") || lower.starts_with("scr_") || lower.starts_with("screenshot");
        let png = s(&asset, "originalMimeType").to_ascii_lowercase().ends_with("png");
        let has_make = asset.get("exifInfo").and_then(|e| e.get("make")).is_some_and(truthy);
        if screenshot || (png && !has_make) {
            return Ok(skip("screenshot"));
        }

        let full = self.load_preview(auth, asset_id).await.map_err(ImmichOrOther::Other)?;
        let scale = 1f64.min(WORK_SIZE / full.w.max(full.h) as f64);
        let work = pipeline::resize(&full, js_round(full.w as f64 * scale) as usize, js_round(full.h as f64 * scale) as usize);
        let (stats, tilt) = {
            let (w2, f2) = (work.clone(), full.clone());
            tokio::task::spawn_blocking(move || (auto::measure(&w2), horizon::detect_tilt(&f2))).await.map_err(|e| ImmichOrOther::Other(e.to_string()))?
        };
        let base = self.score(work.clone()).await.map_err(ImmichOrOther::Other)?;
        if let Some(e) = &base.embedding {
            self.exec("INSERT OR REPLACE INTO asset_embeddings (user_id, asset_id, embedding) VALUES (?, ?, ?)", &[&user_id, &asset_id, &embedding_json(e)]);
        }
        let taken_at = parse_date(s(&asset, "fileCreatedAt"));
        if let Some(t) = taken_at {
            self.exec("UPDATE suggestions SET subject_at = NULL WHERE user_id = ? AND status = 'ready' AND (taken_at IS NULL OR ABS(taken_at - ?) <= ?)", &[&user_id, &t, &SUBJECT_HOURS_MS]);
        }
        if base.screen > 0.6 {
            return Ok(skip("screen"));
        }
        let x = features_of(&FeatureInput {
            p05: stats.p05,
            p50: stats.p50,
            p95: stats.p95,
            colourfulness: base.colourfulness,
            clipped: base.clipped,
            tilt_confidence: tilt.confidence,
            tilt_angle: tilt.angle,
            quality: base.quality,
            exposure: base.exposure,
            natural: base.natural,
        });

        // 1. Looks on the photo as it is
        let mut looks = Vec::new();
        for mut c in self.candidate_recipes(&stats, user_id, &x, &base) {
            let typed = recipe::to_recipe(&c.recipe);
            let mut img = work.clone();
            let img = tokio::task::spawn_blocking(move || {
                pipeline::apply_tone(&mut img, &typed);
                img
            })
            .await
            .map_err(|e| ImmichOrOther::Other(e.to_string()))?;
            let sc = self.score(img).await.map_err(ImmichOrOther::Other)?;
            let verdict = judge(&base, &sc, c.mono, false);
            let personal = self.learner.preference(user_id, &|k| Some(sc.get(k).unwrap_or(f64::NAN) - base.get(k).unwrap_or(f64::NAN)));
            c.gain = verdict.gain + personal;
            c.scores = sc;
            c.verdict = Some(verdict);
            looks.push(c);
        }
        if std::env::var("SUGGEST_DEBUG").is_ok_and(|v| !v.is_empty()) {
            log::info!("Suggest {asset_id}: tilt {{\"angle\":{},\"confidence\":{}}} base aesthetic {} quality {}", number_to_string(tilt.angle), number_to_string(tilt.confidence), ep_math::js::to_fixed(base.aesthetic, 2), ep_math::js::to_fixed(base.quality, 2));
            for l in &looks {
                let v = l.verdict.as_ref().expect("scored");
                log::info!("  {}: gain {} aesthetic {} prompts {} {}", l.arm, ep_math::js::to_fixed(l.gain, 3), number_to_string(v.aesthetic), number_to_string(v.prompts), v.reasons.join("; "));
            }
        }
        // 2. Straighten, trusted from the horizon detector
        let mut candidates: Vec<Candidate> = looks.into_iter().filter(|l| l.verdict.as_ref().is_some_and(|v| v.improved)).collect();
        let straighten_ok = tilt.confidence >= 0.5 && tilt.angle.abs() >= 0.4 && tilt.angle.abs() <= STRAIGHTEN.max_angle;
        if straighten_ok {
            let geometry = json!({ "angle": num(tilt.angle) });
            let looks_to_combine: Vec<(String, String, Value, f64, Scores, Option<Verdict>)> = candidates
                .iter()
                .filter(|c| c.arm != "straighten" && c.arm != "enhance" && c.arm != "dynamic")
                .take(3)
                .map(|c| (c.arm.clone(), c.name.clone(), c.recipe.clone(), c.gain, c.scores.clone(), c.verdict.clone()))
                .collect();
            candidates.push(Candidate {
                arm: "straighten".into(),
                name: "Straighten".into(),
                recipe: recipe::normalize(&json!({ "geometry": geometry })),
                mono: false,
                scores: base.clone(),
                verdict: Some(Verdict { improved: true, gain: 0.0, reasons: vec![], aesthetic: f64::NAN, prompts: f64::NAN }),
                gain: 0.05 + tilt.confidence * 0.1 * 1f64.min(tilt.angle.abs() / 2.0),
                rank_score: 0.0,
            });
            for (arm, name, r, gain, scores, verdict) in looks_to_combine {
                let mut combined = r.clone();
                combined["geometry"] = geometry.clone();
                candidates.push(Candidate { arm: format!("straighten+{arm}"), name: format!("Straighten + {name}"), recipe: recipe::normalize(&combined), mono: false, scores, verdict, gain: gain + 0.08, rank_score: 0.0 });
            }
        }
        if candidates.is_empty() {
            return Ok(skip("no-improvement"));
        }

        // 3. Rank: grader gain plus what you tend to accept (Thompson sample = some exploration)
        let arms: Vec<String> = candidates.iter().map(|c| c.arm.clone()).collect();
        let ranked = self.learner.rank(user_id, &arms, &x, true);
        let by_arm: HashMap<&str, &crate::learn::Ranked> = ranked.iter().map(|r| (r.arm.as_str(), r)).collect();
        let explore = rand::random::<f64>() < 0.2;
        for c in candidates.iter_mut() {
            let r = by_arm[c.arm.as_str()];
            c.rank_score = c.gain + 0.5 * if explore { r.sample } else { r.expected };
        }
        candidates.sort_by(|a, b| b.rank_score.partial_cmp(&a.rank_score).unwrap_or(std::cmp::Ordering::Equal));
        candidates.truncate(KEEP);

        let uploaded = uploaded_at(&asset);
        let base_json = base.to_json(false);
        for (i, c) in candidates.iter().enumerate() {
            let id = uuid::Uuid::new_v4().to_string();
            let why = explain(c, by_arm.get(c.arm.as_str()).copied(), tilt.angle);
            let scores = json!({ "candidate": c.scores.to_json(false), "base": base_json });
            self.exec(
                "INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank) VALUES (?, ?, ?, ?, ?, 'ready', ?, ?, ?, ?, ?, ?, ?, ?)",
                &[&id, &user_id, &asset_id, &(uploaded as i64), &now_ms(), &c.arm, &c.name, &c.recipe.to_string(), &why, &finite_or_null(c.gain), &vec_text(&x), &scores.to_string(), &(i as i64)],
            );
            if let Some(e) = &base.embedding {
                self.exec("UPDATE suggestions SET embedding = ? WHERE id = ?", &[&embedding_json(e), &id]);
            }
            if let Some(t) = taken_at {
                self.exec("UPDATE suggestions SET taken_at = ? WHERE id = ?", &[&t, &id]);
            }
            let preview_size = 1f64.min(1024.0 / full.w.max(full.h) as f64);
            let before = pipeline::resize(&full, js_round(full.w as f64 * preview_size) as usize, js_round(full.h as f64 * preview_size) as usize);
            let typed = recipe::to_recipe(&c.recipe);
            let (fb, fa) = (self.preview_file(&id, "before"), self.preview_file(&id, "after"));
            tokio::task::spawn_blocking(move || -> Result<(), String> {
                let after = pipeline::render(&before, &typed);
                std::fs::write(&fb, encode_plain_jpeg(&pipeline::to_rgb8(&before), before.w, before.h, 85)?).map_err(|e| e.to_string())?;
                std::fs::write(&fa, encode_plain_jpeg(&pipeline::to_rgb8(&after), after.w, after.h, 85)?).map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| ImmichOrOther::Other(e.to_string()))?
            .map_err(ImmichOrOther::Other)?;
        }
        log::info!("Suggestions for {asset_id}: {}", candidates.iter().map(|c| format!("{} ({})", c.arm, ep_math::js::to_fixed(c.gain, 2))).collect::<Vec<_>>().join(", "));
        Ok(skip(&format!("suggested:{}", candidates.len())))
    }

    // ---- Greeting ----

    fn best_per_subject(&self, rows: Vec<SuggestionRow>) -> Vec<SuggestionRow> {
        let mut candidates: Vec<(SuggestionRow, Value, f64)> = rows
            .into_iter()
            .map(|row| {
                let scores = row.scores_text.as_deref().map_or(json!({}), |t| serde_json::from_str(t).unwrap_or(json!({})));
                let aesthetic = scores.get("base").and_then(|b| b.get("aesthetic")).filter(|v| !v.is_null()).map_or(5.0, |v| ep_math::js::number(Some(v)));
                let embedding = parse(&row.embedding);
                let value = row.gain.unwrap_or(0.0) + 0.35 * (aesthetic - 5.0);
                (row, embedding, value)
            })
            .collect();
        candidates.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        let mut kept: Vec<(SuggestionRow, Value, f64)> = Vec::new();
        for c in candidates {
            let same = kept.iter().any(|k| k.0.asset_id == c.0.asset_id || cosine(&k.1, &c.1) > SAME_SUBJECT);
            if !same {
                kept.push(c);
            }
        }
        kept.into_iter().map(|k| k.0).collect()
    }

    /// The smallest window with at least 4 subjects to suggest for (else the widest that has any)
    pub fn greeting(&self, user_id: &str) -> Value {
        let t = now_ms();
        let windows: Vec<(Vec<SuggestionRow>, &str)> = WINDOWS
            .iter()
            .map(|(ms, label)| (self.best_per_subject(self.rows("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND subject_at IS NOT NULL AND uploaded_at >= ? ORDER BY rank, gain DESC, uploaded_at DESC", &[&user_id, &(t - ms)])), *label))
            .collect();
        let wanted = 4.min(windows.last().map_or(0, |w| w.0.len()));
        let chosen = if wanted > 0 { windows.iter().find(|w| w.0.len() >= wanted) } else { None };
        let cleanup = self.cleanup_summary(user_id);
        let Some((rows, label)) = chosen else { return json!({ "window": null, "text": null, "suggestions": [], "cleanup": cleanup }) };
        let items: Vec<&SuggestionRow> = rows.iter().take(5).collect();
        for row in &items {
            self.exec("UPDATE suggestions SET shown_at = ? WHERE id = ? AND shown_at IS NULL", &[&t, &row.id]);
        }
        json!({
            "window": label,
            "text": format!("Based on your uploads in the last {label}, here are some edits"),
            "suggestions": items.iter().map(|row| json!({ "id": row.id, "assetId": row.asset_id, "name": row.name, "why": row.why, "summary": recipe::describe(&row.recipe(), None), "recipe": row.recipe() })).collect::<Vec<_>>(),
            "cleanup": cleanup,
        })
    }

    // ---- Cleanup card ----

    fn cleanup_summary(&self, user_id: &str) -> Value {
        let ids = self.cleanup_ready(user_id);
        if ids.is_empty() {
            Value::Null
        } else {
            json!({ "count": ids.len(), "previewIds": ids.iter().take(4).collect::<Vec<_>>() })
        }
    }

    async fn present(&self, auth: &Auth, id: &str) -> bool {
        matches!(self.immich.asset(auth, id).await, Ok(a) if !a.get("isTrashed").is_some_and(truthy))
    }

    /// The candidates still in the library; the rest drop out
    pub async fn cleanup_candidates(&self, user_id: &str, auth: &Auth) -> Vec<String> {
        let ids = self.cleanup_ready(user_id);
        let present = futures_util::future::join_all(ids.iter().map(|id| self.present(auth, id))).await;
        for (id, p) in ids.iter().zip(&present) {
            if !p {
                self.cleanup_status("gone", user_id, id);
            }
        }
        ids.into_iter().zip(present).filter(|(_, p)| *p).map(|(id, _)| id).collect()
    }

    async fn stack_members(&self, auth: &Auth, stack_id: &str) -> Vec<String> {
        match self.immich.stack(auth, stack_id).await {
            Ok(st) => st.get("assets").and_then(|a| a.as_array()).map(|a| a.iter().map(|x| x.get("id").map(js_string).unwrap_or_default()).collect()).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// Trashes the confirmed candidates with the rest of their stack; unticked ones are kept
    pub async fn apply_cleanup(&self, user_id: &str, auth: &Auth, trash_ids: &[String]) -> Result<Value, ImmichError> {
        let asked: HashSet<&String> = trash_ids.iter().collect();
        let mut targets: Vec<String> = Vec::new();
        let mut trashed = Vec::new();
        for id in self.cleanup_ready(user_id) {
            if !asked.contains(&id) {
                self.cleanup_status("kept", user_id, &id);
                continue;
            }
            let asset = self.immich.asset(auth, &id).await.ok();
            let Some(asset) = asset.filter(|a| !a.get("isTrashed").is_some_and(truthy)) else {
                self.cleanup_status("gone", user_id, &id);
                continue;
            };
            let members = match asset.get("stack").and_then(|st| st.get("id")).and_then(|v| v.as_str()) {
                Some(sid) => self.stack_members(auth, sid).await,
                None => Vec::new(),
            };
            let others: Vec<String> = members.into_iter().filter(|m| *m != id).collect();
            let metas = futures_util::future::join_all(others.iter().map(|m| self.immich.metadata(auth, m))).await;
            if metas.iter().any(|m| m.as_ref().is_ok_and(|meta| meta.get(RENDER_KEY).is_some_and(truthy) || meta.get(EDITS_KEY).is_some_and(truthy))) {
                self.cleanup_status("kept", user_id, &id);
                continue;
            }
            for t in std::iter::once(&id).chain(others.iter()) {
                if !targets.contains(t) {
                    targets.push(t.clone());
                }
            }
            trashed.push(id);
        }
        if !targets.is_empty() {
            self.immich.trash(auth, &targets).await?;
        }
        for id in &trashed {
            self.cleanup_status("trashed", user_id, id);
        }
        self.retire(user_id, &targets);
        Ok(json!({ "trashed": trashed.len(), "assets": targets.len() }))
    }

    pub fn dismiss_cleanup(&self, user_id: &str) {
        for id in self.cleanup_ready(user_id) {
            self.cleanup_status("kept", user_id, &id);
        }
    }

    // ---- Notifications ----

    pub fn pending_notification(&self, user_id: &str) -> Pending {
        let rows = self.rows("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND subject_at IS NOT NULL AND notified_at IS NULL", &[&user_id]);
        let now = now_ms() as f64;
        let recent: Vec<SuggestionRow> = rows.iter().filter(|r| r.uploaded_at >= now - WIDEST as f64).cloned().collect();
        let cleanup: Vec<(String, Option<f64>)> = {
            let conn = self.db.lock();
            let mut out = Vec::new();
            if let Ok(mut stmt) = conn.prepare(
                "SELECT c.asset_id, s.processed_at FROM cleanup_candidates c
                LEFT JOIN suggestion_assets s ON s.user_id = c.user_id AND s.asset_id = c.asset_id
                WHERE c.user_id = ? AND c.status = 'ready' AND c.notified_at IS NULL",
            ) {
                if let Ok(rows) = stmt.query_map([user_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?))) {
                    out = rows.flatten().collect();
                }
            }
            out
        };
        let times: Vec<f64> = recent.iter().map(|r| r.computed_at).chain(cleanup.iter().map(|(_, p)| p.unwrap_or(now))).collect();
        let count = self.best_per_subject(recent).len() + usize::from(!cleanup.is_empty());
        Pending {
            count,
            since: if count > 0 { Some(times.iter().copied().fold(f64::INFINITY, f64::min)) } else { None },
            suggestion_ids: rows.into_iter().map(|r| r.id).collect(),
            cleanup_ids: cleanup.into_iter().map(|c| c.0).collect(),
        }
    }

    pub fn mark_notified(&self, user_id: &str, pending: &Pending) {
        let t = now_ms();
        for id in &pending.suggestion_ids {
            self.exec("UPDATE suggestions SET notified_at = ? WHERE id = ?", &[&t, id]);
        }
        for id in &pending.cleanup_ids {
            self.exec("UPDATE cleanup_candidates SET notified_at = ? WHERE user_id = ? AND asset_id = ?", &[&t, &user_id, id]);
        }
    }

    // ---- Subjects ----

    async fn embedding_of(&self, user_id: &str, auth: &Auth, asset_id: &str) -> Result<Value, String> {
        let cached: Option<String> = self.db.lock().query_row("SELECT embedding FROM asset_embeddings WHERE user_id = ? AND asset_id = ?", params![user_id, asset_id], |r| r.get(0)).optional().ok().flatten();
        if let Some(c) = cached {
            return Ok(serde_json::from_str(&c).unwrap_or(Value::Null));
        }
        let full = self.load_preview(auth, asset_id).await?;
        let scale = 1f64.min(WORK_SIZE / full.w.max(full.h) as f64);
        let work = pipeline::resize(&full, js_round(full.w as f64 * scale) as usize, js_round(full.h as f64 * scale) as usize);
        let scores = self.score(work).await?;
        let Some(e) = scores.embedding else { return Ok(Value::Null) };
        let text = embedding_json(&e);
        self.exec("INSERT OR REPLACE INTO asset_embeddings (user_id, asset_id, embedding) VALUES (?, ?, ?)", &[&user_id, &asset_id, &text]);
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn compute_subject(&self, user_id: &str, auth: &Auth, row: &SuggestionRow) -> Result<(Vec<String>, String, Option<i64>), ImmichError> {
        let chosen = self.immich.asset(auth, &row.asset_id).await?;
        let taken_at = parse_date(s(&chosen, "fileCreatedAt"));
        let embedding = if row.embedding.is_some() { parse(&row.embedding) } else { self.embedding_of(user_id, auth, &row.asset_id).await.unwrap_or(Value::Null) };
        let raw = match &self.raw_service {
            Some(rs) => match rs.source_for(auth, &chosen).await {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("RAW match for {} failed: {e}", row.asset_id);
                    None
                }
            },
            None => None,
        };
        let keep = raw.map_or(row.asset_id.clone(), |r| r.raw_id);
        let mut ids: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = [row.asset_id.clone(), keep.clone()].into_iter().collect();
        if let Some(sid) = chosen.get("stack").and_then(|st| st.get("id")).and_then(|v| v.as_str()) {
            for id in self.stack_members(auth, sid).await {
                if seen.contains(&id) {
                    continue;
                }
                seen.insert(id.clone());
                let meta = self.immich.metadata(auth, &id).await.unwrap_or_default();
                if meta.get(RENDER_KEY).and_then(|p| p.get("originalId")).and_then(|v| v.as_str()) == Some(row.asset_id.as_str()) {
                    continue;
                }
                ids.push(id);
            }
        }
        if embedding.is_null() {
            return Ok((ids, keep, taken_at));
        }
        let mut candidates: Vec<String> = Vec::new();
        for r in self.rows("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND uploaded_at >= ? ORDER BY rank, gain DESC, uploaded_at DESC", &[&user_id, &(now_ms() - WIDEST)]) {
            if !candidates.contains(&r.asset_id) {
                candidates.push(r.asset_id);
            }
        }
        if let Some(t) = taken_at {
            let mut page = 1;
            while page <= 5 {
                let (items, next) = self
                    .immich
                    .search_metadata(auth, json!({ "type": "IMAGE", "size": 200, "page": page, "takenAfter": crate::render::iso(t - SUBJECT_HOURS_MS), "takenBefore": crate::render::iso(t + SUBJECT_HOURS_MS) }))
                    .await?;
                for item in items {
                    let owner = item.get("ownerId").filter(|v| truthy(v)).map(js_string);
                    if owner.is_none_or(|o| o == user_id) {
                        let id = item.get("id").map(js_string).unwrap_or_default();
                        if !candidates.contains(&id) {
                            candidates.push(id);
                        }
                    }
                }
                page = match next.map(|n| ep_math::js::number(Some(&n))) {
                    Some(n) if n != 0.0 && !n.is_nan() => n as i64,
                    _ => break,
                };
            }
        }
        let mut scores = Vec::new();
        for asset_id in candidates {
            if seen.contains(&asset_id) {
                continue;
            }
            let Ok(asset) = self.immich.asset(auth, &asset_id).await else { continue };
            if asset.get("isTrashed").is_some_and(truthy) || s(&asset, "type") != "IMAGE" {
                continue;
            }
            if asset.get("ownerId").filter(|v| truthy(v)).is_some_and(|o| js_string(o) != user_id) {
                continue;
            }
            let primary = asset.get("stack").and_then(|st| st.get("primaryAssetId")).filter(|v| truthy(v)).map(js_string);
            if primary.is_some_and(|p| p != asset_id) {
                continue;
            }
            if is_raw_half(s(&asset, "originalFileName")) {
                continue;
            }
            let other = match self.embedding_of(user_id, auth, &asset_id).await {
                Ok(e) => e,
                Err(e) => {
                    log::warn!("Embedding {asset_id} failed: {e}");
                    Value::Null
                }
            };
            let score = cosine(&embedding, &other);
            let near = match (parse_date(s(&asset, "fileCreatedAt")), taken_at) {
                (Some(a), Some(t)) => (a - t).abs() <= SUBJECT_HOURS_MS,
                _ => false,
            };
            let same = score > if near { NEAR_SUBJECT } else { SAME_SUBJECT };
            scores.push(format!("{} {}{}", asset_id.chars().take(8).collect::<String>(), ep_math::js::to_fixed(score, 3), if same { " ✓" } else { "" }));
            if !same {
                continue;
            }
            let members = match asset.get("stack").and_then(|st| st.get("id")).and_then(|v| v.as_str()) {
                Some(sid) => self.stack_members(auth, sid).await,
                None => vec![asset_id.clone()],
            };
            let list: Vec<String> = if members.contains(&asset_id) { members } else { std::iter::once(asset_id.clone()).chain(members).collect() };
            for id in list {
                if seen.contains(&id) {
                    continue;
                }
                seen.insert(id.clone());
                ids.push(id);
            }
        }
        log::info!(
            "Subject of {}{}: {}",
            row.asset_id,
            if keep != row.asset_id { " (keeps the RAW)" } else { "" },
            if scores.is_empty() { "no candidates".to_string() } else { scores.join(", ") }
        );
        Ok((ids, keep, taken_at))
    }

    async fn prepare_subject(&self, user_id: &str, auth: &Auth, id: &str) -> Result<Option<Subject>, ImmichError> {
        let Some(row) = self.row(id, user_id) else { return Ok(None) };
        let (ids, keep, taken_at) = self.compute_subject(user_id, auth, &row).await?;
        let subject = json!({ "ids": ids, "keep": keep });
        self.exec("UPDATE suggestions SET subject = ?, subject_at = ?, taken_at = ? WHERE id = ?", &[&subject.to_string(), &now_ms(), &taken_at, &row.id]);
        Ok(Some(Subject { keep: Value::String(keep), ids }))
    }

    /// Background step: subjects of all suggestions not shown yet (or touched by new photos)
    pub async fn prepare_subjects(&self, user_id: &str, auth: &Auth) -> Result<usize, ImmichError> {
        let ids: Vec<String> = {
            let conn = self.db.lock();
            let mut stmt = conn.prepare("SELECT id FROM suggestions WHERE user_id = ? AND status = 'ready' AND subject_at IS NULL").map_err(|e| ImmichError::Other(e.to_string()))?;
            let rows = stmt.query_map([user_id], |r| r.get::<_, String>(0)).map_err(|e| ImmichError::Other(e.to_string()))?;
            rows.flatten().collect()
        };
        let mut done = 0;
        for id in ids {
            self.prepare_subject(user_id, auth, &id).await?;
            done += 1;
        }
        Ok(done)
    }

    /// The stored subject, computed now if the background has not got to it
    pub async fn subject(&self, user_id: &str, auth: &Auth, id: &str) -> Result<Option<Subject>, ImmichError> {
        let Some(row) = self.row(id, user_id) else { return Ok(Some(Subject { keep: Value::Null, ids: vec![] })) };
        if row.subject_at.is_none() {
            return self.prepare_subject(user_id, auth, id).await;
        }
        Ok(Some(self.stored_subject(user_id, id)))
    }

    pub fn stored_subject(&self, user_id: &str, id: &str) -> Subject {
        let row = self.row(id, user_id);
        let Some(row) = row.filter(|r| r.subject.as_deref().is_some_and(|s| !s.is_empty())) else {
            return Subject { keep: self.row(id, user_id).map_or(Value::Null, |r| Value::String(r.asset_id)), ids: vec![] };
        };
        let value = parse(&row.subject);
        let strings = |v: &Value| -> Vec<String> { v.as_array().map(|a| a.iter().map(js_string).collect()).unwrap_or_default() };
        if value.is_array() {
            return Subject { keep: Value::String(row.asset_id.clone()), ids: strings(&value) };
        }
        // Subjects stored before the camera JPEG was kept with its RAW listed it for the trash
        Subject { keep: value.get("keep").cloned().unwrap_or(Value::Null), ids: strings(value.get("ids").unwrap_or(&Value::Null)).into_iter().filter(|a| *a != row.asset_id).collect() }
    }

    /// Photos that went to the trash: their suggestions are no longer offered
    pub fn retire(&self, user_id: &str, asset_ids: &[String]) {
        for asset_id in asset_ids {
            for row in self.rows("SELECT * FROM suggestions WHERE user_id = ? AND asset_id = ? AND status IN ('ready', 'applying')", &[&user_id, asset_id]) {
                if row.status == "ready" {
                    self.set_status(&row.id, "superseded");
                }
            }
            self.cleanup_status("gone", user_id, asset_id);
        }
    }

    pub fn preview(&self, user_id: &str, id: &str, which: &str) -> Option<Vec<u8>> {
        self.row(id, user_id)?;
        if which != "before" && which != "after" {
            return None;
        }
        std::fs::read(self.preview_file(id, which)).ok()
    }

    pub fn get(&self, user_id: &str, id: &str) -> Option<SuggestionRow> {
        self.row(id, user_id)
    }

    // ---- Feedback ----

    fn record_dismissal(&self, user_id: &str, row: &SuggestionRow, extra: Map<String, Value>) {
        let scores = row.scores();
        let mut detail = extra;
        if scores.get("base").is_some_and(truthy) && scores.get("candidate").is_some_and(truthy) {
            detail.insert("pair".into(), json!({ "winner": scores["base"], "loser": scores["candidate"] }));
        }
        let x = features_vec(&row.features());
        let _ = self.learner.record(user_id, "dismissed", row.arm.as_deref(), Some(&row.asset_id), x.as_deref(), Some(&Value::Object(detail)), None);
    }

    pub fn dismiss(&self, user_id: &str, id: &str) -> bool {
        let Some(row) = self.row(id, user_id).filter(|r| r.status == "ready") else { return false };
        self.set_status(id, "dismissed");
        self.record_dismissal(user_id, &row, Map::new());
        true
    }

    /// Dismissing with the deletion dialog: trashes the chosen photos of the subject
    pub async fn dismiss_and_trash(&self, user_id: &str, auth: &Auth, id: &str, trash_ids: &[String]) -> Result<Option<Value>, ImmichError> {
        let Some(row) = self.row(id, user_id).filter(|r| r.status == "ready") else { return Ok(None) };
        let Subject { keep, ids } = self.stored_subject(user_id, id);
        let mut allowed: Vec<String> = Vec::new();
        for a in std::iter::once(Value::String(row.asset_id.clone())).chain(std::iter::once(keep)).chain(ids.into_iter().map(Value::String)) {
            if truthy(&a) {
                let s = js_string(&a);
                if !allowed.contains(&s) {
                    allowed.push(s);
                }
            }
        }
        let mut asked: Vec<String> = Vec::new();
        for t in trash_ids {
            if allowed.contains(t) && !asked.contains(t) {
                asked.push(t.clone());
            }
        }
        let mut present = Vec::new();
        for a in &asked {
            present.push(match self.immich.asset(auth, a).await {
                Ok(asset) => !asset.get("isTrashed").is_some_and(truthy),
                Err(e) if e.is_unauthorized() => return Err(e),
                Err(_) => false,
            });
        }
        let targets: Vec<String> = asked.into_iter().zip(present).filter(|(_, p)| *p).map(|(a, _)| a).collect();
        if !targets.is_empty() {
            self.immich.trash(auth, &targets).await?;
        }
        let own = targets.contains(&row.asset_id);
        self.set_status(id, if own { "deleted" } else { "dismissed" });
        if own {
            self.drop_previews(id);
        }
        let mut extra = Map::new();
        extra.insert("trashed".into(), json!(targets.len()));
        extra.insert("kept".into(), json!(allowed.len() - targets.len()));
        self.record_dismissal(user_id, &row, extra);
        self.retire(user_id, &targets);
        Ok(Some(json!({ "trashed": targets.len(), "deleted": own })))
    }

    /// Photos deleted (or trashed) outside the app: their suggestions go and count as dismissed
    pub async fn sweep_deleted(&self, user_id: &str, auth: &Auth) -> Result<Value, ImmichError> {
        let since = now_ms() - WIDEST;
        let rows = self.rows("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND uploaded_at >= ?", &[&user_id, &since]);
        let cleanup_ids = self.cleanup_ready(user_id);
        let mut from_applied: HashSet<String> = HashSet::new();
        {
            let conn = self.db.lock();
            if let Ok(mut stmt) = conn.prepare("SELECT subject FROM suggestions WHERE user_id = ? AND status IN ('applying', 'applied') AND subject IS NOT NULL AND uploaded_at >= ?") {
                if let Ok(subjects) = stmt.query_map(params![user_id, since], |r| r.get::<_, String>(0)) {
                    for subject in subjects.flatten() {
                        let v: Value = serde_json::from_str(&subject).unwrap_or(Value::Null);
                        let list = if v.is_array() { v.clone() } else { v.get("ids").cloned().unwrap_or(Value::Null) };
                        for id in list.as_array().into_iter().flatten() {
                            from_applied.insert(js_string(id));
                        }
                    }
                }
            };
        }
        let mut order: Vec<String> = Vec::new();
        for id in rows.iter().map(|r| r.asset_id.clone()).chain(cleanup_ids.iter().cloned()) {
            if !order.contains(&id) {
                order.push(id);
            }
        }
        let mut gone = HashSet::new();
        for id in order {
            let is_gone = match self.immich.asset(auth, &id).await {
                Ok(a) => a.get("isTrashed").is_some_and(truthy),
                Err(e) if e.is_unauthorized() => return Err(e),
                // Immich answers 400 for an asset that does not exist (or is not yours)
                Err(e) => matches!(e.status(), Some(404) | Some(400)),
            };
            if is_gone {
                gone.insert(id);
            }
        }
        let (mut dismissed, mut retired, mut cleanup) = (0, 0, 0);
        for row in &rows {
            if !gone.contains(&row.asset_id) {
                continue;
            }
            if from_applied.contains(&row.asset_id) {
                if self.exec("UPDATE suggestions SET status = ? WHERE id = ? AND status = 'ready'", &[&"superseded", &row.id]) > 0 {
                    retired += 1;
                }
                continue;
            }
            if self.exec("UPDATE suggestions SET status = ? WHERE id = ? AND status = 'ready'", &[&"deleted", &row.id]) == 0 {
                continue;
            }
            self.drop_previews(&row.id);
            let mut extra = Map::new();
            extra.insert("implicit".into(), json!("photo-deleted"));
            self.record_dismissal(user_id, row, extra);
            dismissed += 1;
        }
        for id in &cleanup_ids {
            if gone.contains(id) {
                self.cleanup_status("gone", user_id, id);
                cleanup += 1;
            }
        }
        if dismissed + retired + cleanup > 0 {
            log::info!("Deleted photos for {user_id}: {dismissed} suggestions dismissed, {retired} retired, {cleanup} cleanup candidates dropped");
        }
        Ok(json!({ "dismissed": dismissed, "retired": retired, "cleanup": cleanup }))
    }

    /// A save from a suggestion finished; `final_recipe` may differ (tweaked)
    pub fn accepted(&self, user_id: &str, id: &str, final_recipe: &Value) -> Result<(), String> {
        let Some(row) = self.row(id, user_id) else { return Ok(()) };
        self.set_status(id, "applied");
        self.exec("UPDATE suggestions SET status = 'superseded' WHERE user_id = ? AND asset_id = ? AND id != ? AND status = 'ready'", &[&user_id, &row.asset_id, &id]);
        let suggested = recipe::normalize(&row.recipe());
        let fin = recipe::normalize(final_recipe);
        let mut delta = Map::new();
        for k in ADJUST_KEYS {
            let d = fin["adjust"][k].as_f64().unwrap_or(0.0) - suggested["adjust"][k].as_f64().unwrap_or(0.0);
            if d.abs() >= 0.02 {
                delta.insert(k.into(), num(d));
            }
        }
        let tweaked = !delta.is_empty() || fin["geometry"] != suggested["geometry"] || fin["filter"]["id"] != suggested["filter"]["id"];
        let scores = row.scores();
        let mut pair = Map::new();
        if let Some(c) = scores.get("candidate") {
            pair.insert("winner".into(), c.clone());
        }
        if let Some(b) = scores.get("base") {
            pair.insert("loser".into(), b.clone());
        }
        let detail = json!({ "delta": if tweaked { Value::Object(delta) } else { Value::Null }, "pair": pair });
        let x = features_vec(&row.features());
        self.learner.record(user_id, if tweaked { "tweaked" } else { "applied" }, row.arm.as_deref(), Some(&row.asset_id), x.as_deref(), Some(&detail), None)
    }

    /// The user's own edit of a photo we had suggestions for: which arms were close?
    pub fn manual_edit(&self, user_id: &str, asset_id: &str, recipe_value: &Value) {
        self.cleanup_status("kept", user_id, asset_id);
        let rows = self.rows("SELECT * FROM suggestions WHERE user_id = ? AND asset_id = ? AND status IN ('ready', 'applying')", &[&user_id, &asset_id]);
        let fin = recipe::normalize(recipe_value);
        for row in rows {
            let sug = recipe::normalize(&row.recipe());
            let a = |r: &Value, k: &str| r["adjust"][k].as_f64().unwrap_or(0.0);
            let distance = ADJUST_KEYS.iter().fold(0.0, |s, k| s + (a(&fin, k) - a(&sug, k)).abs())
                + if fin["filter"]["id"] == sug["filter"]["id"] { 0.0 } else { 0.5 }
                + (fin["geometry"]["angle"].as_f64().unwrap_or(0.0) - sug["geometry"]["angle"].as_f64().unwrap_or(0.0)).abs() / 4.0;
            let similar = distance < 0.8;
            self.set_status(&row.id, if similar { "applied" } else { "superseded" });
            let action = if similar { "similarManual" } else { "unrelatedManual" };
            let x = features_vec(&row.features());
            let _ = self.learner.record(user_id, action, row.arm.as_deref(), Some(asset_id), x.as_deref(), None, Some(reward_of(action)));
        }
    }

    pub fn discarded_version(&self, user_id: &str, asset_id: &str, source: &str, edit_id: &str) {
        if source != "suggestion" {
            return;
        }
        let _ = self.learner.record(user_id, "discarded", None, Some(asset_id), None, Some(&json!({ "editId": edit_id })), None);
    }

    /// Seen in the greeting for 7 days without a reaction: a weak "no"
    pub fn expire(&self) {
        for row in self.rows("SELECT * FROM suggestions WHERE status = 'ready' AND shown_at IS NOT NULL AND shown_at < ?", &[&(now_ms() - 7 * 24 * 3_600_000)]) {
            self.set_status(&row.id, "ignored");
            let x = features_vec(&row.features());
            let _ = self.learner.record(&row.user_id, "ignored", row.arm.as_deref(), Some(&row.asset_id), x.as_deref(), None, None);
        }
    }

    pub fn for_asset(&self, user_id: &str, asset_id: &str) -> Value {
        let mut rows: Vec<SuggestionRow> = self.rows("SELECT * FROM suggestions WHERE user_id = ? AND asset_id = ? AND status IN ('ready', 'applying')", &[&user_id, &asset_id]).into_iter().filter(|r| r.status == "ready").collect();
        rows.sort_by(|a, b| a.rank.partial_cmp(&b.rank).unwrap_or(std::cmp::Ordering::Equal));
        Value::Array(rows.iter().map(|row| json!({ "id": row.id, "assetId": row.asset_id, "name": row.name, "why": row.why, "recipe": row.recipe(), "summary": recipe::describe(&row.recipe(), None) })).collect())
    }
}

/// Errors of `process`: Immich's (with the 401 distinction) or local ones
#[derive(Debug)]
pub enum ImmichOrOther {
    Immich(ImmichError),
    Other(String),
}
impl From<ImmichError> for ImmichOrOther {
    fn from(e: ImmichError) -> Self {
        ImmichOrOther::Immich(e)
    }
}
impl std::fmt::Display for ImmichOrOther {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImmichOrOther::Immich(e) => write!(f, "{e}"),
            ImmichOrOther::Other(e) => f.write_str(e),
        }
    }
}

fn explain(c: &Candidate, ranked: Option<&crate::learn::Ranked>, angle: f64) -> String {
    let mut parts = Vec::new();
    if c.arm.starts_with("straighten") {
        parts.push(format!("the horizon is {}° off", number_to_string(angle.abs())));
    }
    if c.verdict.as_ref().is_some_and(|v| v.aesthetic > 0.0) {
        parts.push("it scores better on aesthetics and photo quality".to_string());
    }
    if let Some(p) = LEARNED_PRESETS.iter().find(|p| c.arm.ends_with(p.id)) {
        parts.push(format!("you used \"{}\" on {} of your edited photos", p.name, js_round(p.share * 35.0)));
    }
    if let Some(r) = ranked.filter(|r| r.observations != 0.0 && !r.observations.is_nan()) {
        parts.push(format!("learned from {} earlier reactions", number_to_string(r.observations)));
    }
    parts.join("; ")
}

/// sharp's `fit: 'inside'` target size
pub fn fit_inside(w: usize, h: usize, bw: usize, bh: usize, enlarge: bool) -> (usize, usize) {
    if !enlarge && w <= bw && h <= bh {
        return (w, h);
    }
    let scale = (bw as f64 / w as f64).min(bh as f64 / h as f64);
    if (bw as f64 / w as f64) < (bh as f64 / h as f64) {
        (bw, (h as f64 * scale).round().max(1.0) as usize)
    } else {
        ((w as f64 * scale).round().max(1.0) as usize, bh)
    }
}

fn embedding_json(e: &[f64]) -> String {
    Value::Array(e.iter().map(|&v| num(v)).collect()).to_string()
}
fn vec_text(x: &[f64]) -> String {
    Value::Array(x.iter().map(|&v| num(v)).collect()).to_string()
}
fn finite_or_null(v: f64) -> Option<f64> {
    (!v.is_nan()).then_some(v)
}
