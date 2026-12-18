//! Background work per signed-in user with a limited Immich API key (src/background.js and the
//! handlers main.js registers): RAW+JPEG stacking, suggestions, subjects, notifications.
//! Same tables, same scheduling semantics (one timer, reset on every enqueue; 30 s after a run).

use crate::db::{now_ms, Db};
use crate::edits::Editor;
use crate::error::AppError;
use crate::immich::{js_string, truthy, Auth, Immich, ImmichError};
use crate::notify::{suggestions_message, Notifier, BATCH_KINDS, NOTIFY_DELAY_MS};
use crate::raw_pairs::{match_pair, pair_key, stack_pair, StackOutcome};
use crate::render::{iso, parse_date};
use crate::sessions::{open, seal};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

pub const BACKGROUND_PERMISSIONS: [&str; 7] = ["asset.read", "asset.view", "asset.download", "timeline.read", "stack.create", "stack.read", "stack.update"];
const KEY_NAME: &str = "editor.photos background";
const POLL_MS: i64 = 15 * 60 * 1000;
const PAIR_WAIT_MS: i64 = 10 * 60 * 1000;

/// `loadMasterKey`: APP_SECRET (64 hex chars or base64url), else DATA_DIR/master.key (created once)
pub fn load_master_key(secret: &str, data_dir: &Path) -> Result<[u8; 32], String> {
    let decode_b64url = |s: &str| -> Vec<u8> {
        // Node's lenient base64url: ignores trailing garbage and padding
        let valid: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        let usable = valid.len() - if valid.len() % 4 == 1 { 1 } else { 0 };
        URL_SAFE_NO_PAD.decode(&valid[..usable]).unwrap_or_default()
    };
    let bytes = if !secret.is_empty() {
        if secret.len() == 64 {
            // Buffer.from(hex) stops at the first non-hex pair
            let mut out = Vec::new();
            for i in (0..64).step_by(2) {
                match u8::from_str_radix(&secret[i..i + 2], 16) {
                    Ok(b) => out.push(b),
                    Err(_) => break,
                }
            }
            out
        } else {
            decode_b64url(secret)
        }
    } else {
        let file = data_dir.join("master.key");
        if !file.exists() {
            std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
            let mut key = [0u8; 32];
            rand::rng().fill_bytes(&mut key);
            write_private(&file, URL_SAFE_NO_PAD.encode(key).as_bytes())?;
        }
        let text = std::fs::read_to_string(&file).map_err(|e| format!("Cannot read master.key: {e}"))?;
        decode_b64url(text.trim())
    };
    // `.subarray(0, 32)` (secret) or the whole file; AES-256 needs exactly 32 bytes
    let mut key = [0u8; 32];
    if bytes.len() < 32 {
        return Err(format!("The master key has {} bytes, AES-256-GCM needs 32", bytes.len()));
    }
    key.copy_from_slice(&bytes[..32]);
    Ok(key)
}

fn write_private(file: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file).map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(file, bytes).map_err(|e| e.to_string())
    }
}

#[derive(Clone, Debug)]
struct UserRow {
    api_key_id: Option<String>,
    api_key: Option<Vec<u8>>,
    workflow_id: Option<String>,
    webhook_secret: Option<String>,
    last_poll: Option<String>,
    enabled: bool,
}

#[derive(Clone, Debug)]
struct JobRow {
    id: i64,
    user_id: String,
    kind: String,
    asset_id: String,
    attempts: i64,
    first_seen: i64,
}

/// What the background handlers use from the rest of the app
pub struct Handlers {
    pub suggester: Arc<crate::suggest::Suggester>,
    pub editor: Arc<Editor>,
    pub notifier: Notifier,
}

pub struct Background {
    db: Db,
    immich: Immich,
    base_url: String,
    master_key: [u8; 32],
    webhooks: bool,
    handlers: OnceLock<Handlers>,
    deadline: Mutex<Option<Instant>>,
    wake: tokio::sync::Notify,
    stopped: AtomicBool,
}

