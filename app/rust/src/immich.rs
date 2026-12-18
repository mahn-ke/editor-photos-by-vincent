//! Minimal Immich client (src/immich.js): every call except the OAuth handshake runs as the
//! signed-in user (session token) or with the background API key.

use serde_json::{json, Map, Value};
use std::time::Duration;

pub const MEDIA_SIZES: [&str; 2] = ["thumbnail", "preview"];
const TIMELINE_FILTERS: [(&str, &str); 2] = [("visibility", "timeline"), ("withStacked", "true")];

#[derive(Debug, Clone)]
pub enum ImmichError {
    /// The Immich session (or API key) is no longer valid
    Unauthorized(String),
    /// An answer with an error status (body not included: it can echo request details)
    Status { message: String, status: u16 },
    /// Network errors, timeouts, invalid JSON
    Other(String),
}

impl ImmichError {
    pub fn status(&self) -> Option<u16> {
        match self {
            ImmichError::Status { status, .. } => Some(*status),
            _ => None,
        }
    }
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, ImmichError::Unauthorized(_))
    }
    pub fn message(&self) -> String {
        match self {
            ImmichError::Unauthorized(m) | ImmichError::Other(m) => m.clone(),
            ImmichError::Status { message, .. } => message.clone(),
        }
    }
}

impl std::fmt::Display for ImmichError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

pub type Result<T> = std::result::Result<T, ImmichError>;

/// A session token, or `{ apiKey }` for background work
#[derive(Clone, Debug)]
pub enum Auth {
    Token(String),
    ApiKey(String),
}

impl From<&str> for Auth {
    fn from(t: &str) -> Auth {
        Auth::Token(t.to_string())
    }
}
impl From<&String> for Auth {
    fn from(t: &String) -> Auth {
        Auth::Token(t.clone())
    }
}
impl From<&Auth> for Auth {
    fn from(a: &Auth) -> Auth {
        a.clone()
    }
}

#[derive(Clone)]
pub struct Immich {
    base: String,
    http: reqwest::Client,
    timeout: Duration,
}

pub struct Upload<'a> {
    pub bytes: Vec<u8>,
    pub filename: &'a str,
    pub file_created_at: &'a str,
    pub file_modified_at: &'a str,
    pub metadata: Option<Value>,
    pub content_type: &'a str,
}

fn enc(s: &str) -> String {
    // encodeURIComponent
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `trimBucket`: keep only the columns the grid and viewer need
pub fn trim_bucket(raw: &Value) -> Value {
    let ids: Vec<Value> = raw.get("id").and_then(|v| v.as_array()).map(|a| a.iter().map(|v| Value::String(js_string(v))).collect()).unwrap_or_default();
    let column = |name: &str, fallback: Value| -> Vec<Value> {
        (0..ids.len()).map(|i| raw.get(name).and_then(|c| c.as_array()).and_then(|c| c.get(i)).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| fallback.clone())).collect()
    };
    let number = |v: &Value| ep_math::js::number(Some(v));
    let ratio: Vec<Value> = column("ratio", json!(1)).iter().map(|v| if number(v) > 0.0 { ep_math::js::num(number(v)) } else { json!(1) }).collect();
    let is_image: Vec<Value> = column("isImage", json!(true)).iter().map(|v| Value::Bool(truthy(v))).collect();
    let offsets: Vec<Value> = column("localOffsetHours", json!(0))
        .iter()
        .map(|v| {
            let n = number(v);
            if n == 0.0 || n.is_nan() {
                json!(0)
            } else {
                ep_math::js::num(n)
            }
        })
        .collect();
    let stack_count: Vec<Value> = (0..ids.len())
        .map(|i| {
            let stack = raw.get("stack").and_then(|c| c.as_array()).and_then(|c| c.get(i));
            match stack {
                Some(Value::Array(s)) => {
                    let n = s.get(1).map_or(f64::NAN, number);
                    if n == 0.0 || n.is_nan() {
                        json!(0)
                    } else {
                        ep_math::js::num(n)
                    }
                }
                _ => json!(0),
            }
        })
        .collect();
    json!({
        "id": ids.clone(),
        "ratio": ratio,
        "isImage": is_image,
        "fileCreatedAt": column("fileCreatedAt", Value::Null),
        "localOffsetHours": offsets,
        "duration": column("duration", Value::Null),
        "stackCount": stack_count,
    })
}

/// `String(value)` for JSON values
pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map(ep_math::js::number_to_string).unwrap_or_else(|| n.to_string()),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

