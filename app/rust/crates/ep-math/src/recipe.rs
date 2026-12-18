//! The edit recipe (port of public/edit/recipe.js, advanced.js normalisation, filters.js and
//! learned-presets.js). Normalised recipes are JSON values with JS key order and number
//! formatting, because they are stored in Immich metadata and SQLite next to JS-written ones.

use crate::js::{num, number, utf16_len};
use crate::jsm::js_round;
use crate::pipeline::{Adjust, Advanced, Crop, Filter, Geometry, Hsl, Recipe, Split};
use crate::tools::{Sky, SkyPalette, Tools, SKY_PALETTES};
use serde_json::{json, Map, Value};

pub const RECIPE_VERSION: i64 = 1;
pub const ADJUST_KEYS: [&str; 14] = [
    "hdr", "brightness", "contrast", "whitePoint", "highlights", "shadows", "blackPoint", "saturation", "warmth", "tint", "skinTone", "blueTone", "pop", "vignette",
];
pub const UNIPOLAR: [&str; 3] = ["hdr", "pop", "vignette"];
pub const ADJUST_LABELS: [&str; 14] = [
    "HDR effect", "Brightness", "Contrast", "White Point", "Highlights", "Shadow", "Black Point", "Saturation", "Warmth", "Tint", "Skin Tone", "Blue Tone", "Pop", "Vignette",
];
pub const ASPECTS: [&str; 11] = ["free", "original", "16:9", "9:16", "5:4", "4:5", "4:3", "3:4", "3:2", "2:3", "square"];
pub const MAX_ANGLE: f64 = 45.0;
const HSL_BANDS: [&str; 8] = ["red", "orange", "yellow", "green", "aqua", "blue", "purple", "magenta"];
const CURVE_CHANNELS: [&str; 4] = ["rgb", "r", "g", "b"];
const GRADING_REGIONS: [(&str, f64); 3] = [("shadows", 200.0), ("midtones", 30.0), ("highlights", 40.0)];

fn round(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    js_round(value * factor) / factor
}
fn clamp(value: f64, min: f64, max: f64) -> f64 {
    // Math.min(max, Math.max(min, value)): NaN stays NaN
    if value.is_nan() {
        return f64::NAN;
    }
    max.min(min.max(value))
}
/// recipe.js `num(value, fallback)`
fn num_or(value: Option<&Value>, fallback: f64) -> f64 {
    let n = number(value);
    if n.is_finite() {
        n
    } else {
        fallback
    }
}
/// advanced.js `clamp(v, lo, hi)`: non-finite → 0
fn aclamp(v: Option<&Value>, lo: f64, hi: f64) -> f64 {
    let n = number(v);
    hi.min(lo.max(if n.is_finite() { n } else { 0.0 }))
}
fn r3(v: f64) -> f64 {
    js_round(v * 1000.0) / 1000.0
}
/// `x ?? d`: missing or null → the default
fn or_default<'a>(v: Option<&'a Value>, d: &'a Value) -> &'a Value {
    match v {
        None | Some(Value::Null) => d,
        Some(x) => x,
    }
}
/// `v?.[key]` for objects (arrays/strings are indexed by the caller where JS would)
fn get<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v.and_then(|x| x.as_object()).and_then(|o| o.get(key))
}

