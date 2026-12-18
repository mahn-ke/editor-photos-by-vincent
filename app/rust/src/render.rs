//! Decoding originals and encoding the saved JPEG (src/render.js + render-worker.js).
//! sharp is replaced by the `image` crate (decode, EXIF orientation) and `jpeg-encoder`
//! (quality 92, 4:4:4, the same sRGB ICC profile and EXIF fields as sharp writes).

use ep_math::rgb16::RGB8_TO_16;
use image::{DynamicImage, ImageDecoder, ImageReader};
use std::io::Cursor;

/// The sRGB profile sharp embeds with `withIccProfile('srgb')` (libvips' built-in, CC0)
const SRGB_ICC: &[u8] = include_bytes!("../assets/srgb.icc");
/// sharp's `limitInputPixels` used by decode()
const LIMIT_INPUT_PIXELS: u64 = 268_402_689;

/// Upright 16-bit sRGB pixels, RGB interleaved
pub struct Rgb16 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u16>,
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    let head = head.trim_start_matches('\u{feff}').trim_start();
    head.starts_with("<svg") || (head.starts_with("<?xml") && head.contains("<svg"))
}

/// SVG at its intrinsic size (sharp renders SVG with librsvg at 72 dpi), on a transparent canvas
fn decode_svg(bytes: &[u8]) -> Result<DynamicImage, String> {
    let mut options = resvg::usvg::Options::default();
    options.fontdb_mut().load_system_fonts();
    let tree = resvg::usvg::Tree::from_data(bytes, &options).map_err(|e| e.to_string())?;
    let size = tree.size().to_int_size();
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size.width(), size.height()).ok_or("empty SVG")?;
    resvg::render(&tree, resvg::tiny_skia::Transform::default(), &mut pixmap.as_mut());
    // tiny-skia stores premultiplied RGBA; sharp's removeAlpha drops alpha without flattening
    let mut rgba = pixmap.take();
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            for v in &mut px[..3] {
                *v = ((*v as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    image::RgbaImage::from_raw(size.width(), size.height(), rgba).map(DynamicImage::ImageRgba8).ok_or_else(|| "SVG size mismatch".into())
}

/// `decode(bytes)`: upright (EXIF orientation applied), alpha removed, 16-bit RGB, with
/// sharp's exact 8 → 16-bit mapping for 8-bit sources
pub fn decode(bytes: &[u8]) -> Result<Rgb16, String> {
    if looks_like_svg(bytes) {
        return Ok(to_rgb16(decode_svg(bytes)?));
    }
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    if reader.format().is_none() {
        return Err("Input buffer contains unsupported image format".into());
    }
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > LIMIT_INPUT_PIXELS {
        return Err("Input image exceeds pixel limit".into());
    }
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    Ok(to_rgb16(img))
}

fn to_rgb16(img: DynamicImage) -> Rgb16 {
    let (width, height) = (img.width() as usize, img.height() as usize);
    let n = width * height;
    let mut data = vec![0u16; n * 3];
    match &img {
        DynamicImage::ImageLuma8(b) => {
            for (p, px) in b.pixels().enumerate() {
                let v = RGB8_TO_16[px.0[0] as usize];
                data[p * 3..p * 3 + 3].copy_from_slice(&[v, v, v]);
            }
        }
        DynamicImage::ImageLumaA8(b) => {
            for (p, px) in b.pixels().enumerate() {
                let v = RGB8_TO_16[px.0[0] as usize];
                data[p * 3..p * 3 + 3].copy_from_slice(&[v, v, v]);
            }
        }
        DynamicImage::ImageRgb8(b) => {
            for (o, v) in data.iter_mut().zip(b.as_raw()) {
                *o = RGB8_TO_16[*v as usize];
            }
        }
        DynamicImage::ImageRgba8(b) => {
            for (p, px) in b.pixels().enumerate() {
                for c in 0..3 {
                    data[p * 3 + c] = RGB8_TO_16[px.0[c] as usize];
                }
            }
        }
        DynamicImage::ImageLuma16(b) => {
            for (p, px) in b.pixels().enumerate() {
                data[p * 3..p * 3 + 3].copy_from_slice(&[px.0[0]; 3]);
            }
        }
        DynamicImage::ImageLumaA16(b) => {
            for (p, px) in b.pixels().enumerate() {
                data[p * 3..p * 3 + 3].copy_from_slice(&[px.0[0]; 3]);
            }
        }
        DynamicImage::ImageRgb16(b) => data.copy_from_slice(b.as_raw()),
        DynamicImage::ImageRgba16(b) => {
            for (p, px) in b.pixels().enumerate() {
                data[p * 3..p * 3 + 3].copy_from_slice(&px.0[..3]);
            }
        }
        other => {
            let rgb = other.to_rgb16();
            data.copy_from_slice(rgb.as_raw());
        }
    }
    Rgb16 { width, height, data }
}

/// 8-bit RGB, upright (masks, previews, suggestion work images: sharp's `.autoOrient().removeAlpha().raw()`)
pub fn decode_rgb8(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    if looks_like_svg(bytes) {
        let rgb = decode_svg(bytes)?.to_rgb8();
        return Ok((rgb.width() as usize, rgb.height() as usize, rgb.into_raw()));
    }
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    if reader.format().is_none() {
        return Err("Input buffer contains unsupported image format".into());
    }
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    let rgb = img.to_rgb8();
    Ok((rgb.width() as usize, rgb.height() as usize, rgb.into_raw()))
}

pub struct ExifDates {
    pub exif: String,
    pub offset: String,
    pub iso: String,
}

/// `new Date(string).getTime()` for the ISO strings Immich sends; strings without a zone are
/// read as UTC (the JS server runs with TZ=UTC in its container)
pub fn parse_date(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis());
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(d.and_utc().timestamp_millis());
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|d| d.and_utc().timestamp_millis());
    }
    // ±HH:MM offsets with a space or lower-case z
    chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%:z").ok().map(|d| d.timestamp_millis())
}

