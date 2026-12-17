//! Environment configuration (src/config.js): same variables, same defaults.

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    pub base_url: String,
    pub immich_url: String,
    pub data_dir: PathBuf,
    pub app_secret: String,
    pub cache_dir: PathBuf,
    pub raw_edits: bool,
    pub gotify_url: String,
    pub gotify_token: String,
    pub model_dir: PathBuf,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `new URL(value).origin` / `.href` without trailing slashes, as config.js derives them
fn origin_of(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value).map_err(|e| format!("Invalid URL {value}: {e}"))?;
    Ok(url.origin().ascii_serialization())
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let base_url = origin_of(&env("APP_BASE_URL").unwrap_or_else(|| "https://editor.photos.by.vincent.mahn.ke".into()))?;
        let immich_raw = env("IMMICH_BASE_URL").unwrap_or_else(|| "https://photos.by.vincent.mahn.ke".into());
        let immich = url::Url::parse(&immich_raw).map_err(|e| format!("Invalid URL {immich_raw}: {e}"))?;
        let immich_url = immich.as_str().trim_end_matches('/').to_string();
        let cwd_data = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join("data");
        let data_dir = env("DATA_DIR").map(PathBuf::from).unwrap_or_else(|| cwd_data.clone());
        let cache_dir = env("CACHE_DIR").or_else(|| env("DATA_DIR")).map(PathBuf::from).unwrap_or_else(|| cwd_data.clone());
        let model_dir = env("MODEL_DIR").map(PathBuf::from).unwrap_or_else(|| cache_dir.join("models"));
        // Number(env.PORT || 3000)
        let port = match env("PORT") {
            Some(p) => p.trim().parse::<u16>().map_err(|_| format!("Invalid PORT {p}"))?,
            None => 3000,
        };
        Ok(Config {
            port,
            base_url,
            immich_url,
            data_dir,
            app_secret: env("APP_SECRET").unwrap_or_default(),
            cache_dir,
            raw_edits: std::env::var("RAW_EDITS").ok().as_deref() == Some("1"),
            gotify_url: env("GOTIFY_URL").unwrap_or_else(|| "https://notifications.by.vincent.mahn.ke".into()).trim_end_matches('/').to_string(),
            gotify_token: env("GOTIFY_TOKEN").unwrap_or_default(),
            model_dir,
        })
    }
}
