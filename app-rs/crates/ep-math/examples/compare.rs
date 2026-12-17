//! JS-vs-Rust check: reads cases written by a node driver (recipes, an f32 image, masks) and
//! prints normalised recipes, summaries and FNV hashes of renders, auto recipes and tilt.
use ep_math::{auto, horizon, pipeline, recipe, tools, Img};
use serde_json::{json, Value};

fn fnv(data: &[f32]) -> String {
    let mut h: u32 = 0x811c9dc5;
    for v in data {
        for b in v.to_bits().to_le_bytes() {
            h ^= b as u32;
            h = h.wrapping_mul(0x01000193);
        }
    }
    format!("{h:08x}")
}

fn main() {
    let dir = std::env::args().nth(1).expect("dir");
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(format!("{dir}/cases.json")).unwrap()).unwrap();
    let read = |name: &str| -> Vec<f32> { std::fs::read(format!("{dir}/{name}")).unwrap().chunks(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect() };
    let (w, h) = (cases["w"].as_u64().unwrap() as usize, cases["h"].as_u64().unwrap() as usize);
    let img = Img { w, h, d: read("img.f32") };
    let (mw, mh) = (cases["mw"].as_u64().unwrap() as usize, cases["mh"].as_u64().unwrap() as usize);
    let masks = tools::Masks {
        width: mw,
        height: mh,
        sky: Some(read("sky.f32")),
        subject: Some(read("subject.f32")),
        depth: Some(read("depth.f32")),
        faces: cases["faces"].as_array().unwrap().iter().map(|f| tools::Face { x: f["x"].as_f64().unwrap(), y: f["y"].as_f64().unwrap(), w: f["w"].as_f64().unwrap(), h: f["h"].as_f64().unwrap(), score: f["score"].as_f64().unwrap() }).collect(),
    };
    let names = recipe::filter_names();
    let mut out = Vec::new();
    for r in cases["recipes"].as_array().unwrap() {
        let n = recipe::normalize(r);
        let typed = recipe::to_recipe(&n);
        let plain = pipeline::render(&img, &typed);
        let with = pipeline::render_with(&img, &typed, Some(&masks));
        out.push(json!({
            "normalized": serde_json::to_string(&n).unwrap(),
            "describe": recipe::describe(r, Some(&names)),
            "describeNoNames": recipe::describe(r, None),
            "identity": recipe::is_identity(r),
            "render": format!("{}x{} {}", plain.w, plain.h, fnv(&plain.d)),
            "renderTools": format!("{}x{} {}", with.w, with.h, fnv(&with.d)),
            "rgb8": format!("{:?}", &pipeline::to_rgb8(&with)[..12]),
        }));
    }
    let s = auto::measure(&img);
    let a = auto::auto_recipes(&s);
    let t = horizon::detect_tilt(&img);
    let small = pipeline::resize(&img, 37, 23);
    println!("{}", json!({
        "cases": out,
        "stats": [s.p01, s.p05, s.p25, s.p50, s.p75, s.p95, s.p99, s.clipped_high, s.clipped_low, s.saturation, s.cast_rg, s.cast_yb],
        "dynamic": format!("{:?}", a.dynamic),
        "tilt": [t.angle, t.confidence],
        "resize": fnv(&small.d),
    }));
}