/// `Date.prototype.toISOString()`
pub fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default()
}

/// `exifDates(fileCreatedAt, localDateTime)`: EXIF date strings in the photo's own local time
pub fn exif_dates(file_created_at: Option<&str>, local_date_time: Option<&str>) -> Option<ExifDates> {
    let instant = parse_date(file_created_at?)?;
    let local = local_date_time.or(file_created_at).and_then(parse_date);
    let offset_minutes = local.map_or(0, |l| ep_math::jsm::js_round((l - instant) as f64 / 60000.0) as i64);
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.abs();
    let wall = chrono::DateTime::from_timestamp_millis(local.unwrap_or(instant))?;
    let offset = format!("{sign}{:02}:{:02}", abs / 60, abs % 60);
    Some(ExifDates {
        exif: wall.format("%Y:%m:%d %H:%M:%S").to_string(),
        iso: format!("{}{}", wall.format("%Y-%m-%dT%H:%M:%S"), offset),
        offset,
    })
}

// ---- EXIF (TIFF little-endian), with the fields and layout libvips writes for sharp -------

enum Field {
    Ascii(String),
    Short(u16),
    Long(u32),
    Rational(u32, u32),
    Undefined(Vec<u8>),
}

fn ifd(entries: &mut [(u16, Field)], start: u32, next: &mut Vec<u8>) -> Vec<u8> {
    entries.sort_by_key(|(tag, _)| *tag);
    let mut dir = Vec::new();
    dir.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let data_start = start + 2 + 12 * entries.len() as u32 + 4;
    for (tag, field) in entries.iter() {
        let (typ, count, bytes): (u16, u32, Vec<u8>) = match field {
            Field::Ascii(s) => {
                let mut b = s.as_bytes().to_vec();
                b.push(0);
                (2, b.len() as u32, b)
            }
            Field::Short(v) => (3, 1, v.to_le_bytes().to_vec()),
            Field::Long(v) => (4, 1, v.to_le_bytes().to_vec()),
            Field::Rational(n, d) => (5, 1, [n.to_le_bytes(), d.to_le_bytes()].concat()),
            Field::Undefined(b) => (7, b.len() as u32, b.clone()),
        };
        dir.extend_from_slice(&tag.to_le_bytes());
        dir.extend_from_slice(&typ.to_le_bytes());
        dir.extend_from_slice(&count.to_le_bytes());
        if bytes.len() <= 4 {
            let mut v = bytes.clone();
            v.resize(4, 0);
            dir.extend_from_slice(&v);
        } else {
            let offset = data_start + next.len() as u32;
            dir.extend_from_slice(&offset.to_le_bytes());
            next.extend_from_slice(&bytes);
            if next.len() % 2 == 1 {
                next.push(0);
            }
        }
    }
    dir.extend_from_slice(&0u32.to_le_bytes());
    dir
}

