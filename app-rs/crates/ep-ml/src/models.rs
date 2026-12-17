// Model files are downloaded on first use into MODEL_DIR, pinned to a repository revision and
// verified by sha256, so a changed upstream file is never used (port of src/ml/models.js).
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const HF: &str = "https://huggingface.co";

pub struct ModelSpec {
    pub name: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub size: u64,
    pub licence: &'static str,
}

pub static MODELS: &[ModelSpec] = &[
    ModelSpec {
        name: "clip-vision",
        url: "/Xenova/clip-vit-base-patch32/resolve/6b7c523703ae26e39be4b03774966f8571c7f523/onnx/vision_model_quantized.onnx",
        sha256: "583fd1110a514667812fee7d684952aaf82a99b959760c8d7dca7e0ab9839299",
        size: 89117001,
        licence: "MIT (OpenAI CLIP, Xenova ONNX export)",
    },
    ModelSpec {
        name: "depth",
        url: "/onnx-community/depth-anything-v2-small/resolve/4472b7362082ad9968fee890ca0f1e5aca36b93d/onnx/model_int8.onnx",
        sha256: "01aa7a23de3f4a0ee1a2bb9997e6918104c85a9f95dea46d27b9b3fb0c6b9001",
        size: 27258801,
        licence: "Apache-2.0 (Depth Anything V2 Small)",
    },
    ModelSpec {
        name: "matte",
        url: "/Xenova/modnet/resolve/fa2fa546052fba4c08921230a26cc69a333fca12/onnx/model_quantized.onnx",
        sha256: "92e49898c3e05a6d7a944fc67a8cb87c4aad754ffb6ebd949528c7d1105fee3a",
        size: 6632188,
        licence: "Apache-2.0 (MODNet)",
    },
    ModelSpec {
        name: "sky",
        url: "/JianyuanWang/skyseg/resolve/3ba8c6df1d9ba9ff26f637c7ba9568ac11a9aa7f/skyseg.onnx",
        sha256: "ab9c34c64c3d821220a2886a4a06da4642ffa14d5b30e8d5339056a089aa1d39",
        size: 175997079,
        licence: "MIT (U²-Net sky segmentation)",
    },
    ModelSpec {
        name: "face",
        url: "https://github.com/opencv/opencv_zoo/raw/f12e12798e8314f7c074a6656816c048dcc95b7a/models/face_detection_yunet/face_detection_yunet_2023mar.onnx",
        sha256: "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4",
        size: 232589,
        licence: "MIT (YuNet, OpenCV Zoo); used only to locate faces for Portrait light",
    },
];

pub fn spec(name: &str) -> Option<&'static ModelSpec> {
    MODELS.iter().find(|m| m.name == name)
}

impl ModelSpec {
    /// Absolute download URL (Hugging Face paths are stored relative to the hub)
    pub fn download_url(&self) -> String {
        if self.url.starts_with('/') {
            format!("{HF}{}", self.url)
        } else {
            self.url.to_string()
        }
    }
}

pub fn model_path(name: &str, model_dir: &Path) -> Result<PathBuf, String> {
    spec(name).ok_or_else(|| format!("Unknown model {name}"))?;
    Ok(model_dir.join(format!("{name}.onnx")))
}

fn sha256_file(file: &Path) -> Result<String, String> {
    let mut f = fs::File::open(file).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

// One download per file at a time; a second caller waits and then finds the file in place
fn file_lock(file: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.entry(file.to_path_buf()).or_default().clone()
}

/// The model file, downloaded and checksum-verified on first use
pub fn ensure_model(name: &str, model_dir: &Path) -> Result<PathBuf, String> {
    let spec = spec(name).ok_or_else(|| format!("Unknown model {name}"))?;
    let file = model_path(name, model_dir)?;
    let present = |f: &Path| fs::metadata(f).map(|m| m.len() == spec.size).unwrap_or(false);
    if present(&file) {
        return Ok(file);
    }
    let lock = file_lock(&file);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if present(&file) {
        return Ok(file);
    }
    fs::create_dir_all(model_dir).map_err(|e| e.to_string())?;
    let tmp = PathBuf::from(format!("{}.download", file.display()));
    log::info!("Downloading model {name} ({} MB)", (spec.size as f64 / 1e6).round());
    let response = ureq::get(&spec.download_url()).call().map_err(|e| match e {
        ureq::Error::StatusCode(code) => format!("Model download {name} failed: HTTP {code}"),
        other => format!("Model download {name} failed: {other}"),
    })?;
    let mut reader = response.into_body().into_reader();
    let mut out = fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("Model download {name} failed: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())?;
    drop(out);
    if sha256_file(&tmp)? != spec.sha256 {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Model {name} failed its checksum"));
    }
    fs::rename(&tmp, &file).map_err(|e| e.to_string())?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_urls() {
        let dir = Path::new("/models");
        assert_eq!(model_path("depth", dir).unwrap(), PathBuf::from("/models/depth.onnx"));
        assert!(model_path("nope", dir).is_err());
        assert!(spec("sky").unwrap().download_url().starts_with("https://huggingface.co/JianyuanWang/"));
        assert!(spec("face").unwrap().download_url().starts_with("https://github.com/"));
        assert_eq!(MODELS.len(), 5);
    }

    #[test]
    fn present_files_of_the_right_size_are_used_without_download() {
        let dir = std::env::temp_dir().join(format!("ep-ml-models-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("face.onnx");
        fs::write(&file, vec![0u8; spec("face").unwrap().size as usize]).unwrap();
        assert_eq!(ensure_model("face", &dir).unwrap(), file);
        fs::remove_dir_all(&dir).unwrap();
    }
}
