//! Push notifications through Gotify (src/notify.js), sent once a batch of uploads settled and a
//! day passed since its first new suggestion.

use serde_json::json;
use std::time::Duration;

pub struct Notifier {
    url: String,
    token: String,
    http: reqwest::Client,
}

pub fn suggestions_message(n: usize) -> String {
    format!("{n} new photo suggestion{} - Tap to open and review!", if n == 1 { "" } else { "s" })
}

/// Background jobs that mean a batch of uploads is still being worked through
pub const BATCH_KINDS: [&str; 3] = ["new-asset", "suggest", "suggest-backfill"];
pub const NOTIFY_DELAY_MS: i64 = 24 * 3600 * 1000;

impl Notifier {
    pub fn new(url: &str, token: &str) -> Notifier {
        Notifier { url: url.to_string(), token: token.to_string(), http: reqwest::Client::new() }
    }

    pub fn enabled(&self) -> bool {
        !self.url.is_empty() && !self.token.is_empty()
    }

    pub async fn send(&self, title: &str, message: &str, click: Option<&str>) -> Result<bool, String> {
        if !self.enabled() {
            return Ok(false);
        }
        let mut body = json!({ "title": title, "message": message, "priority": 5 });
        if let Some(c) = click {
            body["extras"] = json!({ "client::notification": { "click": { "url": c } } });
        }
        let response = self
            .http
            .post(format!("{}/message", self.url))
            .header("content-type", "application/json")
            .header("x-gotify-key", &self.token)
            .body(body.to_string())
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("fetch failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("Gotify answered {}", status.as_u16()));
        }
        log::info!("Notification sent: {message}");
        Ok(true)
    }
}