impl Immich {
    pub fn new(base: &str) -> Immich {
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::limited(20)).build().expect("HTTP client");
        Immich { base: base.to_string(), http, timeout: Duration::from_secs(20) }
    }

    fn url(&self, path: &str, query: &[(&str, String)]) -> String {
        let mut url = url::Url::parse(&format!("{}{}", self.base, path)).unwrap_or_else(|_| url::Url::parse("http://invalid/").expect("static URL"));
        if !query.is_empty() {
            let mut q = url.query_pairs_mut();
            for (k, v) in query {
                q.append_pair(k, v);
            }
        }
        url.to_string()
    }

    #[allow(clippy::too_many_arguments)] // mirrors request(path, { method, token, body, query, headers, timeout })
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        auth: Option<&Auth>,
        body: Option<&Value>,
        query: &[(&str, String)],
        headers: &[(&str, Option<String>)],
        timeout: Duration,
    ) -> Result<reqwest::Response> {
        let mut req = self.http.request(method, self.url(path, query)).timeout(timeout).header("accept", "application/json");
        match auth {
            Some(Auth::Token(t)) => req = req.header("authorization", format!("Bearer {t}")),
            Some(Auth::ApiKey(k)) => req = req.header("x-api-key", k),
            None => {}
        }
        if let Some(b) = body {
            req = req.header("content-type", "application/json").body(serde_json::to_vec(b).unwrap_or_default());
        }
        for (k, v) in headers {
            if let Some(v) = v.as_ref().filter(|v| !v.is_empty()) {
                req = req.header(*k, v);
            }
        }
        let response = req.send().await.map_err(|e| ImmichError::Other(format!("fetch failed: {e}")))?;
        if response.status().as_u16() == 401 {
            return Err(match auth {
                Some(Auth::ApiKey(_)) => ImmichError::Unauthorized("The background API key is no longer valid".into()),
                _ if auth.is_some() => ImmichError::Unauthorized("The Immich session is no longer valid".into()),
                _ => ImmichError::Status { message: format!("Immich {path} answered 401"), status: 401 },
            });
        }
        Ok(response)
    }

    async fn json(&self, method: reqwest::Method, path: &str, auth: Option<&Auth>, body: Option<&Value>, query: &[(&str, String)], headers: &[(&str, Option<String>)]) -> Result<Value> {
        let name = method.as_str().to_string();
        let response = self.request(method, path, auth, body, query, headers, self.timeout).await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Err(ImmichError::Status { message: format!("Immich {name} {path} answered {status}"), status });
        }
        let bytes = response.bytes().await.map_err(|e| ImmichError::Other(e.to_string()))?;
        serde_json::from_slice(&bytes).map_err(|e| ImmichError::Other(format!("Invalid JSON from Immich: {e}")))
    }

    async fn plain(&self, method: reqwest::Method, path: &str, auth: &Auth, body: Option<&Value>) -> Result<u16> {
        let response = self.request(method, path, Some(auth), body, &[], &[], self.timeout).await?;
        Ok(response.status().as_u16())
    }

    pub async fn authorize(&self, redirect_uri: &str, state: &str, code_challenge: &str) -> Result<String> {
        let v = self.json(reqwest::Method::POST, "/api/oauth/authorize", None, Some(&json!({ "redirectUri": redirect_uri, "state": state, "codeChallenge": code_challenge })), &[], &[]).await?;
        match v.get("url").and_then(|u| u.as_str()) {
            Some(u) if u.len() >= 7 && (u[..7].eq_ignore_ascii_case("http://") || (u.len() >= 8 && u[..8].eq_ignore_ascii_case("https://"))) => Ok(u.to_string()),
            _ => Err(ImmichError::Status { message: "Immich returned no sign-in URL".into(), status: 502 }),
        }
    }

    /// `url` must be the absolute callback URL exactly as the identity provider returned it
    pub async fn callback(&self, url: &str, state: &str, code_verifier: &str, user_agent: Option<String>) -> Result<(String, String, String)> {
        let login = self
            .json(reqwest::Method::POST, "/api/oauth/callback", None, Some(&json!({ "url": url, "state": state, "codeVerifier": code_verifier })), &[], &[("user-agent", user_agent)])
            .await?;
        let token = login.get("accessToken").and_then(|t| t.as_str()).filter(|t| !t.is_empty());
        let Some(token) = token else { return Err(ImmichError::Status { message: "Immich returned no session".into(), status: 502 }) };
        let user_id = match login.get("userId") {
            None | Some(Value::Null) => String::new(),
            Some(v) => js_string(v),
        };
        let name = login.get("name").filter(|v| truthy(v)).or_else(|| login.get("userEmail").filter(|v| truthy(v))).map(js_string).unwrap_or_default();
        Ok((token.to_string(), user_id, name))
    }

    pub async fn logout(&self, token: &str) -> Result<()> {
        self.json(reqwest::Method::POST, "/api/auth/logout", Some(&Auth::from(token)), None, &[], &[]).await.map(|_| ())
    }

    pub async fn buckets(&self, token: &str) -> Result<Value> {
        let q: Vec<(&str, String)> = TIMELINE_FILTERS.iter().map(|(k, v)| (*k, v.to_string())).collect();
        let list = self.json(reqwest::Method::GET, "/api/timeline/buckets", Some(&Auth::from(token)), None, &q, &[]).await?;
        let Some(list) = list.as_array() else { return Err(ImmichError::Status { message: "Immich returned an invalid bucket list".into(), status: 502 }) };
        let out: Vec<Value> = list
            .iter()
            .filter_map(|b| {
                let tb = b.get("timeBucket").filter(|v| !v.is_null()).map(js_string).unwrap_or_default();
                let month: String = tb.chars().take(7).collect();
                let count = ep_math::js::number(b.get("count"));
                let count = if count.is_nan() { 0.0 } else { count };
                let ok = month.len() == 7 && month.as_bytes()[4] == b'-' && month.bytes().enumerate().all(|(i, c)| i == 4 || c.is_ascii_digit());
                (ok && count > 0.0).then(|| json!({ "month": month, "count": ep_math::js::num(count) }))
            })
            .collect();
        Ok(Value::Array(out))
    }

    pub async fn bucket(&self, token: &str, month: &str) -> Result<Value> {
        let mut q: Vec<(&str, String)> = TIMELINE_FILTERS.iter().map(|(k, v)| (*k, v.to_string())).collect();
        q.push(("timeBucket", format!("{month}-01T00:00:00.000Z")));
        let raw = self.json(reqwest::Method::GET, "/api/timeline/bucket", Some(&Auth::from(token)), None, &q, &[]).await?;
        Ok(trim_bucket(&raw))
    }

    /// Asset details without people/face data
    pub async fn asset(&self, auth: &Auth, id: &str) -> Result<Value> {
        let mut a = self.json(reqwest::Method::GET, &format!("/api/assets/{}", enc(id)), Some(auth), None, &[], &[]).await?;
        if let Some(o) = a.as_object_mut() {
            o.remove("people");
            o.remove("unassignedFaces");
        }
        Ok(a)
    }

    /// Metadata items as { key: value }
    pub async fn metadata(&self, auth: &Auth, id: &str) -> Result<Map<String, Value>> {
        let items = self.json(reqwest::Method::GET, &format!("/api/assets/{}/metadata", enc(id)), Some(auth), None, &[], &[]).await?;
        let mut out = Map::new();
        for item in items.as_array().into_iter().flatten() {
            let key = item.get("key").map(js_string).unwrap_or_else(|| "undefined".into());
            out.insert(key, item.get("value").cloned().unwrap_or(Value::Null));
        }
        Ok(out)
    }

    pub async fn set_metadata(&self, auth: &Auth, id: &str, key: &str, value: Value) -> Result<()> {
        self.json(reqwest::Method::PUT, &format!("/api/assets/{}/metadata", enc(id)), Some(auth), Some(&json!({ "items": [{ "key": key, "value": value }] })), &[], &[]).await.map(|_| ())
    }

    pub async fn delete_metadata(&self, auth: &Auth, id: &str, key: &str) -> Result<()> {
        let status = self.plain(reqwest::Method::DELETE, &format!("/api/assets/{}/metadata/{}", enc(id), enc(key)), auth, None).await?;
        if !(200..300).contains(&status) && status != 400 && status != 404 {
            return Err(ImmichError::Status { message: format!("Immich DELETE metadata answered {status}"), status });
        }
        Ok(())
    }

    pub async fn stack(&self, auth: &Auth, id: &str) -> Result<Value> {
        self.json(reqwest::Method::GET, &format!("/api/stacks/{}", enc(id)), Some(auth), None, &[], &[]).await
    }

    pub async fn create_stack(&self, auth: &Auth, asset_ids: &[String]) -> Result<Value> {
        self.json(reqwest::Method::POST, "/api/stacks", Some(auth), Some(&json!({ "assetIds": asset_ids })), &[], &[]).await
    }

    pub async fn set_stack_primary(&self, auth: &Auth, stack_id: &str, primary: &str) -> Result<Value> {
        self.json(reqwest::Method::PUT, &format!("/api/stacks/{}", enc(stack_id)), Some(auth), Some(&json!({ "primaryAssetId": primary })), &[], &[]).await
    }

    pub async fn delete_stack(&self, auth: &Auth, stack_id: &str) -> Result<()> {
        let status = self.plain(reqwest::Method::DELETE, &format!("/api/stacks/{}", enc(stack_id)), auth, None).await?;
        if !(200..300).contains(&status) && status != 404 {
            return Err(ImmichError::Status { message: format!("Immich DELETE stack answered {status}"), status });
        }
        Ok(())
    }

    pub async fn remove_from_stack(&self, auth: &Auth, stack_id: &str, asset_id: &str) -> Result<()> {
        let status = self.plain(reqwest::Method::DELETE, &format!("/api/stacks/{}/assets/{}", enc(stack_id), enc(asset_id)), auth, None).await?;
        if !(200..300).contains(&status) && status != 404 {
            return Err(ImmichError::Status { message: format!("Immich remove from stack answered {status}"), status });
        }
        Ok(())
    }

    /// The original file's bytes (JPEG, HEIC, DNG, …)
    pub async fn original(&self, auth: &Auth, id: &str) -> Result<Vec<u8>> {
        let response = self.request(reqwest::Method::GET, &format!("/api/assets/{}/original", enc(id)), Some(auth), None, &[], &[("accept", Some("*/*".into()))], self.timeout).await?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Err(ImmichError::Status { message: format!("Immich original answered {status}"), status });
        }
        response.bytes().await.map(|b| b.to_vec()).map_err(|e| ImmichError::Other(e.to_string()))
    }

    pub async fn upload(&self, auth: &Auth, u: Upload<'_>) -> Result<Value> {
        // filename must precede the file part so Immich checks the right extension
        let mut form = reqwest::multipart::Form::new().text("filename", u.filename.to_string()).text("fileCreatedAt", u.file_created_at.to_string()).text("fileModifiedAt", u.file_modified_at.to_string());
        if let Some(m) = &u.metadata {
            form = form.text("metadata", serde_json::to_string(m).unwrap_or_default());
        }
        let part = reqwest::multipart::Part::bytes(u.bytes).file_name(u.filename.to_string()).mime_str(u.content_type).map_err(|e| ImmichError::Other(e.to_string()))?;
        form = form.part("assetData", part);
        let mut req = self.http.post(self.url("/api/assets", &[])).timeout(self.timeout.max(Duration::from_secs(300))).header("accept", "application/json").multipart(form);
        match auth {
            Auth::Token(t) => req = req.header("authorization", format!("Bearer {t}")),
            Auth::ApiKey(k) => req = req.header("x-api-key", k),
        }
        let response = req.send().await.map_err(|e| ImmichError::Other(format!("fetch failed: {e}")))?;
        let status = response.status().as_u16();
        if status == 401 {
            return Err(ImmichError::Unauthorized(match auth {
                Auth::ApiKey(_) => "The background API key is no longer valid".into(),
                Auth::Token(_) => "The Immich session is no longer valid".into(),
            }));
        }
        if !response.status().is_success() {
            return Err(ImmichError::Status { message: format!("Immich upload answered {status}"), status });
        }
        let bytes = response.bytes().await.map_err(|e| ImmichError::Other(e.to_string()))?;
        serde_json::from_slice(&bytes).map_err(|e| ImmichError::Other(e.to_string()))
    }

    pub async fn update_asset(&self, auth: &Auth, id: &str, fields: Value) -> Result<Value> {
        self.json(reqwest::Method::PUT, &format!("/api/assets/{}", enc(id)), Some(auth), Some(&fields), &[], &[]).await
    }

    pub async fn copy_asset(&self, auth: &Auth, body: Value) -> Result<()> {
        let status = self.plain(reqwest::Method::PUT, "/api/assets/copy", auth, Some(&body)).await?;
        if !(200..300).contains(&status) {
            return Err(ImmichError::Status { message: format!("Immich copy answered {status}"), status });
        }
        Ok(())
    }

    /// Moves assets to Immich's trash (recoverable); never force-deletes
    pub async fn trash(&self, auth: &Auth, ids: &[String]) -> Result<()> {
        let status = self.plain(reqwest::Method::DELETE, "/api/assets", auth, Some(&json!({ "ids": ids, "force": false }))).await?;
        if !(200..300).contains(&status) {
            return Err(ImmichError::Status { message: format!("Immich delete answered {status}"), status });
        }
        Ok(())
    }

    /// Flat metadata search: (items, nextPage)
    pub async fn search_metadata(&self, auth: &Auth, body: Value) -> Result<(Vec<Value>, Option<Value>)> {
        let result = self.json(reqwest::Method::POST, "/api/search/metadata", Some(auth), Some(&body), &[], &[]).await?;
        let items = result.get("assets").and_then(|a| a.get("items")).and_then(|i| i.as_array()).cloned().unwrap_or_default();
        let next = result.get("assets").and_then(|a| a.get("nextPage")).filter(|v| !v.is_null()).cloned();
        Ok((items, next))
    }

    pub async fn me(&self, auth: &Auth) -> Result<Value> {
        self.json(reqwest::Method::GET, "/api/users/me", Some(auth), None, &[], &[]).await
    }

    pub async fn create_api_key(&self, token: &str, name: &str, permissions: &[&str]) -> Result<(Option<String>, Option<String>)> {
        let created = self.json(reqwest::Method::POST, "/api/api-keys", Some(&Auth::from(token)), Some(&json!({ "name": name, "permissions": permissions })), &[], &[]).await?;
        let id = created.get("id").filter(|v| !v.is_null()).or_else(|| created.get("apiKey").and_then(|k| k.get("id")).filter(|v| !v.is_null())).map(js_string);
        let secret = created.get("secret").and_then(|s| s.as_str()).map(String::from);
        Ok((id, secret))
    }

    pub async fn list_api_keys(&self, token: &str) -> Result<Value> {
        self.json(reqwest::Method::GET, "/api/api-keys", Some(&Auth::from(token)), None, &[], &[]).await
    }

    pub async fn delete_api_key(&self, token: &str, id: &str) -> Result<()> {
        self.plain(reqwest::Method::DELETE, &format!("/api/api-keys/{}", enc(id)), &Auth::from(token), None).await.map(|_| ())
    }

    pub async fn create_workflow(&self, token: &str, workflow: Value) -> Result<Value> {
        self.json(reqwest::Method::POST, "/api/workflows", Some(&Auth::from(token)), Some(&workflow), &[], &[]).await
    }

    pub async fn delete_workflow(&self, token: &str, id: &str) -> Result<()> {
        self.plain(reqwest::Method::DELETE, &format!("/api/workflows/{}", enc(id)), &Auth::from(token), None).await.map(|_| ())
    }

    /// The raw response, for streaming; follows Immich's redirects
    pub async fn media(&self, auth: &Auth, id: &str, size: &str, if_none_match: Option<String>, if_modified_since: Option<String>) -> Result<reqwest::Response> {
        self.request(
            reqwest::Method::GET,
            &format!("/api/assets/{}/thumbnail", enc(id)),
            Some(auth),
            None,
            &[("size", size.to_string()), ("edited", "true".into())],
            &[("accept", Some("image/*".into())), ("if-none-match", if_none_match), ("if-modified-since", if_modified_since)],
            self.timeout,
        )
        .await
    }

    /// `media(…, 'preview')` read whole; errors on a non-2xx answer like the JS callers do
    pub async fn preview_bytes(&self, auth: &Auth, id: &str) -> std::result::Result<Vec<u8>, String> {
        let response = self.media(auth, id, "preview", None, None).await.map_err(|e| e.message())?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Err(format!("preview {status}"));
        }
        response.bytes().await.map(|b| b.to_vec()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_buckets_to_the_grid_columns() {
        let raw = json!({ "id": ["a", "b"], "ratio": [1.5, -1], "isImage": [true, 0], "fileCreatedAt": ["2026-01-01T00:00:00", null], "localOffsetHours": ["2", null], "duration": [null, "0:00:05"], "stack": [null, ["s", "3"]], "city": ["X", "Y"], "latitude": [1, 2], "ownerId": ["o", "o"] });
        let t = trim_bucket(&raw);
        assert_eq!(serde_json::to_string(&t).unwrap(), r#"{"id":["a","b"],"ratio":[1.5,1],"isImage":[true,false],"fileCreatedAt":["2026-01-01T00:00:00",null],"localOffsetHours":[2,0],"duration":[null,"0:00:05"],"stackCount":[0,3]}"#);
    }
}