/// advanced.js `normalizeAdvanced`
pub fn normalize_advanced(a: Option<&Value>) -> Value {
    let x = a.filter(|v| v.is_object());
    let zero = json!(0);
    let one = json!(1);
    let half = json!(0.5);
    let points = |list: Option<&Value>| -> Value {
        let items: Vec<&Value> = list.and_then(|l| l.as_array()).map(|a| a.iter().take(16).collect()).unwrap_or_default();
        let mut pts: Vec<[f64; 2]> = items
            .into_iter()
            .map(|p| {
                let at = |i: usize| -> Option<Value> {
                    match p {
                        Value::Array(a) => a.get(i).cloned(),
                        // "0.5"[0] is "0": strings index by UTF-16 unit
                        Value::String(s) => s.encode_utf16().nth(i).map(|u| Value::String(String::from_utf16_lossy(&[u]))),
                        _ => None,
                    }
                };
                [r3(aclamp(at(0).as_ref(), 0.0, 1.0)), r3(aclamp(at(1).as_ref(), 0.0, 1.0))]
            })
            .collect();
        pts.sort_by(|p, q| p[0].partial_cmp(&q[0]).unwrap_or(std::cmp::Ordering::Equal));
        let mut kept = Vec::new();
        for (i, p) in pts.iter().enumerate() {
            if i == 0 || p[0] - pts[i - 1][0] > 0.005 {
                kept.push(json!([num(p[0]), num(p[1])]));
            }
        }
        Value::Array(kept)
    };
    let lv = get(x, "levels");
    let mut out = Map::new();
    out.insert("exposure".into(), num(r3(aclamp(Some(or_default(get(x, "exposure"), &zero)), -3.0, 3.0))));
    out.insert("clarity".into(), num(r3(aclamp(Some(or_default(get(x, "clarity"), &zero)), -1.0, 1.0))));
    out.insert("dehaze".into(), num(r3(aclamp(Some(or_default(get(x, "dehaze"), &zero)), -1.0, 1.0))));
    out.insert(
        "levels".into(),
        json!({
            "inBlack": num(r3(aclamp(Some(or_default(get(lv, "inBlack"), &zero)), 0.0, 0.5))),
            "inWhite": num(r3(aclamp(Some(or_default(get(lv, "inWhite"), &one)), 0.5, 1.0))),
            "gamma": num(r3(aclamp(Some(or_default(get(lv, "gamma"), &one)), 0.2, 5.0))),
            "outBlack": num(r3(aclamp(Some(or_default(get(lv, "outBlack"), &zero)), 0.0, 0.5))),
            "outWhite": num(r3(aclamp(Some(or_default(get(lv, "outWhite"), &one)), 0.5, 1.0))),
        }),
    );
    let curves = get(x, "curves");
    let mut cm = Map::new();
    for c in CURVE_CHANNELS {
        cm.insert(c.into(), points(get(curves, c)));
    }
    out.insert("curves".into(), Value::Object(cm));
    let hsl = get(x, "hsl");
    let mut hm = Map::new();
    for name in HSL_BANDS {
        let b = get(hsl, name);
        hm.insert(
            name.into(),
            json!({
                "h": num(r3(aclamp(Some(or_default(get(b, "h"), &zero)), -1.0, 1.0))),
                "s": num(r3(aclamp(Some(or_default(get(b, "s"), &zero)), -1.0, 1.0))),
                "l": num(r3(aclamp(Some(or_default(get(b, "l"), &zero)), -1.0, 1.0))),
            }),
        );
    }
    out.insert("hsl".into(), Value::Object(hm));
    let grading = get(x, "grading");
    let mut gm = Map::new();
    for (r, default_hue) in GRADING_REGIONS {
        let region = get(grading, r);
        let dh = json!(default_hue);
        gm.insert(
            r.into(),
            json!({
                "hue": num(js_round(aclamp(Some(or_default(get(region, "hue"), &dh)), 0.0, 360.0))),
                "sat": num(r3(aclamp(Some(or_default(get(region, "sat"), &zero)), 0.0, 1.0))),
            }),
        );
    }
    gm.insert("balance".into(), num(r3(aclamp(Some(or_default(get(grading, "balance"), &zero)), -1.0, 1.0))));
    gm.insert("blending".into(), num(r3(aclamp(Some(or_default(get(grading, "blending"), &half)), 0.0, 1.0))));
    out.insert("grading".into(), Value::Object(gm));
    let sharpen = get(x, "sharpen");
    out.insert(
        "sharpen".into(),
        json!({
            "amount": num(r3(aclamp(Some(or_default(get(sharpen, "amount"), &zero)), 0.0, 1.0))),
            "radius": num(r3(aclamp(Some(or_default(get(sharpen, "radius"), &one)), 0.5, 3.0))),
        }),
    );
    out.insert("noise".into(), num(r3(aclamp(Some(or_default(get(x, "noise"), &zero)), 0.0, 1.0))));
    out.insert("grain".into(), num(r3(aclamp(Some(or_default(get(x, "grain"), &zero)), 0.0, 1.0))));
    let vig = get(x, "vignette");
    out.insert(
        "vignette".into(),
        json!({
            "amount": num(r3(aclamp(Some(or_default(get(vig, "amount"), &zero)), -1.0, 1.0))),
            "midpoint": num(r3(aclamp(Some(or_default(get(vig, "midpoint"), &half)), 0.0, 1.0))),
            "roundness": num(r3(aclamp(Some(or_default(get(vig, "roundness"), &zero)), -1.0, 1.0))),
            "feather": num(r3(aclamp(Some(or_default(get(vig, "feather"), &half)), 0.0, 1.0))),
        }),
    );
    Value::Object(out)
}

