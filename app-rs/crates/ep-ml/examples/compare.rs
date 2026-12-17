//! Runs the grader and masker on f32 RGB images (8-byte header: width, height as u32 LE) and
//! prints the results as JSON, for comparison with the JS implementation:
//!   cargo run --release -p ep-ml --example compare -- MODEL_DIR img0.f32 …
use ep_ml::grader::{pixel_stats, Grader};
use ep_ml::masks::Masker;
use ep_ml::Img;
use serde_json::json;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = PathBuf::from(&args[0]);
    let grader = Grader::new(dir.clone());
    let masker = Masker::new(dir);
    let mut out = Vec::new();
    for file in &args[1..] {
        let bytes = std::fs::read(file).expect("image");
        let w = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        let h = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let d = bytes[8..].as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
        let img = Img { w, h, d };
        let t = std::time::Instant::now();
        let scores = grader.score(&img).expect("score");
        let t_score = t.elapsed().as_millis();
        let t = std::time::Instant::now();
        let m = masker.compute(&img);
        let t_masks = t.elapsed().as_millis();
        eprintln!("{file}: score {t_score} ms, masks {t_masks} ms");
        let (clipped, colourfulness) = pixel_stats(&img);
        out.push(json!({
            "scores": scores.to_json(true),
            "stats": { "clipped": clipped, "colourfulness": colourfulness },
            "masks": { "width": m.width, "height": m.height, "faces": m.faces.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
                "depth": m.depth.unwrap_or_default(), "sky": m.sky.unwrap_or_default(), "subject": m.subject.unwrap_or_default() },
        }));
    }
    println!("{}", serde_json::Value::Array(out));
}