enum Outcome {
    Wait,
    Done,
}

impl Background {
    pub fn new(db: Db, immich: Immich, base_url: &str, master_key: [u8; 32]) -> rusqlite::Result<Arc<Background>> {
        db.lock().execute_batch(
            "CREATE TABLE IF NOT EXISTS bg_users (
                user_id TEXT PRIMARY KEY,
                api_key_id TEXT,
                api_key BLOB,
                workflow_id TEXT,
                webhook_secret TEXT,
                last_poll TEXT,
                enabled INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS bg_jobs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                asset_id TEXT NOT NULL DEFAULT '',
                run_after INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                first_seen INTEGER NOT NULL,
                UNIQUE (user_id, kind, asset_id)
            );
            CREATE TABLE IF NOT EXISTS bg_raw_stacks (
                user_id TEXT NOT NULL,
                stack_id TEXT NOT NULL,
                jpeg_id TEXT NOT NULL,
                raw_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (user_id, raw_id)
            );",
        )?;
        Ok(Arc::new(Background {
            db,
            immich,
            base_url: base_url.to_string(),
            master_key,
            webhooks: base_url.starts_with("https://"),
            handlers: OnceLock::new(),
            deadline: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
            stopped: AtomicBool::new(false),
        }))
    }

    pub fn set_handlers(&self, handlers: Handlers) {
        let _ = self.handlers.set(handlers);
    }

    fn user(&self, user_id: &str) -> Option<UserRow> {
        self.db
            .lock()
            .query_row("SELECT api_key_id, api_key, workflow_id, webhook_secret, last_poll, enabled FROM bg_users WHERE user_id = ?", [user_id], |r| {
                Ok(UserRow {
                    api_key_id: r.get(0)?,
                    api_key: match r.get_ref(1)? {
                        rusqlite::types::ValueRef::Null => None,
                        v => Some(crate::sessions::blob_of(v)),
                    },
                    workflow_id: r.get(2)?,
                    webhook_secret: r.get(3)?,
                    last_poll: r.get(4)?,
                    enabled: r.get::<_, Option<f64>>(5)?.is_some_and(|e| e != 0.0),
                })
            })
            .optional()
            .ok()
            .flatten()
    }

    fn disable(&self, user_id: &str) {
        let _ = self.db.lock().execute("UPDATE bg_users SET enabled = 0, api_key = NULL, api_key_id = NULL, workflow_id = NULL WHERE user_id = ?", [user_id]);
    }

    fn auth_for(&self, row: &UserRow) -> Result<Auth, AppError> {
        let blob = row.api_key.as_deref().unwrap_or_default();
        open(&self.master_key, blob).map(Auth::ApiKey).ok_or_else(|| AppError::other("Unsupported state or unable to authenticate data"))
    }

    pub fn enqueue(&self, user_id: &str, kind: &str, asset_id: &str, delay_ms: i64) {
        let now = now_ms();
        let _ = self.db.lock().execute(
            "INSERT INTO bg_jobs (user_id, kind, asset_id, run_after, first_seen) VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(user_id, kind, asset_id) DO UPDATE SET run_after = MIN(run_after, excluded.run_after)",
            params![user_id, kind, asset_id, now + delay_ms, now],
        );
        self.schedule(if delay_ms != 0 { delay_ms.min(1000) } else { 0 });
    }

    /// clearTimeout + setTimeout(work, delay)
    fn schedule(&self, delay_ms: i64) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        *self.deadline.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + Duration::from_millis(delay_ms.max(0) as u64));
        self.wake.notify_one();
    }

    /// Called after a successful sign-in, with the user's session token (never stored)
    pub async fn ensure_user(&self, token: &str, user_id: &str) -> Result<(), AppError> {
        let mut row = self.user(user_id);
        let mut revoked = false;
        if let Some(r) = row.as_ref().filter(|r| r.api_key.is_some() && r.enabled) {
            // A call within the key's own permissions: only a 401 means Immich no longer knows it
            match self.immich.search_metadata(&self.auth_for(r)?, json!({ "size": 1 })).await {
                Ok(_) => {}
                Err(e) if e.is_unauthorized() => revoked = true,
                Err(e) => return Err(e.into()),
            }
        }
        let usable = row.as_ref().is_some_and(|r| r.api_key.is_some() && r.enabled);
        if !usable || revoked {
            let (id, secret) = self.immich.create_api_key(token, KEY_NAME, &BACKGROUND_PERMISSIONS).await?;
            let webhook_secret = row.as_ref().and_then(|r| r.webhook_secret.clone()).unwrap_or_else(|| {
                let mut b = [0u8; 24];
                rand::rng().fill_bytes(&mut b);
                URL_SAFE_NO_PAD.encode(b)
            });
            let sealed = seal(&self.master_key, secret.as_deref().unwrap_or("undefined"));
            let _ = self.db.lock().execute(
                "INSERT INTO bg_users (user_id, api_key_id, api_key, webhook_secret, created_at) VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(user_id) DO UPDATE SET api_key_id = excluded.api_key_id, api_key = excluded.api_key, enabled = 1",
                params![user_id, id, sealed, webhook_secret, now_ms()],
            );
            row = self.user(user_id);
            self.enqueue(user_id, "raw-backfill", "", 0);
            self.enqueue(user_id, "suggest-backfill", "", 5000);
            log::info!("Background processing enabled for user {user_id}");
        }
        let row = row.ok_or_else(|| AppError::other("Background user row missing"))?;
        self.remove_stale_keys(token, row.api_key_id.as_deref()).await;
        if self.webhooks && row.workflow_id.is_none() {
            let workflow = self
                .immich
                .create_workflow(
                    token,
                    json!({
                        "name": "editor.photos: new uploads",
                        "description": "Notifies editor.photos.by.vincent.mahn.ke about new uploads (RAW pairing, edit suggestions)",
                        "trigger": "AssetMetadataExtraction",
                        "enabled": true,
                        "steps": [{ "method": "immich-plugin-core#webhook", "config": { "url": format!("{}/hooks/immich/{user_id}", self.base_url), "method": "POST", "headerName": "X-Editor-Photos-Secret", "headerValue": row.webhook_secret } }],
                    }),
                )
                .await?;
            let _ = self.db.lock().execute("UPDATE bg_users SET workflow_id = ? WHERE user_id = ?", params![workflow.get("id").map(js_string), user_id]);
        }
        self.enqueue(user_id, "poll", "", 0);
        Ok(())
    }

    /// Our keys no longer in use (replaced ones, earlier installs): Immich keys never expire
    async fn remove_stale_keys(&self, token: &str, current: Option<&str>) {
        let keys = match self.immich.list_api_keys(token).await {
            Ok(k) => k,
            Err(e) => {
                log::warn!("Could not remove unused background API keys: {e}");
                return;
            }
        };
        for key in keys.as_array().into_iter().flatten() {
            let id = key.get("id").map(js_string).unwrap_or_default();
            if key.get("name").and_then(|v| v.as_str()) != Some(KEY_NAME) || Some(id.as_str()) == current {
                continue;
            }
            if let Err(e) = self.immich.delete_api_key(token, &id).await {
                log::warn!("Could not remove unused background API keys: {e}");
                return;
            }
            log::info!("Deleted unused background API key {id}");
        }
    }

    /// Whether this user ever had background work set up (a row stays after turning it off)
    pub fn knows(&self, user_id: &str) -> bool {
        self.user(user_id).is_some()
    }

    pub async fn disable_user(&self, token: &str, user_id: &str) {
        let Some(row) = self.user(user_id) else { return };
        if let Some(w) = &row.workflow_id {
            let _ = self.immich.delete_workflow(token, w).await;
        }
        if let Some(k) = &row.api_key_id {
            let _ = self.immich.delete_api_key(token, k).await;
        }
        self.disable(user_id);
    }

    pub fn verify_webhook(&self, user_id: &str, secret: Option<&str>) -> bool {
        let Some(row) = self.user(user_id) else { return false };
        let (Some(expected), Some(secret)) = (row.webhook_secret.filter(|s| !s.is_empty()), secret) else { return false };
        row.enabled && expected.len() == secret.len() && bool::from(expected.as_bytes().ct_eq(secret.as_bytes()))
    }

    pub fn on_webhook(&self, user_id: &str, payload: &Value) -> bool {
        let Some(id) = payload.get("data").and_then(|d| d.get("asset")).and_then(|a| a.get("id")).and_then(|i| i.as_str()).filter(|i| !i.is_empty()) else { return false };
        self.enqueue(user_id, "new-asset", id, 0);
        true
    }

    // ---- Job handlers ----

    async fn raw_backfill(&self, user_id: &str, auth: &Auth) -> Result<(), AppError> {
        let mut dngs: Vec<Value> = Vec::new();
        let mut page = 1i64;
        loop {
            let (items, next) = self.immich.search_metadata(auth, json!({ "originalFileName": ".dng", "size": 500, "page": page, "withExif": true })).await?;
            dngs.extend(items.into_iter().filter(|a| owned_by(a, user_id, true)));
            match next_page(next) {
                Some(n) => page = n,
                None => break,
            }
        }
        for raw in &dngs {
            if pair_key(raw.get("originalFileName").and_then(|v| v.as_str()).unwrap_or("")).is_some_and(|k| k.part == "raw") && !raw.get("stack").is_some_and(truthy) {
                self.enqueue(user_id, "pair", &raw.get("id").map(js_string).unwrap_or_default(), 0);
            }
        }
        log::info!("RAW backfill for {user_id}: {} DNGs, {} not stacked yet", dngs.len(), dngs.iter().filter(|d| !d.get("stack").is_some_and(truthy)).count());
        Ok(())
    }

    async fn pair(&self, user_id: &str, auth: &Auth, asset_id: &str, first_seen: i64) -> Result<Outcome, AppError> {
        let asset = self.immich.asset(auth, asset_id).await?;
        let Some(key) = pair_key(asset.get("originalFileName").and_then(|v| v.as_str()).unwrap_or("")) else { return Ok(Outcome::Done) };
        let (items, _) = self.immich.search_metadata(auth, json!({ "originalFileName": key.base, "size": 20, "withExif": true })).await?;
        // Search results lack stack details: re-read the halves
        let mut candidates = Vec::new();
        for a in items.iter().filter(|a| owned_by(a, user_id, true)) {
            candidates.push(self.immich.asset(auth, &a.get("id").map(js_string).unwrap_or_default()).await?);
        }
        let Some((jpeg, raw)) = match_pair(&candidates, &key) else {
            return Ok(if now_ms() - first_seen < PAIR_WAIT_MS { Outcome::Wait } else { Outcome::Done });
        };
        if let StackOutcome::Stacked { stack_id } = stack_pair(&self.immich, auth, &jpeg, &raw).await? {
            let _ = self.db.lock().execute(
                "INSERT OR REPLACE INTO bg_raw_stacks (user_id, stack_id, jpeg_id, raw_id, created_at) VALUES (?, ?, ?, ?, ?)",
                params![user_id, stack_id, jpeg.get("id").map(js_string), raw.get("id").map(js_string), now_ms()],
            );
        }
        Ok(Outcome::Done)
    }

    async fn poll(&self, user_id: &str, auth: &Auth, row: &UserRow) -> Result<(), AppError> {
        let since = match row.last_poll.as_deref().and_then(parse_date) {
            Some(t) => t - 10 * 60 * 1000,
            None if row.last_poll.is_some() => return Err(AppError::other("Invalid time value")),
            None => now_ms() - 24 * 3600 * 1000,
        };
        let started = iso(now_ms());
        let mut page = 1i64;
        loop {
            let (items, next) = self.immich.search_metadata(auth, json!({ "createdAfter": iso(since), "size": 500, "page": page })).await?;
            for a in items.iter().filter(|a| owned_by(a, user_id, true)) {
                self.enqueue(user_id, "new-asset", &a.get("id").map(js_string).unwrap_or_default(), 0);
            }
            match next_page(next) {
                Some(n) => page = n,
                None => break,
            }
        }
        let _ = self.db.lock().execute("UPDATE bg_users SET last_poll = ? WHERE user_id = ?", params![started, user_id]);
        self.after_poll(user_id, auth).await?;
        self.enqueue(user_id, "poll", "", POLL_MS);
        Ok(())
    }

    fn h(&self) -> Result<&Handlers, AppError> {
        self.handlers.get().ok_or_else(|| AppError::other("background handlers not set"))
    }

    /// main.js `sweepDeleted`: not while a save runs (it may be trashing photos itself)
    async fn sweep_deleted(&self, user_id: &str, auth: &Auth) -> Result<(), AppError> {
        let h = self.h()?;
        if !h.editor.busy(user_id) {
            h.suggester.sweep_deleted(user_id, auth).await?;
        }
        Ok(())
    }

    async fn after_poll(&self, user_id: &str, auth: &Auth) -> Result<(), AppError> {
        self.h()?.suggester.expire();
        if let Err(e) = self.sweep_deleted(user_id, auth).await {
            if e.unauthorized {
                return Err(e);
            }
            log::warn!("Deleted-photo check for {user_id} failed: {}", e.message);
        }
        self.enqueue(user_id, "subjects", "", 1000);
        Ok(())
    }

    /// createAnnouncer(…)(userId, pending, { beforeSend })
    async fn announce(&self, user_id: &str, auth: &Auth, pending: &Map<String, Value>) -> Result<&'static str, AppError> {
        let h = self.h()?;
        if BATCH_KINDS.iter().any(|k| pending.get(*k).is_some_and(truthy)) {
            return Ok("busy");
        }
        let mut news = h.suggester.pending_notification(user_id);
        if news.count == 0 || !h.notifier.enabled() {
            h.suggester.mark_notified(user_id, &news);
            return Ok(if news.count > 0 { "disabled" } else { "nothing" });
        }
        if (now_ms() as f64) - news.since.unwrap_or(f64::INFINITY) < NOTIFY_DELAY_MS as f64 {
            return Ok("waiting");
        }
        self.sweep_deleted(user_id, auth).await?;
        news = h.suggester.pending_notification(user_id);
        if news.count == 0 {
            return Ok("nothing");
        }
        if let Err(e) = h.notifier.send("editor.photos", &suggestions_message(news.count), Some(&format!("{}/", self.base_url))).await {
            log::warn!("Notification for {user_id} failed: {e}");
            return Ok("failed");
        }
        h.suggester.mark_notified(user_id, &news);
        Ok("sent")
    }

    async fn run_job(&self, job: &JobRow) -> Result<Outcome, AppError> {
        let Some(row) = self.user(&job.user_id).filter(|r| r.enabled && r.api_key.is_some()) else { return Ok(Outcome::Done) };
        let auth = self.auth_for(&row)?;
        let user_id = job.user_id.as_str();
        match job.kind.as_str() {
            "poll" => self.poll(user_id, &auth, &row).await.map(|_| Outcome::Done),
            "raw-backfill" => self.raw_backfill(user_id, &auth).await.map(|_| Outcome::Done),
            "pair" => self.pair(user_id, &auth, &job.asset_id, job.first_seen).await,
            "new-asset" => {
                let asset = match self.immich.asset(&auth, &job.asset_id).await {
                    Ok(a) if !a.get("isTrashed").is_some_and(truthy) => a,
                    _ => return Ok(Outcome::Done),
                };
                if pair_key(asset.get("originalFileName").and_then(|v| v.as_str()).unwrap_or("")).is_some() {
                    self.enqueue(user_id, "pair", &asset.get("id").map(js_string).unwrap_or_default(), 0);
                }
                if asset.get("type").and_then(|v| v.as_str()) == Some("IMAGE") {
                    self.enqueue(user_id, "suggest", &asset.get("id").map(js_string).unwrap_or_default(), 0);
                }
                Ok(Outcome::Done)
            }
            // After a batch of uploads settles, work out the subjects of new suggestions
            "suggest" => {
                let outcome = self.h()?.suggester.process(user_id, &auth, &job.asset_id).await?;
                if outcome != "done-before" {
                    self.enqueue(user_id, "subjects", "", 60000);
                }
                Ok(Outcome::Done)
            }
            // …and once the whole batch is through and a day has passed, announce everything new
            "subjects" => {
                self.h()?.suggester.prepare_subjects(user_id, &auth).await?;
                let pending = self.status(user_id)["pending"].as_object().cloned().unwrap_or_default();
                self.announce(user_id, &auth, &pending).await?;
                Ok(Outcome::Done)
            }
            // Fill the greeting with the last 4 weeks of uploads (up to 60 photos)
            "suggest-backfill" => {
                let since = iso(now_ms() - 28 * 24 * 3600 * 1000);
                let (items, _) = self.immich.search_metadata(&auth, json!({ "createdAfter": since, "type": "IMAGE", "size": 60, "page": 1 })).await?;
                for a in items.iter().filter(|a| owned_by(a, user_id, false)) {
                    self.enqueue(user_id, "suggest", &a.get("id").map(js_string).unwrap_or_default(), 0);
                }
                Ok(Outcome::Done)
            }
            _ => Ok(Outcome::Done),
        }
    }

    fn next_job(&self) -> Option<JobRow> {
        self.db
            .lock()
            .query_row("SELECT id, user_id, kind, asset_id, attempts, first_seen FROM bg_jobs WHERE run_after <= ? ORDER BY run_after LIMIT 1", [now_ms()], |r| {
                Ok(JobRow { id: r.get(0)?, user_id: r.get(1)?, kind: r.get(2)?, asset_id: r.get(3)?, attempts: r.get::<_, f64>(4)? as i64, first_seen: r.get::<_, f64>(5)? as i64 })
            })
            .optional()
            .ok()
            .flatten()
    }

    async fn drain(&self) {
        while !self.stopped.load(Ordering::SeqCst) {
            let Some(job) = self.next_job() else { break };
            let result = self.run_job(&job).await;
            let conn = || self.db.lock();
            match result {
                Ok(Outcome::Wait) => {
                    let _ = conn().execute("UPDATE bg_jobs SET run_after = ?, attempts = attempts + 1 WHERE id = ?", params![now_ms() + 120000, job.id]);
                }
                Ok(Outcome::Done) => {
                    let _ = conn().execute("DELETE FROM bg_jobs WHERE id = ?", [job.id]);
                }
                Err(e) if e.unauthorized => {
                    log::warn!("Background key of {} was revoked; waiting for the next sign-in", job.user_id);
                    self.disable(&job.user_id);
                    let _ = conn().execute("DELETE FROM bg_jobs WHERE id = ?", [job.id]);
                }
                Err(e) if job.attempts >= 4 => {
                    log::error!("Background {} {} failed for good: {}", job.kind, job.asset_id, e.message);
                    let _ = conn().execute("DELETE FROM bg_jobs WHERE id = ?", [job.id]);
                }
                Err(_) => {
                    let _ = conn().execute("UPDATE bg_jobs SET run_after = ?, attempts = attempts + 1 WHERE id = ?", params![now_ms() + 60000 * 2i64.pow(job.attempts.clamp(0, 30) as u32), job.id]);
                }
            }
        }
        self.schedule(30000);
    }

    /// Runs the timer: one deadline, replaced by every `schedule` (JS clearTimeout/setTimeout)
    pub fn start(self: &Arc<Self>) {
        let users: Vec<String> = {
            let conn = self.db.lock();
            let mut stmt = conn.prepare("SELECT user_id FROM bg_users WHERE enabled = 1 AND api_key IS NOT NULL").expect("static query");
            stmt.query_map([], |r| r.get::<_, String>(0)).map(|r| r.flatten().collect()).unwrap_or_default()
        };
        for u in users {
            self.enqueue(&u, "poll", "", 0);
        }
        self.schedule(0);
        let bg = self.clone();
        tokio::spawn(async move {
            loop {
                let deadline = *bg.deadline.lock().unwrap_or_else(|e| e.into_inner());
                match deadline {
                    None => bg.wake.notified().await,
                    Some(d) if d <= Instant::now() => {
                        *bg.deadline.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        if bg.stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        bg.drain().await;
                    }
                    Some(d) => {
                        let _ = tokio::time::timeout_at(tokio::time::Instant::from_std(d), bg.wake.notified()).await;
                    }
                }
            }
        });
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    pub async fn unstack_raw_pairs(&self, token: &str, user_id: &str) -> Result<usize, ImmichError> {
        let auth = Auth::from(token);
        let entries: Vec<(String, String)> = {
            let conn = self.db.lock();
            let mut stmt = conn.prepare("SELECT stack_id, raw_id FROM bg_raw_stacks WHERE user_id = ?").map_err(|e| ImmichError::Other(e.to_string()))?;
            let rows = stmt.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| ImmichError::Other(e.to_string()))?;
            rows.flatten().collect()
        };
        let mut undone = 0;
        for (stack_id, raw_id) in entries {
            if let Ok(stack) = self.immich.stack(&auth, &stack_id).await {
                let members = stack.get("assets").and_then(|a| a.as_array()).map_or(0, |a| a.len());
                if members <= 2 {
                    self.immich.delete_stack(&auth, &stack_id).await?;
                } else if stack.get("primaryAssetId").map(js_string).as_deref() != Some(raw_id.as_str()) {
                    self.immich.remove_from_stack(&auth, &stack_id, &raw_id).await?;
                }
                undone += 1;
            }
            let _ = self.db.lock().execute("DELETE FROM bg_raw_stacks WHERE user_id = ? AND raw_id = ?", params![user_id, raw_id]);
        }
        Ok(undone)
    }

    pub fn status(&self, user_id: &str) -> Value {
        let row = self.user(user_id);
        let conn = self.db.lock();
        let mut pending = Map::new();
        if let Ok(mut stmt) = conn.prepare("SELECT kind, COUNT(*) AS n FROM bg_jobs WHERE user_id = ? GROUP BY kind") {
            if let Ok(rows) = stmt.query_map([user_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for (k, n) in rows.flatten() {
                    pending.insert(k, json!(n));
                }
            }
        }
        let raw_stacks: i64 = conn.query_row("SELECT COUNT(*) FROM bg_raw_stacks WHERE user_id = ?", [user_id], |r| r.get(0)).unwrap_or(0);
        json!({
            "enabled": row.as_ref().is_some_and(|r| r.enabled && r.api_key.is_some()),
            "webhook": row.as_ref().is_some_and(|r| r.workflow_id.as_deref().is_some_and(|w| !w.is_empty())),
            "lastPoll": row.and_then(|r| r.last_poll),
            "pending": pending,
            "rawStacks": raw_stacks,
        })
    }
}

/// `a.ownerId === undefined || a.ownerId === userId` (strict) or `!a.ownerId || …` (loose)
fn owned_by(a: &Value, user_id: &str, strict: bool) -> bool {
    match a.get("ownerId") {
        None => true,
        Some(v) if !strict && !truthy(v) => true,
        Some(Value::String(s)) => s == user_id,
        Some(_) => false,
    }
}

fn next_page(next: Option<Value>) -> Option<i64> {
    let n = ep_math::js::number(next.as_ref());
    (n != 0.0 && !n.is_nan()).then_some(n as i64)
}
