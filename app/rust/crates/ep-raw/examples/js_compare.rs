//! Compares this port with app/src/raw.js on synthetic fixtures written by a Node driver
//! (`cargo run -p ep-raw --release --example js_compare -- <fixture dir>`). Prints max diffs.

use ep_raw::{dng, fit, raw, worker, Baseline, Img};
use serde_json::Value;
use std::path::Path;

fn f32s(p: &Path) -> Vec<f32> {
    std::fs::read(p).unwrap().as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
}

fn max_diff(a: &[f64], b: &[f64]) -> f64 {
    assert_eq!(a.len(), b.len(), "lengths differ");
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f64::max)
}

fn flat(v: &Value) -> Vec<f64> {
    match v {
        Value::Array(a) => a.iter().flat_map(flat).collect(),
        Value::Number(n) => vec![n.as_f64().unwrap()],
        Value::Null => vec![f64::NAN],
        _ => vec![],
    }
}

fn main() {
    let dir = std::env::args().nth(1).expect("fixture dir");
    let dir = Path::new(&dir);
    let js: Value = serde_json::from_slice(&std::fs::read(dir.join("js.json")).unwrap()).unwrap();
    let g = |k: &str| js[k].as_u64().unwrap() as usize;
    let (w0, h0, jw, jh) = (g("W0"), g("H0"), g("jw"), g("jh"));

    // JSON: JS's baseline parses and re-serialises to the same text
    let text = std::fs::read_to_string(dir.join("baseline.json")).unwrap();
    let js_baseline: Baseline = serde_json::from_str(&text).unwrap();
    let again = serde_json::to_string(&js_baseline).unwrap();
    println!("baseline JSON round trip identical: {}", again == text);
    if again != text {
        let (a, b) = (again.as_bytes(), text.as_bytes());
        let i = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
        println!("  first difference at byte {i}: rust …{}… js …{}…", &again[i.saturating_sub(30)..(i + 30).min(again.len())], &text[i.saturating_sub(30)..(i + 30).min(text.len())]);
    }

    // buildBaseline (+ fitDetail) from the same inputs
    let dev = Img { w: w0, h: h0, d: f32s(&dir.join("dev.f32")) };
    let jpeg = std::fs::read(dir.join("jpeg.u8")).unwrap();
    let preview = std::env::temp_dir().join("ep-raw-compare.preview.f32");
    let fitted = worker::fit_developed(dev.clone(), &jpeg, jw, jh, Some(&dir.join("camera.png")), &preview).unwrap();
    let b = &fitted.baseline;
    let a = b.alignment.unwrap();
    let ja = js_baseline.alignment.unwrap();
    println!("alignment rust {a:?}\n          js   {ja:?}");
    println!("curves max diff {:e}", max_diff(&b.curves.concat(), &js_baseline.curves.concat()));
    println!("matrix max diff {:e}", max_diff(&b.matrix.concat(), &js_baseline.matrix.concat()));
    println!("grid max diff {:e}", max_diff(&b.grid, &js_baseline.grid));
    println!("quality rust {} {} {}  js {} {} {}", b.median, b.p95, b.samples, js_baseline.median, js_baseline.p95, js_baseline.samples);
    println!("sharpen rust {:?}\n        js   {:?}", b.sharpen, js_baseline.sharpen);
    println!("whole baseline equal: {}", serde_json::to_string(b).unwrap() == text);
    println!("{}", fitted.log.join("\n"));

    // worker render from the JS baseline (camera detail transfer at the crop's size)
    let rendered = worker::render_developed(dev.clone(), &js_baseline, None, Some(&dir.join("camera.png")));
    let js_px: Vec<f64> = std::fs::read(dir.join("render.u16")).unwrap().as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b) as f64).collect();
    let ours: Vec<f64> = rendered.data.iter().map(|&v| v as f64).collect();
    println!("render (16-bit) {}x{} max diff {} (of 65535)", rendered.width, rendered.height, max_diff(&ours, &js_px));
    // sharpening fallback (no camera JPEG)
    let crop = dng::crop_for_baseline(dev, &ja);
    let mut sharpened = raw::apply_baseline(&crop, &js_baseline, 0.0);
    let s = js_baseline.sharpen.as_ref().unwrap();
    raw::sharpen(&mut sharpened, &s.gains, &s.cores);
    let js_sh: Vec<f64> = f32s(&dir.join("sharpened.f32")).iter().map(|&v| v as f64).collect();
    println!("sharpen fallback max diff {:e}", max_diff(&sharpened.d.iter().map(|&v| v as f64).collect::<Vec<_>>(), &js_sh));
    let r = fit::fit_detail(&crop, &js_baseline, &dir.join("camera.png")).unwrap();
    println!("fitDetail from JS baseline: gains {:?} cores {:?} detail {:?} noise {} (js noise {})", r.gains, r.cores, r.detail, r.noise, js["detailNoise"]);

    // colour
    let tags = |k: &str| js[k].as_object().unwrap().clone();
    let m1 = dng::camera_to_srgb(&tags("tags")).unwrap();
    let m2 = dng::camera_to_srgb(&tags("tagsXY")).unwrap();
    println!("cameraToSrgb AsShotNeutral max diff {:e}, neutral {:e}", max_diff(&m1.m.concat(), &flat(&js["m1"])), max_diff(&m1.neutral, &flat(&js["n1"])));
    println!("cameraToSrgb AsShotWhiteXY max diff {:e}, neutral {:e}", max_diff(&m2.m.concat(), &flat(&js["m2"])), max_diff(&m2.neutral, &flat(&js["n2"])));

    // payload parsers
    let maps = dng::parse_gain_maps(Some(&js["gainMaps"])).unwrap();
    let jm = js["parsed"]["maps"].as_array().unwrap();
    let mut gm = 0f64;
    for (m, j) in maps.iter().zip(jm) {
        gm = gm.max(max_diff(&m.gains.iter().map(|&v| v as f64).collect::<Vec<_>>(), &flat(&j["gains"])));
        assert_eq!((m.top, m.left, m.points_v, m.points_h), (j["top"].as_u64().unwrap() as u32, j["left"].as_u64().unwrap() as u32, j["pointsV"].as_u64().unwrap() as usize, j["pointsH"].as_u64().unwrap() as usize));
        assert_eq!([m.spacing_v, m.spacing_h, m.origin_v, m.origin_h], [j["spacingV"].as_f64().unwrap(), j["spacingH"].as_f64().unwrap(), j["originV"].as_f64().unwrap(), j["originH"].as_f64().unwrap()]);
    }
    println!("parseGainMaps: {} maps (js {}), gains max diff {gm:e}", maps.len(), jm.len());
    let warp = dng::parse_warp(Some(&js["warp"])).unwrap().unwrap();
    let jw_ = &js["parsed"]["warp"];
    println!("parseWarp max diff {:e}", max_diff(&[warp.kr.to_vec(), warp.kt.to_vec(), vec![warp.cx, warp.cy]].concat(), &[flat(&jw_["kr"]), flat(&jw_["kt"]), vec![jw_["cx"].as_f64().unwrap(), jw_["cy"].as_f64().unwrap()]].concat()));
    let t = dng::parse_gain_table(Some(&js["table"])).unwrap().unwrap();
    let jt = &js["parsed"]["table"];
    println!("parseGainTable max diff {:e} (weights {:e})", max_diff(&t.gains.iter().map(|&v| v as f64).collect::<Vec<_>>(), &flat(&jt["gains"])), max_diff(&t.weights, &flat(&jt["weights"])));

    // prepareSource's tag-driven corrections
    let small = Img { w: 96, h: 64, d: f32s(&dir.join("small.f32")) };
    let opts = raw::DenoiseOpts { luma: 3.0, chroma: 3.0, revert: 0.15, second: 1.0, levels: 5 };
    let prepared = dng::prepare_from(small, &tags("tagsFull"), Some(&opts)).unwrap();
    let js_prep: Vec<f64> = f32s(&dir.join("prepared.f32")).iter().map(|&v| v as f64).collect();
    println!("prepare (denoise, clip, gain maps, matrix, warp, gain table, orient) {}x{} max diff {:e}", prepared.w, prepared.h, max_diff(&prepared.d.iter().map(|&v| v as f64).collect::<Vec<_>>(), &js_prep));
}
