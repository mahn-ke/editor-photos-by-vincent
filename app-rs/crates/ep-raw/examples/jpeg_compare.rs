//! Compares decode_upright_rgb8 with sharp's `autoOrient().raw()` on JPEGs written by sharp:
//! `cargo run -p ep-raw --release --example jpeg_compare -- <dir>`
fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("dir"));
    for o in [1, 6, 3, 8] {
        let (w, h, ours) = ep_raw::resample::decode_upright_rgb8(&dir.join(format!("cam-o{o}.jpg"))).unwrap();
        let js = std::fs::read(dir.join(format!("cam-o{o}.u8"))).unwrap();
        assert_eq!(ours.len(), js.len(), "size");
        let d: Vec<i32> = ours.iter().zip(&js).map(|(&a, &b)| (a as i32 - b as i32).abs()).collect();
        println!("orientation {o}: {w}x{h} max |diff| {} mean {:.3}", d.iter().max().unwrap(), d.iter().map(|&x| x as f64).sum::<f64>() / d.len() as f64);
    }
}
