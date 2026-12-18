//! Compares resample::resize_rgb8 with sharp's resize (files written by a Node driver):
//! `cargo run -p ep-raw --release --example resize_compare -- <dir>`
fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("dir"));
    let cases = [(1440, 1080, 320, 240, "down"), (1210, 910, 1200, 905, "near"), (1180, 890, 1200, 905, "up"), (360, 480, 320, 427, "cover1"), (1440, 1081, 320, 240, "cover2"), (1920, 1440, 320, 240, "cover3")];
    for (w, h, nw, nh, name) in cases {
        let src = std::fs::read(dir.join(format!("rs-{name}-src.u8"))).unwrap();
        let js = std::fs::read(dir.join(format!("rs-{name}-out.u8"))).unwrap();
        // "cover" cases: sharp's default fit, as buildBaseline calls it
        let ours = ep_raw::resample::resize_rgb8(&src, w, h, nw, nh);
        assert_eq!(ours.len(), js.len(), "{name}: size");
        let diffs: Vec<i32> = ours.iter().zip(&js).map(|(&a, &b)| (a as i32 - b as i32).abs()).collect();
        let max = diffs.iter().max().unwrap();
        let mean = diffs.iter().map(|&d| d as f64).sum::<f64>() / diffs.len() as f64;
        let within1 = diffs.iter().filter(|&&d| d <= 1).count() as f64 / diffs.len() as f64;
        println!("{name} {w}x{h} -> {nw}x{nh}: max |diff| {max}, mean {mean:.3}, {:.2}% within ±1", within1 * 100.0);
    }
}
