//! The baseline's JSON stays exactly what raw.js writes. `js-baseline.json` was written by
//! app/src/raw.js (buildBaseline + fitDetail on synthetic inputs).

use ep_raw::json::js_number;
use ep_raw::{Alignment, Baseline};
use serde_json::{json, Value};

const JS: &str = include_str!("js-baseline.json");

#[test]
fn a_baseline_written_by_js_reads_and_writes_back_byte_for_byte() {
    let b: Baseline = serde_json::from_str(JS).unwrap();
    assert_eq!(serde_json::to_string(&b).unwrap(), JS);
    assert!(b.alignment.is_some() && b.sharpen.is_some());
    let keys: Vec<String> = serde_json::from_str::<Value>(JS).unwrap().as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["v", "top", "curves", "matrix", "grid", "gridW", "gridH", "lbins", "quality", "alignment", "sharpen"]);
}

#[test]
fn older_and_extended_baselines_round_trip() {
    let mut v: Value = serde_json::from_str(JS).unwrap();
    let o = v.as_object_mut().unwrap();
    o.remove("sharpen"); // fitted without the camera JPEG
    o.insert("future".into(), json!({ "kept": [1, 2.5] }));
    let b = Baseline::from_json(&v).unwrap();
    assert!(b.sharpen.is_none());
    assert_eq!(b.to_json(), v, "unknown keys are kept");
}

#[test]
fn malformed_baselines_are_refused_instead_of_panicking() {
    let mut v: Value = serde_json::from_str(JS).unwrap();
    v["grid"] = json!([0, 1]);
    assert!(Baseline::from_json(&v).is_err());
    assert!(Baseline::from_json(&json!({ "top": 1 })).is_err());
    assert!(serde_json::from_str::<Baseline>("[]").is_err());
}

#[test]
fn numbers_are_written_like_json_stringify() {
    assert_eq!(js_number(16.0).to_string(), "16");
    assert_eq!(js_number(-0.0).to_string(), "0");
    assert_eq!(js_number(0.1234).to_string(), "0.1234");
    assert_eq!(js_number(f64::NAN), Value::Null);
    let a = Alignment { scale: 1.0, dx: 0.047153125, dy: 0.03128906249999994, confidence: 1.28 };
    let mut b: Baseline = serde_json::from_str(JS).unwrap();
    b.alignment = Some(a);
    assert!(serde_json::to_string(&b).unwrap().contains(r#""alignment":{"scale":1,"dx":0.047153125,"dy":0.03128906249999994,"confidence":1.28}"#));
}