fn f(v: &Value, path: &[&str]) -> f64 {
    let mut cur = v;
    for k in path {
        cur = match cur.get(k) {
            Some(x) => x,
            None => return 0.0,
        };
    }
    cur.as_f64().unwrap_or(0.0)
}

/// advanced.js `isAdvancedIdentity` (on a normalised value)
pub fn is_advanced_identity(n: &Value) -> bool {
    let lv = |k: &str| f(n, &["levels", k]);
    f(n, &["exposure"]) == 0.0
        && f(n, &["clarity"]) == 0.0
        && f(n, &["dehaze"]) == 0.0
        && lv("inBlack") == 0.0
        && lv("inWhite") == 1.0
        && lv("gamma") == 1.0
        && lv("outBlack") == 0.0
        && lv("outWhite") == 1.0
        && CURVE_CHANNELS.iter().all(|c| n["curves"][c].as_array().is_none_or(|a| a.is_empty()))
        && HSL_BANDS.iter().all(|b| f(n, &["hsl", b, "h"]) == 0.0 && f(n, &["hsl", b, "s"]) == 0.0 && f(n, &["hsl", b, "l"]) == 0.0)
        && GRADING_REGIONS.iter().all(|(r, _)| f(n, &["grading", r, "sat"]) == 0.0)
        && f(n, &["sharpen", "amount"]) == 0.0
        && f(n, &["noise"]) == 0.0
        && f(n, &["grain"]) == 0.0
        && f(n, &["vignette", "amount"]) == 0.0
}

/// recipe.js `defaultRecipe()`
pub fn default_recipe() -> Value {
    normalize(&Value::Null)
}

/// recipe.js `normalizeRecipe(input)`: validates and clamps anything from a browser,
/// metadata or suggestion. The result has JS key order and JSON number formatting.
pub fn normalize(input: &Value) -> Value {
    let r = if input.is_object() { Some(input) } else { None };
    let g = r.and_then(|r| r.get("geometry")).filter(|g| !is_falsy(g));
    let mut out = Map::new();
    out.insert("v".into(), json!(RECIPE_VERSION));
    let source = get(r, "source");
    let raw_id = get(source, "rawAssetId").and_then(|v| v.as_str());
    let kind_raw = get(source, "kind").and_then(|v| v.as_str()) == Some("raw");
    out.insert(
        "source".into(),
        match (kind_raw, raw_id) {
            (true, Some(id)) => json!({
                "kind": "raw",
                "rawAssetId": id,
                "baselineId": get(source, "baselineId").and_then(|v| v.as_str()).map_or(Value::Null, |s| Value::String(s.into())),
            }),
            _ => json!({ "kind": "jpeg" }),
        },
    );
    let rot = js_round(num_or(get(g, "rotate90"), 0.0));
    let rot = ((rot % 4.0) + 4.0) % 4.0;
    let aspect = get(g, "aspect").and_then(|v| v.as_str()).filter(|a| ASPECTS.contains(a)).unwrap_or("free");
    let mut geometry = Map::new();
    geometry.insert("rotate90".into(), num(rot));
    geometry.insert("angle".into(), num(round(clamp(num_or(get(g, "angle"), 0.0), -MAX_ANGLE, MAX_ANGLE), 2)));
    geometry.insert("aspect".into(), json!(aspect));
    geometry.insert("crop".into(), normalize_crop(get(g, "crop")));
    out.insert("geometry".into(), Value::Object(geometry));
    let adjust_in = get(r, "adjust");
    let mut adjust = Map::new();
    for key in ADJUST_KEYS {
        let min = if UNIPOLAR.contains(&key) { 0.0 } else { -1.0 };
        adjust.insert(key.into(), num(round(clamp(num_or(get(adjust_in, key), 0.0), min, 1.0), 2)));
    }
    out.insert("adjust".into(), Value::Object(adjust));
    let filter = get(r, "filter");
    let id = get(filter, "id").and_then(|v| v.as_str()).filter(|s| utf16_len(s) <= 40).unwrap_or("none");
    out.insert("filter".into(), json!({ "id": id, "strength": num(round(clamp(num_or(get(filter, "strength"), 1.0), 0.0, 1.0), 2)) }));
    let t = get(r, "tools").filter(|v| !is_falsy(v));
    let sky = get(t, "sky");
    let palette = get(sky, "palette").and_then(|v| v.as_str()).filter(|p| SKY_PALETTES.contains(p)).unwrap_or("vivid");
    let pl = get(t, "portraitLight");
    let blur = get(t, "blur");
    let focus = get(blur, "focus");
    out.insert(
        "tools".into(),
        json!({
            "sky": { "palette": palette, "strength": num(round(clamp(num_or(get(sky, "strength"), 0.0), 0.0, 1.0), 2)) },
            "colorFocus": { "strength": num(round(clamp(num_or(get(get(t, "colorFocus"), "strength"), 0.0), 0.0, 1.0), 2)) },
            "portraitLight": {
                "x": num(round(clamp(num_or(get(pl, "x"), 0.3), 0.0, 1.0), 3)),
                "y": num(round(clamp(num_or(get(pl, "y"), 0.25), 0.0, 1.0), 3)),
                "strength": num(round(clamp(num_or(get(pl, "strength"), 0.0), 0.0, 1.0), 2)),
            },
            "blur": {
                "strength": num(round(clamp(num_or(get(blur, "strength"), 0.0), 0.0, 1.0), 2)),
                "focus": {
                    "x": num(round(clamp(num_or(get(focus, "x"), 0.5), 0.0, 1.0), 3)),
                    "y": num(round(clamp(num_or(get(focus, "y"), 0.5), 0.0, 1.0), 3)),
                },
            },
        }),
    );
    out.insert("advanced".into(), normalize_advanced(get(r, "advanced")));
    Value::Object(out)
}

