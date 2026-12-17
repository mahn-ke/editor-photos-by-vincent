//! Per-user learning from reactions to suggestions (src/learn.js): linear Thompson sampling per
//! arm, ridge regression of slider tweaks, pairwise logistic preference over grader scores.
//! State lives in SQLite (learner_models, last 5 versions) as the same JSON the JS learner writes.

// The small dense linear algebra is a literal translation of the JS (same operation order)
#![allow(clippy::needless_range_loop)]

use crate::db::{now_ms, Db};
use ep_math::js::num;
use ep_math::recipe::ADJUST_KEYS;
use rand::Rng;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};

pub const FEATURES: [&str; 12] = ["bias", "p05", "p50", "p95", "colourfulness", "clipped", "tiltConfidence", "tiltSize", "quality", "exposure", "natural", "night"];
const D: usize = FEATURES.len();
const SCORE_KEYS: [&str; 7] = ["aesthetic", "quality", "beauty", "natural", "exposure", "colourfulness", "clipped"];

pub fn reward_of(action: &str) -> Option<f64> {
    Some(match action {
        "applied" => 1.0,
        "tweaked" => 0.7,
        "dismissed" => -1.0,
        "ignored" => -0.2,
        "discarded" => -0.8,
        "similarManual" => 0.5,
        "unrelatedManual" => -0.1,
        _ => return None,
    })
}

/// Math.max / Math.min: NaN wins
fn jmax(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}
fn jmin(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}
/// `v || fallback` for numbers
fn or(v: f64, fallback: f64) -> f64 {
    if v == 0.0 || v.is_nan() {
        fallback
    } else {
        v
    }
}

pub struct FeatureInput {
    pub p05: f64,
    pub p50: f64,
    pub p95: f64,
    pub colourfulness: f64,
    pub clipped: f64,
    pub tilt_confidence: f64,
    pub tilt_angle: f64,
    pub quality: f64,
    pub exposure: f64,
    pub natural: f64,
}

/// `featuresOf({ stats, base, tilt })`
pub fn features_of(f: &FeatureInput) -> Vec<f64> {
    vec![
        1.0,
        f.p05,
        f.p50,
        f.p95,
        jmin(1.0, f.colourfulness * 3.0),
        jmin(1.0, f.clipped * 10.0),
        f.tilt_confidence,
        jmin(1.0, f.tilt_angle.abs() / 8.0),
        f.quality,
        f.exposure,
        f.natural,
        if f.p50 < 0.22 { 1.0 } else { 0.0 },
    ]
}

type Mat = Vec<Vec<f64>>;

fn identity(n: usize, s: f64) -> Mat {
    (0..n).map(|i| (0..n).map(|j| if i == j { s } else { 0.0 }).collect()).collect()
}

fn solve(a: &Mat, b: &[f64]) -> Vec<f64> {
    let n = b.len();
    let mut m: Mat = a.iter().enumerate().map(|(i, row)| row.iter().copied().chain([b[i]]).collect()).collect();
    for c in 0..n {
        let mut p = c;
        for r in c + 1..n {
            if m[r][c].abs() > m[p][c].abs() {
                p = r;
            }
        }
        m.swap(c, p);
        let pivot = or(m[c][c], 1e-9);
        for r in 0..n {
            if r == c {
                continue;
            }
            let f = m[r][c] / pivot;
            for k in c..=n {
                m[r][k] -= f * m[c][k];
            }
        }
    }
    m.iter().enumerate().map(|(i, row)| row[n] / or(row[i], 1e-9)).collect()
}

fn cholesky(a: &Mat) -> Mat {
    let n = a.len();
    let mut l = identity(n, 0.0);
    for i in 0..n {
        for j in 0..=i {
            let mut sum = a[i][j];
            for k in 0..j {
                sum -= l[i][k] * l[j][k];
            }
            l[i][j] = if i == j { jmax(sum, 1e-12).sqrt() } else { sum / l[j][j] };
        }
    }
    l
}