fn exif_segment(width: usize, height: usize, make: Option<&str>, model: Option<&str>, dates: Option<&ExifDates>) -> Vec<u8> {
    // Exif IFD first (its size decides where IFD0's data goes): build IFD0 with a placeholder
    let mut exif_entries: Vec<(u16, Field)> = vec![
        (0x9000, Field::Undefined(b"0210".to_vec())),
        (0x9101, Field::Undefined(vec![1, 2, 3, 0])),
        (0xa000, Field::Undefined(b"0100".to_vec())),
        (0xa001, Field::Short(65535)),
        (0xa002, Field::Long(width as u32)),
        (0xa003, Field::Long(height as u32)),
    ];
    if let Some(d) = dates {
        exif_entries.push((0x9003, Field::Ascii(d.exif.clone())));
        exif_entries.push((0x9011, Field::Ascii(d.offset.clone())));
    }
    let mut ifd0_entries: Vec<(u16, Field)> = vec![
        (0x0112, Field::Short(1)),
        (0x011a, Field::Rational(25400, 1000)),
        (0x011b, Field::Rational(25400, 1000)),
        (0x0128, Field::Short(2)),
        (0x0131, Field::Ascii("editor.photos.by.vincent.mahn.ke".into())),
        (0x0213, Field::Short(1)),
        (0x8769, Field::Long(0)),
    ];
    if let Some(m) = make.filter(|m| !m.is_empty()) {
        ifd0_entries.push((0x010f, Field::Ascii(m.to_string())));
    }
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        ifd0_entries.push((0x0110, Field::Ascii(m.to_string())));
    }
    if let Some(d) = dates {
        ifd0_entries.push((0x0132, Field::Ascii(d.exif.clone())));
    }
    // Two passes: the first measures IFD0, the second writes the real Exif IFD offset
    let mut data0 = Vec::new();
    let dir0 = ifd(&mut ifd0_entries, 8, &mut data0);
    let exif_start = 8 + dir0.len() as u32 + data0.len() as u32;
    for e in ifd0_entries.iter_mut() {
        if e.0 == 0x8769 {
            e.1 = Field::Long(exif_start);
        }
    }
    let mut data0 = Vec::new();
    let dir0 = ifd(&mut ifd0_entries, 8, &mut data0);
    let mut data1 = Vec::new();
    let dir1 = ifd(&mut exif_entries, exif_start, &mut data1);
    let mut out = b"Exif\0\0II*\0".to_vec();
    out.extend_from_slice(&8u32.to_le_bytes());
    out.extend(dir0);
    out.extend(data0);
    out.extend(dir1);
    out.extend(data1);
    out
}

/// `encodeJpeg`: quality 92, 4:4:4, sRGB profile, EXIF Software/Make/Model/dates
pub fn encode_jpeg(rgb: &[u8], width: usize, height: usize, make: Option<&str>, model: Option<&str>, dates: Option<&ExifDates>, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_4_4);
    encoder.add_app_segment(1, &exif_segment(width, height, make, model, dates)).map_err(|e| e.to_string())?;
    encoder.add_icc_profile(SRGB_ICC).map_err(|e| e.to_string())?;
    let (w, h) = (u16::try_from(width).map_err(|_| "Image too wide for JPEG")?, u16::try_from(height).map_err(|_| "Image too tall for JPEG")?);
    encoder.encode(rgb, w, h, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(out)
}

/// A plain JPEG (suggestion previews: `.jpeg({ quality })`, sharp's default 4:2:0, no metadata)
pub fn encode_plain_jpeg(rgb: &[u8], width: usize, height: usize, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    let (w, h) = (u16::try_from(width).map_err(|_| "Image too wide for JPEG")?, u16::try_from(height).map_err(|_| "Image too tall for JPEG")?);
    encoder.encode(rgb, w, h, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(out)
}

/// A single-channel 8-bit PNG (Tools masks)
pub fn encode_grey_png(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let buf = image::GrayImage::from_raw(width as u32, height as u32, data.to_vec()).ok_or("mask size mismatch")?;
    buf.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exif_dates_match_render_js() {
        let d = exif_dates(Some("2026-11-18T11:00:00.000Z"), Some("2026-11-18T12:30:00.000Z")).unwrap();
        assert_eq!((d.exif.as_str(), d.offset.as_str(), d.iso.as_str()), ("2026:11:18 12:30:00", "+01:30", "2026-11-18T12:30:00+01:30"));
        let d = exif_dates(Some("2026-11-18T11:00:00.000Z"), Some("2026-11-18T05:00:00.000Z")).unwrap();
        assert_eq!(d.offset, "-06:00");
        assert!(exif_dates(Some("not a date"), None).is_none());
        let d = exif_dates(Some("2026-11-18T11:00:00.000Z"), Some("garbage")).unwrap();
        assert_eq!((d.exif.as_str(), d.offset.as_str()), ("2026:11:18 11:00:00", "+00:00"));
    }

    #[test]
    fn encodes_a_jpeg_with_exif_and_icc() {
        let rgb: Vec<u8> = (0..64 * 48 * 3).map(|i| (i * 7 % 256) as u8).collect();
        let d = exif_dates(Some("2026-11-18T11:00:00.000Z"), Some("2026-11-18T12:30:00.000Z"));
        let jpg = encode_jpeg(&rgb, 64, 48, Some("Fake"), Some("Camera"), d.as_ref(), 92).unwrap();
        let decoded = decode(&jpg).unwrap();
        assert_eq!((decoded.width, decoded.height), (64, 48));
        assert!(jpg.windows(4).any(|w| w == b"Exif"));
        assert!(jpg.windows(11).any(|w| w == b"ICC_PROFILE"));
    }

    #[test]
    fn eight_bit_sources_use_sharps_mapping() {
        assert_eq!(RGB8_TO_16[1], 511);
        assert_eq!(RGB8_TO_16[128], 32768);
        assert_eq!(RGB8_TO_16[255], 65535);
    }
}