fn is_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().is_none_or(|x| x == 0.0 || x.is_nan()),
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}

fn normalize_crop(crop: Option<&Value>) -> Value {
    let Some(c) = crop.filter(|c| c.is_object()) else { return Value::Null };
    let w = clamp(num_or(c.get("w"), 1.0), 0.01, 1.0);
    let h = clamp(num_or(c.get("h"), 1.0), 0.01, 1.0);
    json!({
        "cx": num(round(clamp(num_or(c.get("cx"), 0.5), 0.0, 1.0), 5)),
        "cy": num(round(clamp(num_or(c.get("cy"), 0.5), 0.0, 1.0), 5)),
        "w": num(round(w, 5)),
        "h": num(round(h, 5)),
    })
}

/// recipe.js `isIdentity`
pub fn is_identity(recipe: &Value) -> bool {
    let r = normalize(recipe);
    let g = &r["geometry"];
    let full_crop = g["crop"].is_null() || ((f(g, &["crop", "w"]) - 1.0).abs() < 1e-4 && (f(g, &["crop", "h"]) - 1.0).abs() < 1e-4);
    f(g, &["rotate90"]) == 0.0
        && f(g, &["angle"]) == 0.0
        && full_crop
        && ADJUST_KEYS.iter().all(|k| f(&r, &["adjust", k]) == 0.0)
        && (r["filter"]["id"] == "none" || f(&r, &["filter", "strength"]) == 0.0)
        && f(&r, &["tools", "sky", "strength"]) == 0.0
        && f(&r, &["tools", "colorFocus", "strength"]) == 0.0
        && f(&r, &["tools", "portraitLight", "strength"]) == 0.0
        && f(&r, &["tools", "blur", "strength"]) == 0.0
        && is_advanced_identity(&r["advanced"])
}