fn inverse(a: &Mat) -> Mat {
    let n = a.len();
    let mut inv = identity(n, 0.0);
    for (j, col) in identity(n, 1.0).iter().enumerate() {
        let x = solve(a, col);
        for (i, v) in x.iter().enumerate() {
            inv[i][j] = *v;
        }
    }
    inv
}

fn gaussian(rng: &mut impl Rng) -> f64 {
    let u = jmax(rng.random::<f64>(), 1e-12);
    (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * rng.random::<f64>()).cos()
}

// ---- JSON state (numbers that JSON.stringify wrote as null read back as 0, like JS arithmetic) --

fn nums(v: &Value) -> Vec<f64> {
    v.as_array().map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect()).unwrap_or_default()
}
fn mat(v: &Value) -> Mat {
    v.as_array().map(|a| a.iter().map(nums).collect()).unwrap_or_default()
}
fn mat_json(m: &Mat) -> Value {
    Value::Array(m.iter().map(|r| Value::Array(r.iter().map(|&x| num(x)).collect())).collect())
}
fn vec_json(v: &[f64]) -> Value {
    Value::Array(v.iter().map(|&x| num(x)).collect())
}

#[derive(Clone)]
struct Model {
    a: Mat,
    b: Vec<f64>,
    n: f64,
}

impl Model {
    fn from(v: &Value) -> Model {
        Model { a: mat(&v["A"]), b: nums(&v["b"]), n: v["n"].as_f64().unwrap_or(0.0) }
    }
    fn json(&self) -> Value {
        json!({ "A": mat_json(&self.a), "b": vec_json(&self.b), "n": num(self.n) })
    }
}

fn new_arm(prior: f64) -> Model {
    let mut a = identity(D, 1.0);
    let mut b = vec![0.0; D];
    a[0][0] += 3.0;
    b[0] += 3.0 * prior;
    Model { a, b, n: 0.0 }
}

struct State {
    arms: Vec<(String, Model)>,
    strength: Vec<(String, Model)>,
    w: Vec<f64>,
    pn: f64,
}

impl State {
    fn json(&self) -> Value {
        let arms: Map<String, Value> = self.arms.iter().map(|(k, m)| (k.clone(), m.json())).collect();
        let strength: Map<String, Value> = self.strength.iter().map(|(k, m)| (k.clone(), m.json())).collect();
        json!({ "arms": arms, "strength": strength, "preference": { "w": vec_json(&self.w), "n": num(self.pn) } })
    }
    fn from(v: &Value) -> State {
        let entries = |key: &str| -> Vec<(String, Model)> { v[key].as_object().map(|o| o.iter().map(|(k, m)| (k.clone(), Model::from(m))).collect()).unwrap_or_default() };
        State { arms: entries("arms"), strength: entries("strength"), w: nums(&v["preference"]["w"]), pn: v["preference"]["n"].as_f64().unwrap_or(0.0) }
    }
}

pub struct Ranked {
    pub arm: String,
    pub expected: f64,
    pub sample: f64,
    pub observations: f64,
}

pub struct Learner {
    db: Db,
    priors: Vec<(String, f64)>,
}

/// x[i], NaN when the stored feature vector is shorter (JS `undefined` arithmetic)
fn xi(x: &[f64], i: usize) -> f64 {
    x.get(i).copied().unwrap_or(f64::NAN)
}

