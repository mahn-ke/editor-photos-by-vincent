//! Runs the worker jobs on a synthetic DNG (written by a Node driver together with raw.js's
//! results) and compares: `cargo run -p ep-raw --release --example dng_compare -- <dir>`
use ep_raw::{dng, worker, Baseline};
use std::path::Path;

fn f32s(p: &Path) -> Vec<f32> {
    std::fs::read(p).unwrap().as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
}
fn max_diff(a: &[f64], b: &[f64]) -> f64 {
    assert_eq!(a.len(), b.len(), "lengths differ");
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f64::max)
}

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("dir"));
    let dng_file = dir.join("synthetic.dng");
    let tags = dng::read_tags(&dng_file).unwrap();
    let js_tags: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("dng-tags.json")).unwrap()).unwrap();
    let (mut a, mut b) = (tags.clone(), js_tags.as_object().unwrap().clone());
    a.remove("SourceFile"); // the path as given (absolute here, relative in the JS run)
    b.remove("SourceFile");
    println!("readTags identical (apart from SourceFile): {} ({} tags)", a == b, a.len());
    let dev = dng::prepare_source(&dng_file, dng::denoise_defaults().as_ref()).unwrap();
    let js_dev: Vec<f64> = f32s(&dir.join("dng-dev.f32")).iter().map(|&v| v as f64).collect();
    println!("prepareSource {}x{} max diff {:e}", dev.w, dev.h, max_diff(&dev.d.iter().map(|&v| v as f64).collect::<Vec<_>>(), &js_dev));

    let preview = std::fs::read(dir.join("dng-preview.u8")).unwrap();
    let out = std::env::temp_dir().join("ep-raw-dng.preview.f32");
    let fitted = worker::fit(&dng_file, &preview, 360, 480, Some(&dir.join("dng-camera.png")), &out).unwrap();
    let js_fit: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("dng-fit.json")).unwrap()).unwrap();
    let js_baseline = Baseline::from_json(&js_fit["baseline"]).unwrap();
    println!("fit: baseline identical {}, sizes rust {}x{} crop {}x{} / js {}x{} crop {}x{}", fitted.baseline == js_baseline,
        fitted.width, fitted.height, fitted.crop_width, fitted.crop_height, js_fit["width"], js_fit["height"], js_fit["cropWidth"], js_fit["cropHeight"]);
    let (r, j) = (&fitted.baseline, &js_baseline);
    println!("  alignment rust {:?}\n            js   {:?}", r.alignment, j.alignment);
    println!("  quality rust {}/{}/{} js {}/{}/{}", r.median, r.p95, r.samples, j.median, j.p95, j.samples);
    println!("  max diff curves {:e} matrix {:e} grid {:e}", max_diff(&r.curves.concat(), &j.curves.concat()), max_diff(&r.matrix.concat(), &j.matrix.concat()), max_diff(&r.grid, &j.grid));
    println!("  sharpen rust {:?}\n          js   {:?}", r.sharpen, j.sharpen);
    println!("  baseline JSON text identical: {}", serde_json::to_string(&fitted.baseline).unwrap() == serde_json::to_string(&js_fit["baseline"]).unwrap());
    println!("  preview.f32 identical: {}", std::fs::read(&out).unwrap() == std::fs::read(dir.join("dng-preview.f32")).unwrap());
    println!("  {}", fitted.log.join("; "));

    let rendered = worker::render(&dng_file, &js_baseline, None, None).unwrap();
    let js_px: Vec<f64> = std::fs::read(dir.join("dng-render.u16")).unwrap().as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b) as f64).collect();
    println!("render (sharpening path) {}x{} max diff {} of 65535", rendered.width, rendered.height, max_diff(&rendered.data.iter().map(|&v| v as f64).collect::<Vec<_>>(), &js_px));
    let ours = worker::render(&dng_file, &fitted.baseline, None, None).unwrap();
    let d: Vec<f64> = ours.data.iter().zip(&js_px).map(|(&a, &b)| (a as f64 - b).abs() / 257.0).collect();
    println!("render with the Rust-fitted vs the JS-fitted baseline: max {:.2}, mean {:.3} (8-bit levels)", d.iter().cloned().fold(0.0, f64::max), d.iter().sum::<f64>() / d.len() as f64);
    let sized = worker::render(&dng_file, &js_baseline, Some((482, 641)), Some(&dir.join("dng-camera.png"))).unwrap();
    let resampled = worker::render(&dng_file, &js_baseline, Some((400, 533)), Some(&dir.join("dng-camera.png"))).unwrap();
    println!("render with camera detail: fitEdges {}x{}, resample {}x{}", sized.width, sized.height, resampled.width, resampled.height);
}