/// recipe.js `describeRecipe(recipe, filterNames)`
pub fn describe(recipe: &Value, filter_names: Option<&[(String, String)]>) -> String {
    use crate::js::{number_to_string, to_fixed};
    let r = normalize(recipe);
    let mut parts: Vec<String> = Vec::new();
    let angle = f(&r, &["geometry", "angle"]);
    if angle != 0.0 {
        parts.push(format!("Straighten {}{}°", if angle > 0.0 { "+" } else { "−" }, number_to_string(angle.abs())));
    }
    let rot = f(&r, &["geometry", "rotate90"]);
    if rot != 0.0 {
        parts.push(format!("Rotate {}°", number_to_string(rot * 90.0)));
    }
    if !r["geometry"]["crop"].is_null() && (f(&r, &["geometry", "crop", "w"]) < 0.999 || f(&r, &["geometry", "crop", "h"]) < 0.999) {
        parts.push("Crop".into());
    }
    for (i, key) in ADJUST_KEYS.iter().enumerate() {
        let value = f(&r, &["adjust", key]);
        if value != 0.0 {
            parts.push(format!("{} {}{}", ADJUST_LABELS[i], if value > 0.0 { "+" } else { "−" }, to_fixed(value.abs(), 2)));
        }
    }
    let id = r["filter"]["id"].as_str().unwrap_or("none");
    if id != "none" && f(&r, &["filter", "strength"]) > 0.0 {
        let name = filter_names.and_then(|names| names.iter().find(|(k, _)| k == id).map(|(_, n)| n.clone()));
        parts.push(name.filter(|n| !n.is_empty()).unwrap_or_else(|| id.to_string()));
    }
    if f(&r, &["tools", "sky", "strength"]) != 0.0 {
        parts.push(format!("Sky ({})", r["tools"]["sky"]["palette"].as_str().unwrap_or("vivid")));
    }
    if f(&r, &["tools", "colorFocus", "strength"]) != 0.0 {
        parts.push("Color focus".into());
    }
    if f(&r, &["tools", "portraitLight", "strength"]) != 0.0 {
        parts.push("Portrait light".into());
    }
    if f(&r, &["tools", "blur", "strength"]) != 0.0 {
        parts.push("Blur".into());
    }
    if !is_advanced_identity(&r["advanced"]) {
        parts.push("Advanced".into());
    }
    if parts.is_empty() {
        "No changes".into()
    } else {
        parts.join(", ")
    }
}

// ---- Filters (filters.js + the learned looks registered by learned-presets.js) ----------

pub struct FilterDef {
    pub id: &'static str,
    pub name: &'static str,
    pub adjust: &'static [(&'static str, f64)],
    pub mono: bool,
    pub split: Option<([f64; 3], [f64; 3], f64)>,
}

const SEPIA_SPLIT: Option<([f64; 3], [f64; 3], f64)> = Some(([0.04, 0.015, -0.03], [0.06, 0.03, -0.04], 1.0));

pub static FILTERS: &[FilterDef] = &[
    FilterDef { id: "none", name: "None", adjust: &[], mono: false, split: None },
    FilterDef { id: "vivid", name: "Vivid", adjust: &[("saturation", 0.35), ("contrast", 0.15), ("pop", 0.1), ("blueTone", 0.15)], mono: false, split: None },
    FilterDef { id: "warm", name: "Warm", adjust: &[("warmth", 0.3), ("saturation", 0.08), ("highlights", -0.1)], mono: false, split: None },
    FilterDef { id: "cool", name: "Cool", adjust: &[("warmth", -0.3), ("tint", 0.05), ("contrast", 0.05)], mono: false, split: None },
    FilterDef { id: "golden", name: "Golden", adjust: &[("warmth", 0.4), ("saturation", 0.12), ("shadows", 0.1), ("highlights", -0.15)], mono: false, split: Some(([0.01, 0.0, -0.02], [0.03, 0.015, -0.02], 1.0)) },
    FilterDef { id: "matte", name: "Matte", adjust: &[("blackPoint", -0.4), ("highlights", -0.2), ("saturation", -0.15), ("contrast", -0.1)], mono: false, split: None },
    FilterDef { id: "faded", name: "Faded", adjust: &[("blackPoint", -0.55), ("contrast", -0.25), ("saturation", -0.3), ("warmth", 0.08)], mono: false, split: None },
    FilterDef { id: "punch", name: "Punch", adjust: &[("contrast", 0.3), ("pop", 0.35), ("saturation", 0.15), ("blackPoint", 0.15)], mono: false, split: None },
    FilterDef { id: "teal", name: "Teal & Orange", adjust: &[("contrast", 0.15), ("saturation", 0.1)], mono: false, split: Some(([-0.03, 0.01, 0.035], [0.04, 0.015, -0.03], 1.0)) },
    FilterDef { id: "dusk", name: "Dusk", adjust: &[("warmth", 0.15), ("tint", 0.2), ("shadows", -0.1), ("saturation", 0.1)], mono: false, split: Some(([0.01, -0.01, 0.04], [0.04, 0.01, 0.0], 1.0)) },
    FilterDef {
        id: "neon",
        name: "Neon night",
        adjust: &[("contrast", 0.35), ("saturation", 0.35), ("blueTone", 0.45), ("blackPoint", 0.15), ("warmth", -0.3), ("tint", 0.2), ("pop", 0.25), ("highlights", -0.15)],
        mono: false,
        split: Some(([-0.03, 0.02, 0.07], [0.08, -0.03, 0.07], 1.0)),
    },
    FilterDef { id: "mono", name: "Mono", adjust: &[("contrast", 0.1)], mono: true, split: None },
    FilterDef { id: "mono-contrast", name: "Mono High Contrast", adjust: &[("contrast", 0.45), ("blackPoint", 0.25), ("pop", 0.2)], mono: true, split: None },
    FilterDef { id: "mono-soft", name: "Mono Soft", adjust: &[("contrast", -0.1), ("blackPoint", -0.25), ("highlights", -0.15)], mono: true, split: None },
    FilterDef { id: "sepia", name: "Sepia", adjust: &[("contrast", 0.1), ("blackPoint", -0.15)], mono: true, split: SEPIA_SPLIT },
    FilterDef { id: "learned-vivid", name: "Vivid look", adjust: crate::presets::LEARNED_PRESETS[0].adjust, mono: false, split: None },
    FilterDef { id: "learned-enhance", name: "Gentle enhance", adjust: crate::presets::LEARNED_PRESETS[1].adjust, mono: false, split: None },
    FilterDef { id: "learned-blue-sky", name: "Deep blue sky", adjust: crate::presets::LEARNED_PRESETS[2].adjust, mono: false, split: None },
    FilterDef { id: "learned-warm-lift", name: "Warm lift", adjust: crate::presets::LEARNED_PRESETS[3].adjust, mono: false, split: None },
    FilterDef { id: "learned-mono-contrast", name: "B&W contrast", adjust: crate::presets::LEARNED_PRESETS[4].adjust, mono: true, split: None },
    FilterDef { id: "learned-sepia", name: "Sepia contrast", adjust: crate::presets::LEARNED_PRESETS[5].adjust, mono: true, split: SEPIA_SPLIT },
];

