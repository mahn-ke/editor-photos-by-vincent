//! Pixel RAW+JPEG pairs (src/raw-pairs.js): PXL_<date>_<time>[.VARIANT…].RAW-01[…].jpg and
//! PXL_<date>_<time>[…].RAW-02.ORIGINAL.dng of the same shot.

use crate::immich::{Auth, Immich, Result};
use crate::render::parse_date;
use serde_json::Value;

const MAX_SKEW_MS: i64 = 2000;

#[derive(Debug, Clone, PartialEq)]
pub struct PairKey {
    pub base: String,
    pub variant: String,
    pub part: &'static str,
}

/// /^(PXL_\d{8}_\d{6,9})((?:\.[A-Z]+)*)\.RAW-0([12])\b/i
pub fn pair_key(file_name: &str) -> Option<PairKey> {
    let b = file_name.as_bytes();
    if b.len() < 4 || !b[..4].eq_ignore_ascii_case(b"PXL_") {
        return None;
    }
    let mut i = 4;
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits(i) < 8 {
        return None;
    }
    // \d{8} exactly, then "_"
    i += 8;
    if b.get(i) != Some(&b'_') {
        return None;
    }
    i += 1;
    let run = digits(i);
    if run < 6 {
        return None;
    }
    // \d{6,9} is greedy but backtracks: the following group needs "." so take up to 9 digits
    // only if a "." follows; more digits than 9 cannot match
    if run > 9 {
        return None;
    }
    i += run;
    let base = file_name[..i].to_string();
    // ((?:\.[A-Z]+)*) then \.RAW-0([12])\b — case-insensitive; the variant group is greedy but
    // must leave ".RAW-0x" to match, so scan segments and try the RAW suffix at each boundary
    let rest = &file_name[i..];
    let mut pos = 0;
    let rb = rest.as_bytes();
    loop {
        // Try ".RAW-0[12]\b" here
        if rb.len() >= pos + 7 && rb[pos] == b'.' && rb[pos + 1..pos + 6].eq_ignore_ascii_case(b"RAW-0") && (rb[pos + 6] == b'1' || rb[pos + 6] == b'2') {
            let boundary = rb.get(pos + 7).is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'));
            if boundary {
                return Some(PairKey { base, variant: rest[..pos].to_ascii_uppercase(), part: if rb[pos + 6] == b'1' { "jpeg" } else { "raw" } });
            }
        }
        // Otherwise consume one "\.[A-Z]+" segment
        if rb.get(pos) != Some(&b'.') {
            return None;
        }
        let letters = rb[pos + 1..].iter().take_while(|c| c.is_ascii_alphabetic()).count();
        if letters == 0 {
            return None;
        }
        pos += 1 + letters;
    }
}

fn s<'a>(a: &'a Value, k: &str) -> &'a str {
    a.get(k).and_then(|v| v.as_str()).unwrap_or("")
}

fn is_dng(a: &Value) -> bool {
    s(a, "originalFileName").to_ascii_lowercase().ends_with(".dng") || s(a, "originalMimeType").to_ascii_lowercase().contains("dng")
}
fn is_jpeg(a: &Value) -> bool {
    let n = s(a, "originalFileName").to_ascii_lowercase();
    n.ends_with(".jpg") || n.ends_with(".jpeg") || s(a, "originalMimeType") == "image/jpeg"
}

/// The JPEG and DNG of the same shot from a list of candidate assets
pub fn match_pair(assets: &[Value], key: &PairKey) -> Option<(Value, Value)> {
    let same: Vec<&Value> = assets.iter().filter(|a| !a.get("isTrashed").is_some_and(crate::immich::truthy) && pair_key(s(a, "originalFileName")).is_some_and(|k| k.base == key.base)).collect();
    let jpeg = same.iter().find(|a| pair_key(s(a, "originalFileName")).is_some_and(|k| k.part == "jpeg") && is_jpeg(a))?;
    let raw = same.iter().find(|a| pair_key(s(a, "originalFileName")).is_some_and(|k| k.part == "raw") && is_dng(a))?;
    let skew = match (parse_date(s(jpeg, "fileCreatedAt")), parse_date(s(raw, "fileCreatedAt"))) {
        (Some(a), Some(b)) => (a - b).abs(),
        _ => return None,
    };
    if skew > MAX_SKEW_MS {
        return None;
    }
    let model = |a: &Value| a.get("exifInfo").and_then(|e| e.get("model")).filter(|m| crate::immich::truthy(m)).cloned();
    if let (Some(a), Some(b)) = (model(jpeg), model(raw)) {
        if a != b {
            return None;
        }
    }
    Some(((*jpeg).clone(), (*raw).clone()))
}

pub enum StackOutcome {
    Already,
    Skipped,
    Stacked { stack_id: String },
}

/// Stacks the pair with the JPEG side shown
pub async fn stack_pair(immich: &Immich, auth: &Auth, jpeg: &Value, raw: &Value) -> Result<StackOutcome> {
    let stack_id = |a: &Value| a.get("stack").and_then(|st| st.get("id")).and_then(|v| v.as_str()).map(String::from);
    let (js, rs) = (stack_id(jpeg), stack_id(raw));
    if js.is_some() && rs == js {
        return Ok(StackOutcome::Already);
    }
    if rs.is_some() && rs != js {
        return Ok(StackOutcome::Skipped);
    }
    let head = jpeg.get("stack").and_then(|st| st.get("primaryAssetId")).and_then(|v| v.as_str()).unwrap_or(s(jpeg, "id")).to_string();
    let created = immich.create_stack(auth, &[head, s(raw, "id").to_string()]).await?;
    Ok(StackOutcome::Stacked { stack_id: created.get("id").map(crate::immich::js_string).unwrap_or_default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pair_keys_recognise_pixel_raw_naming() {
        assert_eq!(pair_key("PXL_20260301_101530123.RAW-02.ORIGINAL.dng"), Some(PairKey { base: "PXL_20260301_101530123".into(), variant: "".into(), part: "raw" }));
        assert_eq!(pair_key("PXL_20260301_101530123.NIGHT.RAW-01.MP.COVER.jpg"), Some(PairKey { base: "PXL_20260301_101530123".into(), variant: ".NIGHT".into(), part: "jpeg" }));
        assert_eq!(pair_key("IMG_1234.jpg"), None);
        assert_eq!(pair_key("PXL_1_1.RAW-01.jpg"), None);
        assert_eq!(pair_key("pxl_20260301_101530.night.portrait.raw-02.x"), Some(PairKey { base: "pxl_20260301_101530".into(), variant: ".NIGHT.PORTRAIT".into(), part: "raw" }));
        assert_eq!(pair_key("PXL_20260301_101530.RAW-012"), None);
    }

    #[test]
    fn matches_the_two_halves() {
        let j2 = json!({ "id": "j", "originalFileName": "PXL_20260101_000000000.RAW-01.jpg", "fileCreatedAt": "2026-01-01T00:00:00Z" });
        let r2 = json!({ "id": "r", "originalFileName": "PXL_20260101_000000000.RAW-02.ORIGINAL.dng", "fileCreatedAt": "2026-01-01T00:00:01Z" });
        let key = pair_key("PXL_20260101_000000000.RAW-01.jpg").unwrap();
        assert!(match_pair(&[j2.clone(), r2.clone()], &key).is_some());
        let far = json!({ "id": "r", "originalFileName": "PXL_20260101_000000000.RAW-02.ORIGINAL.dng", "fileCreatedAt": "2026-01-01T00:00:09Z" });
        assert!(match_pair(&[j2, far], &key).is_none(), "too far apart in time");
    }
}
