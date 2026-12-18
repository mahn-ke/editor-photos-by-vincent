//! Development of a synthetic DNG through exiftool and dcraw_emu (skipped when they are not
//! installed), then the worker's fit and render on it.

use ep_raw::{dng, worker};
use std::path::{Path, PathBuf};

fn tools_available() -> bool {
    let ok = |var: &str, default: &str| {
        let program = std::env::var(var).unwrap_or_else(|_| default.into());
        std::process::Command::new(program).arg("-ver").output().is_ok()
    };
    ok("EXIFTOOL", "exiftool") && std::process::Command::new(std::env::var("DCRAW_EMU").unwrap_or_else(|_| "dcraw_emu".into())).output().is_ok()
}

/// A little-endian DNG: RGGB CFA of a smooth scene with a checkerboard, colour matrices,
/// as-shot neutral, noise profile and EXIF orientation 6
fn synthetic_dng(path: &Path, w: u32, h: u32) {
    enum V {
        Short(Vec<u16>),
        Long(Vec<u32>),
        Byte(Vec<u8>),
        Ascii(&'static str),
        Rational(Vec<f64>),
        SRational(Vec<f64>),
        Double(Vec<f64>),
    }
    let cm = [1.1648, -0.6376, 0.0243, -0.3076, 1.1736, 0.1491, 0.0019, 0.1399, 0.6466];
    let fm = [0.552, 0.3075, 0.1048, 0.1175, 0.9251, -0.0425, -0.0803, -0.5379, 1.4432];
    let mut cfa = vec![0u16; (w * h) as usize];
    let mut seed = 99u32;
    for y in 0..h {
        for x in 0..w {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (seed as f64 / 4294967296.0 - 0.5) * 0.01;
            let checker = if ((x >> 4) ^ (y >> 4)) & 1 == 1 { 0.12 } else { 0.0 };
            let (fx, fy) = (x as f64 / w as f64, y as f64 / h as f64);
            let scene = [0.08 + 0.5 * fx + checker, 0.1 + 0.4 * fy + checker, 0.12 + 0.3 * (1.0 - fx) + checker * 0.5];
            let c = match (y & 1, x & 1) { (0, 0) => 0, (1, 1) => 2, _ => 1 };
            let v = (scene[c] * [0.5, 1.0, 0.7][c] * 0.8 + noise) * 16383.0;
            cfa[(y * w + x) as usize] = v.round().clamp(0.0, 16383.0) as u16;
        }
    }
    let entries: Vec<(u16, V)> = vec![
        (254, V::Long(vec![0])), (256, V::Long(vec![w])), (257, V::Long(vec![h])), (258, V::Short(vec![16])), (259, V::Short(vec![1])),
        (262, V::Short(vec![32803])), (271, V::Ascii("Synthetic\0")), (272, V::Ascii("Test\0")), (273, V::Long(vec![0])),
        (274, V::Short(vec![6])), (277, V::Short(vec![1])), (278, V::Long(vec![h])), (279, V::Long(vec![w * h * 2])), (284, V::Short(vec![1])),
        (33421, V::Short(vec![2, 2])), (33422, V::Byte(vec![0, 1, 1, 2])), (50706, V::Byte(vec![1, 4, 0, 0])), (50707, V::Byte(vec![1, 1, 0, 0])),
        (50708, V::Ascii("Synthetic Test\0")), (50714, V::Long(vec![0])), (50717, V::Long(vec![16383])),
        (50721, V::SRational(cm.to_vec())), (50728, V::Rational(vec![0.5, 1.0, 0.7])), (50778, V::Short(vec![21])),
        (50964, V::SRational(fm.to_vec())), (51041, V::Double(vec![1e-4, 1e-6, 1.2e-4, 1.1e-6, 1e-4, 9e-7])),
    ];
    let encode = |v: &V| -> (u16, u32, Vec<u8>) {
        let rat = |x: f64| ((x * 10000.0).round() as i32, 10000i32);
        match v {
            V::Short(a) => (3, a.len() as u32, a.iter().flat_map(|x| x.to_le_bytes()).collect()),
            V::Long(a) => (4, a.len() as u32, a.iter().flat_map(|x| x.to_le_bytes()).collect()),
            V::Byte(a) => (1, a.len() as u32, a.clone()),
            V::Ascii(s) => (2, s.len() as u32, s.as_bytes().to_vec()),
            V::Rational(a) => (5, a.len() as u32, a.iter().flat_map(|&x| { let (n, d) = rat(x); [(n as u32).to_le_bytes(), (d as u32).to_le_bytes()].concat() }).collect()),
            V::SRational(a) => (10, a.len() as u32, a.iter().flat_map(|&x| { let (n, d) = rat(x); [n.to_le_bytes(), d.to_le_bytes()].concat() }).collect()),
            V::Double(a) => (12, a.len() as u32, a.iter().flat_map(|x| x.to_le_bytes()).collect()),
        }
    };
    let ifd_size = 2 + entries.len() * 12 + 4;
    let mut ifd = vec![0u8; ifd_size];
    ifd[0..2].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut blobs = Vec::new();
    let mut offset = 8 + ifd_size as u32;
    let mut strip_slot = 0;
    for (i, (tag, v)) in entries.iter().enumerate() {
        let o = 2 + i * 12;
        let (ty, count, data) = encode(v);
        ifd[o..o + 2].copy_from_slice(&tag.to_le_bytes());
        ifd[o + 2..o + 4].copy_from_slice(&ty.to_le_bytes());
        ifd[o + 4..o + 8].copy_from_slice(&count.to_le_bytes());
        if *tag == 273 {
            strip_slot = o + 8;
        }
        if data.len() <= 4 {
            ifd[o + 8..o + 8 + data.len()].copy_from_slice(&data);
        } else {
            ifd[o + 8..o + 12].copy_from_slice(&offset.to_le_bytes());
            offset += data.len() as u32 + (data.len() % 2) as u32;
            blobs.extend_from_slice(&data);
            if data.len() % 2 == 1 {
                blobs.push(0);
            }
        }
    }
    ifd[strip_slot..strip_slot + 4].copy_from_slice(&offset.to_le_bytes());
    let mut file = vec![0x49, 0x49, 42, 0, 8, 0, 0, 0];
    file.extend_from_slice(&ifd);
    file.extend_from_slice(&blobs);
    file.extend(cfa.iter().flat_map(|v| v.to_le_bytes()));
    std::fs::write(path, file).unwrap();
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ep-raw-test-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_synthetic_dng_develops_upright_and_fits_its_own_camera_look() {
    if !tools_available() {
        eprintln!("skipped: exiftool/dcraw_emu not installed");
        return;
    }
    let dir = scratch("fit");
    let file = dir.join("synthetic.dng");
    synthetic_dng(&file, 320, 240);
    let tags = dng::read_tags(&file).unwrap();
    assert_eq!(tags.get("Orientation").and_then(|v| v.as_u64()), Some(6));
    assert!(dng::camera_to_srgb(&tags).is_some(), "colour matrices read");
    assert!(dng::parse_noise_profile(tags.get("NoiseProfile")).is_some(), "noise profile read");
    let dev = dng::prepare_source(&file, dng::denoise_defaults().as_ref()).unwrap();
    assert_eq!((dev.w, dev.h), (240, 320), "turned upright");
    assert!(dev.d.iter().all(|v| v.is_finite()), "finite (the colour matrix may go below 0, as in JS)");

    // The camera "JPEG": the developed image, tone-mapped; its preview is the same pixels
    let look: Vec<u8> = dev.d.iter().map(|&v| (255.0 * (1.5 * v as f64).min(1.0).powf(0.6)).round() as u8).collect();
    let camera = dir.join("camera.png");
    image::RgbImage::from_raw(dev.w as u32, dev.h as u32, look.clone()).unwrap().save(&camera).unwrap();
    let preview = dir.join("preview.f32");
    let fitted = worker::fit(&file, &look, dev.w, dev.h, Some(&camera), &preview).unwrap();
    let b = &fitted.baseline;
    assert!(b.median <= ep_raw::MAX_DELTA_E, "camera look matched: median error {}", b.median);
    assert!(b.alignment.unwrap().confidence >= 0.2, "aligned: {:?}", b.alignment);
    assert!(b.sharpen.is_some(), "sharpening fitted from the camera JPEG");
    assert_eq!(std::fs::metadata(&preview).unwrap().len() as usize, fitted.width * fitted.height * 12);
    assert_eq!((fitted.crop_width, fitted.crop_height), (240, 320));

    // Render at the JPEG's size with its detail, and slightly larger (edges extended)
    let out = worker::render(&file, b, Some((240, 320)), Some(&camera)).unwrap();
    assert_eq!((out.width, out.height, out.data.len()), (240, 320, 240 * 320 * 3));
    let err: f64 = out.data.iter().zip(&look).map(|(&a, &c)| (a as f64 / 257.0 - c as f64).abs()).sum::<f64>() / look.len() as f64;
    assert!(err < 6.0, "the render looks like the camera JPEG: mean error {err} levels");
    let wider = worker::render(&file, b, Some((242, 321)), None).unwrap();
    assert_eq!((wider.width, wider.height), (242, 321));
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_file_that_is_not_a_dng_fails_cleanly() {
    if !tools_available() {
        eprintln!("skipped: exiftool/dcraw_emu not installed");
        return;
    }
    let dir = scratch("bad");
    let file = dir.join("not.dng");
    std::fs::write(&file, b"not a raw file").unwrap();
    assert!(dng::prepare_source(&file, None).is_err());
    std::fs::remove_dir_all(dir).ok();
}