pub fn filter(id: &str) -> Option<&'static FilterDef> {
    FILTERS.iter().find(|f| f.id == id)
}

/// filters.js `filterNames()` (with the learned looks, as every server module loads them)
pub fn filter_names() -> Vec<(String, String)> {
    FILTERS.iter().map(|f| (f.id.to_string(), f.name.to_string())).collect()
}

// ---- Typed recipe for the pipeline ----------------------------------------------------

/// A normalised recipe value → the pipeline's typed recipe
pub fn to_recipe(n: &Value) -> Recipe {
    let a = |k: &str| f(n, &["adjust", k]);
    let adjust = Adjust {
        hdr: a("hdr"),
        brightness: a("brightness"),
        contrast: a("contrast"),
        white_point: a("whitePoint"),
        highlights: a("highlights"),
        shadows: a("shadows"),
        black_point: a("blackPoint"),
        saturation: a("saturation"),
        warmth: a("warmth"),
        tint: a("tint"),
        skin_tone: a("skinTone"),
        blue_tone: a("blueTone"),
        pop: a("pop"),
        vignette: a("vignette"),
    };
    let g = &n["geometry"];
    let crop = if g["crop"].is_object() {
        Some(Crop { cx: f(g, &["crop", "cx"]), cy: f(g, &["crop", "cy"]), w: f(g, &["crop", "w"]), h: f(g, &["crop", "h"]) })
    } else {
        None
    };
    let geometry = Geometry { rotate90: f(g, &["rotate90"]) as u32, angle: f(g, &["angle"]), crop };
    let fdef = n["filter"]["id"].as_str().and_then(filter);
    let filter = fdef.map(|d| {
        // pipeline.js iterates ADJUST_KEYS: keep that order
        let mut adj: Vec<(&'static str, f64)> = Vec::new();
        for key in ADJUST_KEYS {
            if let Some(&(_, v)) = d.adjust.iter().find(|(k, _)| *k == key) {
                adj.push((key, v));
            }
        }
        Filter { adjust: adj, mono: d.mono, split: d.split.map(|(s, h, amount)| Split { shadows: s, highlights: h, amount }) }
    });
    let adv = &n["advanced"];
    let points = |c: &str| -> Vec<[f64; 2]> {
        adv["curves"][c].as_array().map(|a| a.iter().map(|p| [p[0].as_f64().unwrap_or(0.0), p[1].as_f64().unwrap_or(0.0)]).collect()).unwrap_or_default()
    };
    let hsl = HSL_BANDS.map(|b| Hsl { h: f(adv, &["hsl", b, "h"]), s: f(adv, &["hsl", b, "s"]), l: f(adv, &["hsl", b, "l"]) });
    let grading = GRADING_REGIONS.map(|(r, _)| (f(adv, &["grading", r, "hue"]), f(adv, &["grading", r, "sat"])));
    let advanced = Advanced {
        exposure: f(adv, &["exposure"]),
        clarity: f(adv, &["clarity"]),
        dehaze: f(adv, &["dehaze"]),
        in_black: f(adv, &["levels", "inBlack"]),
        in_white: f(adv, &["levels", "inWhite"]),
        gamma: f(adv, &["levels", "gamma"]),
        out_black: f(adv, &["levels", "outBlack"]),
        out_white: f(adv, &["levels", "outWhite"]),
        curves: [points("rgb"), points("r"), points("g"), points("b")],
        hsl,
        grading,
        balance: f(adv, &["grading", "balance"]),
        blending: f(adv, &["grading", "blending"]),
        sharpen_amount: f(adv, &["sharpen", "amount"]),
        sharpen_radius: f(adv, &["sharpen", "radius"]),
        noise: f(adv, &["noise"]),
        grain: f(adv, &["grain"]),
        vig_amount: f(adv, &["vignette", "amount"]),
        vig_midpoint: f(adv, &["vignette", "midpoint"]),
        vig_roundness: f(adv, &["vignette", "roundness"]),
        vig_feather: f(adv, &["vignette", "feather"]),
    };
    let t = &n["tools"];
    let tools = Tools {
        sky: Sky { palette: t["sky"]["palette"].as_str().and_then(SkyPalette::parse).unwrap_or(SkyPalette::Vivid), strength: f(t, &["sky", "strength"]) },
        color_focus: f(t, &["colorFocus", "strength"]),
        portrait_light: (f(t, &["portraitLight", "x"]), f(t, &["portraitLight", "y"]), f(t, &["portraitLight", "strength"])),
        blur: (f(t, &["blur", "strength"]), f(t, &["blur", "focus", "x"]), f(t, &["blur", "focus", "y"])),
    };
    Recipe { geometry, adjust, filter, filter_strength: if fdef.is_some() { f(n, &["filter", "strength"]) } else { 0.0 }, advanced, tools }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_recipe_has_js_shape() {
        let d = default_recipe();
        let s = serde_json::to_string(&d).unwrap();
        assert!(s.starts_with(r#"{"v":1,"source":{"kind":"jpeg"},"geometry":{"rotate90":0,"angle":0,"aspect":"free","crop":null},"adjust":{"hdr":0,"brightness":0"#), "{s}");
        assert!(s.contains(r#""filter":{"id":"none","strength":1},"tools":{"sky":{"palette":"vivid","strength":0},"colorFocus":{"strength":0},"portraitLight":{"x":0.3,"y":0.25,"strength":0},"blur":{"strength":0,"focus":{"x":0.5,"y":0.5}}},"advanced":{"exposure":0"#), "{s}");
        assert!(is_identity(&d));
        assert_eq!(describe(&d, None), "No changes");
    }

    #[test]
    fn clamps_and_describes() {
        let r = normalize(&json!({ "geometry": { "angle": 2.5, "rotate90": -1, "crop": { "w": 0.5 } }, "adjust": { "contrast": 0.3, "pop": -0.5, "warmth": "0.2" }, "filter": { "id": "mono" } }));
        assert_eq!(r["geometry"]["rotate90"], json!(3));
        assert_eq!(r["adjust"]["pop"], json!(0));
        assert_eq!(r["adjust"]["warmth"], json!(0.2));
        assert_eq!(r["geometry"]["crop"], json!({ "cx": 0.5, "cy": 0.5, "w": 0.5, "h": 1 }));
        assert_eq!(describe(&r, Some(&filter_names())), "Straighten +2.5°, Rotate 270°, Crop, Contrast +0.30, Warmth +0.20, Mono");
        assert!(!is_identity(&r));
    }

    #[test]
    fn curve_points_are_sorted_and_deduplicated() {
        let a = normalize_advanced(Some(&json!({ "curves": { "rgb": [[0.5, 0.6], [0.2, 0.1], [0.502, 0.9], "x"] } })));
        assert_eq!(a["curves"]["rgb"], json!([[0, 0], [0.2, 0.1], [0.5, 0.6]]));
    }
}