impl Learner {
    pub fn new(db: Db, priors: Vec<(String, f64)>) -> rusqlite::Result<Learner> {
        db.lock().execute_batch(
            "CREATE TABLE IF NOT EXISTS learner_models (
                user_id TEXT NOT NULL, version INTEGER NOT NULL, state TEXT NOT NULL, created_at INTEGER NOT NULL,
                PRIMARY KEY (user_id, version)
            );
            CREATE TABLE IF NOT EXISTS feedback_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT, user_id TEXT NOT NULL, asset_id TEXT, arm TEXT, action TEXT NOT NULL,
                reward REAL, features TEXT, detail TEXT, created_at INTEGER NOT NULL
            );",
        )?;
        Ok(Learner { db, priors })
    }

    fn prior(&self, name: &str) -> Option<f64> {
        self.priors.iter().find(|(k, _)| k == name).map(|(_, v)| *v)
    }

    fn fresh(&self) -> State {
        State {
            arms: self.priors.iter().map(|(arm, share)| (arm.clone(), new_arm((share - 0.15) * 2.0))).collect(),
            strength: ADJUST_KEYS.iter().map(|k| (k.to_string(), Model { a: identity(D, 4.0), b: vec![0.0; D], n: 0.0 })).collect(),
            w: vec![0.0; SCORE_KEYS.len()],
            pn: 0.0,
        }
    }

    fn load(&self, user_id: &str) -> (i64, State) {
        let row: Option<(i64, String)> = self.db.lock().query_row("SELECT version, state FROM learner_models WHERE user_id = ? ORDER BY version DESC LIMIT 1", [user_id], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok().flatten();
        match row {
            Some((version, state)) => (version, serde_json::from_str(&state).map(|v| State::from(&v)).unwrap_or_else(|_| self.fresh())),
            None => (0, self.fresh()),
        }
    }

    fn store(&self, user_id: &str, version: i64, state: &State) {
        let conn = self.db.lock();
        let _ = conn.execute("INSERT INTO learner_models (user_id, version, state, created_at) VALUES (?, ?, ?, ?)", params![user_id, version + 1, state.json().to_string(), now_ms()]);
        let _ = conn.execute("DELETE FROM learner_models WHERE user_id = ? AND version <= ?", params![user_id, version + 1 - 5]);
    }

    fn arm<'a>(&self, state: &'a mut State, name: &str) -> &'a mut Model {
        if !state.arms.iter().any(|(k, _)| k == name) {
            let prior = self.prior(name).map_or(0.0, |p| (p - 0.15) * 2.0);
            state.arms.push((name.to_string(), new_arm(prior)));
        }
        &mut state.arms.iter_mut().find(|(k, _)| k == name).expect("arm just added").1
    }

    /// Expected reward and a Thompson sample per candidate arm
    pub fn rank(&self, user_id: &str, arm_names: &[String], x: &[f64], explore: bool) -> Vec<Ranked> {
        let (_, mut state) = self.load(user_id);
        let mut rng = rand::rng();
        arm_names
            .iter()
            .map(|name| {
                let a = self.arm(&mut state, name).clone();
                let mean = solve(&a.a, &a.b);
                let expected = mean.iter().enumerate().fold(0.0, |s, (i, m)| s + m * xi(x, i));
                let mut sample = expected;
                if explore {
                    let l = cholesky(&inverse(&a.a));
                    let z: Vec<f64> = (0..D).map(|_| gaussian(&mut rng)).collect();
                    let theta: Vec<f64> = mean.iter().enumerate().map(|(i, m)| m + 0.5 * l[i].iter().enumerate().fold(0.0, |s, (k, lv)| s + lv * z[k])).collect();
                    sample = theta.iter().enumerate().fold(0.0, |s, (i, t)| s + t * xi(x, i));
                }
                Ranked { arm: name.clone(), expected, sample, observations: a.n }
            })
            .collect()
    }

    /// Personal adjustment of a grader verdict (`deltaScores[k] ?? 0`)
    pub fn preference(&self, user_id: &str, delta: &dyn Fn(&str) -> Option<f64>) -> f64 {
        let (_, state) = self.load(user_id);
        SCORE_KEYS.iter().enumerate().fold(0.0, |s, (i, k)| s + state.w.get(i).copied().unwrap_or(f64::NAN) * delta(k).unwrap_or(0.0))
    }

    /// Predicted slider offsets for this photo
    pub fn strength_offsets(&self, user_id: &str, x: &[f64]) -> Vec<(String, f64)> {
        let (_, state) = self.load(user_id);
        let mut out = Vec::new();
        for key in ADJUST_KEYS {
            let Some((_, m)) = state.strength.iter().find(|(k, _)| k == key) else { continue };
            if m.n == 0.0 || m.n.is_nan() {
                continue;
            }
            let w = solve(&m.a, &m.b);
            let v = w.iter().enumerate().fold(0.0, |s, (i, wi)| s + wi * xi(x, i));
            if v.abs() >= 0.02 {
                out.push((key.to_string(), jmax(-0.5, jmin(0.5, v))));
            }
        }
        out
    }

    /// `record(userId, { action, arm, assetId, x, detail, reward = REWARDS[action] })`
    #[allow(clippy::too_many_arguments)] // record(userId, { action, arm, assetId, x, detail, reward })
    /// Errs like JS throws when a `pair` lacks its winner or loser (the event row stays, the
    /// model is not updated)
    pub fn record(&self, user_id: &str, action: &str, arm: Option<&str>, asset_id: Option<&str>, x: Option<&[f64]>, detail: Option<&Value>, reward: Option<Option<f64>>) -> Result<(), String> {
        let reward = reward.unwrap_or_else(|| reward_of(action));
        let x_json = x.map(|x| vec_json(x).to_string());
        let detail_json = detail.map(|d| d.to_string());
        let _ = self.db.lock().execute(
            "INSERT INTO feedback_events (user_id, asset_id, arm, action, reward, features, detail, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![user_id, asset_id, arm, action, reward, x_json, detail_json, now_ms()],
        );
        let Some(x) = x else { return Ok(()) };
        let (version, mut state) = self.load(user_id);
        if let (Some(name), Some(r)) = (arm, reward) {
            let a = self.arm(&mut state, name);
            for i in 0..D {
                for j in 0..D {
                    a.a[i][j] += xi(x, i) * xi(x, j);
                }
                a.b[i] += r * xi(x, i);
            }
            a.n += 1.0;
        }
        if let Some(delta) = detail.and_then(|d| d.get("delta")).and_then(|d| d.as_object()) {
            for (key, dv) in delta {
                let Some(d) = dv.as_f64().filter(|d| d.is_finite()) else { continue };
                let Some((_, m)) = state.strength.iter_mut().find(|(k, _)| k == key) else { continue };
                for i in 0..D {
                    for j in 0..D {
                        m.a[i][j] += xi(x, i) * xi(x, j);
                    }
                    m.b[i] += d * xi(x, i);
                }
                m.n += 1.0;
            }
        }
        if let Some(pair) = detail.and_then(|d| d.get("pair")).filter(|p| crate::immich::truthy(p)) {
            for side in ["winner", "loser"] {
                if pair.get(side).is_none_or(|v| v.is_null()) {
                    return Err(format!("Cannot read properties of {} (reading 'aesthetic')", if pair.get(side).is_none() { "undefined" } else { "null" }));
                }
            }
            let get = |side: &str, k: &str| pair.get(side).and_then(|s| s.get(k)).and_then(|v| v.as_f64()).unwrap_or(0.0);
            let diff: Vec<f64> = SCORE_KEYS.iter().map(|k| get("winner", k) - get("loser", k)).collect();
            let dot = diff.iter().enumerate().fold(0.0, |s, (i, d)| s + d * state.w.get(i).copied().unwrap_or(f64::NAN));
            let p = 1.0 / (1.0 + (-dot).exp());
            state.w = state.w.iter().enumerate().map(|(i, w)| w + 0.5 * (1.0 - p) * diff[i] - 0.001 * w).collect();
            state.pn += 1.0;
        }
        self.store(user_id, version, &state);
        Ok(())
    }

    /// Feedback counts per (arm, action)
    #[cfg(test)]
    pub fn summary(&self, user_id: &str) -> Vec<(Option<String>, String, i64)> {
        let conn = self.db.lock();
        let mut stmt = match conn.prepare("SELECT arm, action, COUNT(*) AS n FROM feedback_events WHERE user_id = ? GROUP BY arm, action") {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(seed: u32) -> impl FnMut() -> f64 {
        let mut s = seed;
        move || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            s as f64 / 4294967296.0
        }
    }

    fn photo(night: bool, r: &mut impl FnMut() -> f64) -> Vec<f64> {
        let mut x = vec![0.0; D];
        x[0] = 1.0;
        x[1] = if night { 0.02 } else { 0.15 };
        x[2] = if night { 0.12 + r() * 0.05 } else { 0.45 + r() * 0.1 };
        x[3] = if night { 0.6 } else { 0.9 };
        x[4] = r() * 0.5;
        x[8] = 0.4 + r() * 0.2;
        x[9] = 0.4;
        x[10] = 0.5;
        x[11] = if night { 1.0 } else { 0.0 };
        x
    }

    #[test]
    fn learns_a_hidden_preference_for_bw_on_night_shots() {
        // learn.test.js: rewards follow a hidden rule; the learner must find it
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let arms = ["learned-mono-contrast", "learned-vivid", "learned-enhance"];
        let priors = vec![("learned-mono-contrast".to_string(), 2.0 / 35.0), ("learned-vivid".to_string(), 10.0 / 35.0), ("learned-enhance".to_string(), 10.0 / 35.0)];
        let learner = Learner::new(db, priors).unwrap();
        let mut r = rng(42);
        for i in 0..60 {
            let night = i % 2 == 0;
            let x = photo(night, &mut r);
            let liked = if night { "learned-mono-contrast" } else { "learned-vivid" };
            for arm in arms {
                let action = if arm == liked { "applied" } else { "dismissed" };
                learner.record("u", action, Some(arm), None, Some(&x), None, None).unwrap();
            }
        }
        let names: Vec<String> = arms.iter().map(|s| s.to_string()).collect();
        let best = |x: &[f64]| {
            let ranked = learner.rank("u", &names, x, false);
            ranked.into_iter().max_by(|a, b| a.expected.partial_cmp(&b.expected).unwrap()).unwrap().arm
        };
        assert_eq!(best(&photo(true, &mut r)), "learned-mono-contrast");
        assert_eq!(best(&photo(false, &mut r)), "learned-vivid");
        let versions: i64 = learner.db.lock().query_row("SELECT COUNT(*) FROM learner_models WHERE user_id = 'u'", [], |r| r.get(0)).unwrap();
        assert_eq!(versions, 5, "only the last 5 snapshots are kept");
    }

    #[test]
    fn tweaks_train_the_strength_model_and_pairs_the_preference() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let learner = Learner::new(db, vec![]).unwrap();
        let x = vec![1.0, 0.1, 0.4, 0.9, 0.2, 0.0, 0.0, 0.0, 0.5, 0.5, 0.5, 0.0];
        for _ in 0..5 {
            learner.record("u", "tweaked", Some("a"), None, Some(&x), Some(&json!({ "delta": { "pop": 0.3 }, "pair": { "winner": { "aesthetic": 6 }, "loser": { "aesthetic": 5 } } })), None).unwrap();
        }
        let offsets = learner.strength_offsets("u", &x);
        assert_eq!(offsets.len(), 1);
        assert_eq!(offsets[0].0, "pop");
        assert!(offsets[0].1 > 0.1);
        assert!(learner.preference("u", &|k| (k == "aesthetic").then_some(1.0)) > 0.0);
        // A stored feature vector that is too short ('[]') poisons nothing beyond NaN → null
        learner.record("u", "dismissed", Some("a"), None, Some(&[]), None, None).unwrap();
        assert!(learner.record("u", "applied", Some("a"), None, Some(&x), Some(&json!({ "pair": {} })), None).is_err(), "JS throws on a pair without scores");
        assert!(learner.summary("u").iter().any(|(_, a, n)| a == "dismissed" && *n == 1));
    }
}
