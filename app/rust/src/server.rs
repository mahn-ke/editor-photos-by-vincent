//! The HTTP server (src/server.js). Routes, middleware order and response details follow the
//! Express app: case-insensitive paths with an optional trailing slash, weak ETags on sent
//! bodies, the same cookies, headers, status codes and JSON shapes.

use crate::background::Background;
use crate::edits::{Editor, SaveRequest};
use crate::error::{AppError, AppResult};
use crate::immich::{js_string, truthy, Auth, Immich, MEDIA_SIZES};
use crate::mask_store::MaskStore;
use crate::raw_service::RawService;
use crate::sessions::{LoginState, Session, Store, SESSION_IDLE_MS};
use crate::suggest::Suggester;
use crate::views::{self, Action};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rand::RngCore;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use subtle::ConstantTimeEq;

const SESSION_COOKIE: &str = "ep_session";
const LOGIN_COOKIE: &str = "ep_login";
const LOGIN_COOKIE_MAX_AGE_S: i64 = 10 * 60;
const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

pub struct App {
    pub config: crate::config::Config,
    pub store: Store,
    pub immich: Immich,
    pub editor: Arc<Editor>,
    pub background: Arc<Background>,
    pub suggester: Arc<Suggester>,
    pub mask_store: Arc<MaskStore>,
    pub raw_service: Option<Arc<RawService>>,
    pub public_dir: PathBuf,
    mobile_tokens: Mutex<VecDeque<(String, String, i64)>>,
    enrolling: Mutex<HashMap<String, i64>>,
    preparing: Mutex<HashMap<String, Arc<Mutex<Value>>>>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: crate::config::Config,
        store: Store,
        immich: Immich,
        editor: Arc<Editor>,
        background: Arc<Background>,
        suggester: Arc<Suggester>,
        mask_store: Arc<MaskStore>,
        raw_service: Option<Arc<RawService>>,
        public_dir: PathBuf,
    ) -> App {
        App {
            config,
            store,
            immich,
            editor,
            background,
            suggester,
            mask_store,
            raw_service,
            public_dir,
            mobile_tokens: Mutex::new(VecDeque::new()),
            enrolling: Mutex::new(HashMap::new()),
            preparing: Mutex::new(HashMap::new()),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_uuid(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == 36 && b.iter().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { *c == b'-' } else { c.is_ascii_hexdigit() })
}
fn is_month(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == 7 && b[..4].iter().all(u8::is_ascii_digit) && b[4] == b'-' && ((b[5] == b'0' && (b'1'..=b'9').contains(&b[6])) || (b[5] == b'1' && (b'0'..=b'2').contains(&b[6])))
}

pub fn safe_return_path(value: Option<&str>) -> String {
    match value {
        Some(v) if v.starts_with('/') && !v.starts_with("//") && !v.contains('\\') => v.to_string(),
        _ => "/".into(),
    }
}

/// decodeURIComponent (errors on malformed sequences, like Express param decoding)
fn decode_component(s: &str) -> Result<String, AppError> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3).ok_or_else(|| AppError::new(400, format!("Failed to decode param '{s}'")))?;
            let v = u8::from_str_radix(hex, 16).map_err(|_| AppError::new(400, format!("Failed to decode param '{s}'")))?;
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| AppError::new(400, format!("Failed to decode param '{s}'")))
}

/// `parseCookies`: later duplicates win; values that are not URI-encoded are skipped
fn parse_cookies(header: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for part in header.split(';') {
        let Some(i) = part.find('=').filter(|i| *i > 0) else { continue };
        if let Ok(v) = decode_component(part[i + 1..].trim()) {
            out.insert(part[..i].trim().to_string(), v);
        }
    }
    out
}

/// node:querystring as Express' simple query parser: repeated keys become arrays (not strings)
struct Query(Vec<(String, String)>);
impl Query {
    fn parse(raw: Option<&str>) -> Query {
        Query(raw.map(|q| url::form_urlencoded::parse(q.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect()).unwrap_or_default())
    }
    /// The value when it is a string (exactly one occurrence)
    fn string(&self, key: &str) -> Option<&str> {
        let mut it = self.0.iter().filter(|(k, _)| k == key);
        let first = it.next()?;
        if it.next().is_some() {
            return None;
        }
        Some(first.1.as_str())
    }
}

// ---- Responses (Express' res.send / res.json / res.redirect) ----------------------------

struct Ctx {
    method: Method,
    path: String,
    query: Option<String>,
    headers: HeaderMap,
    cookies: HashMap<String, String>,
    session: Option<Session>,
    set_cookies: Vec<String>,
}

impl Ctx {
    fn header(&self, name: &str) -> Option<String> {
        self.headers.get(name).and_then(|v| v.to_str().ok()).map(String::from)
    }
}

fn weak_etag(body: &[u8]) -> String {
    let hash = STANDARD.encode(Sha1::digest(body));
    format!("W/\"{:x}-{}\"", body.len(), &hash[..27])
}

/// `fresh(req, res)` for If-None-Match / If-Modified-Since
fn fresh(req: &HeaderMap, etag: Option<&str>, last_modified: Option<&str>) -> bool {
    let inm = req.get("if-none-match").and_then(|v| v.to_str().ok());
    let ims = req.get("if-modified-since").and_then(|v| v.to_str().ok());
    if inm.is_none() && ims.is_none() {
        return false;
    }
    if req.get("cache-control").and_then(|v| v.to_str().ok()).is_some_and(|c| c.contains("no-cache")) {
        return false;
    }
    if let Some(inm) = inm.filter(|v| *v != "*") {
        let Some(etag) = etag else { return false };
        let strip = |t: &str| t.trim().trim_start_matches("W/").to_string();
        if !inm.split(',').any(|m| strip(m) == strip(etag)) {
            return false;
        }
    }
    if let Some(ims) = ims {
        let Some(lm) = last_modified else { return false };
        match (httpdate::parse_http_date(lm), httpdate::parse_http_date(ims)) {
            (Ok(l), Ok(i)) if l <= i => {}
            _ => return false,
        }
    }
    true
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Body,
    /// Bytes for ETag / freshness (res.send); None for streams and files with their own headers
    sent: Option<Vec<u8>>,
}

impl Reply {
    fn send(status: u16, content_type: &str, body: Vec<u8>) -> Reply {
        Reply { status, headers: vec![("Content-Type".into(), content_type.into())], body: Body::empty(), sent: Some(body) }
    }
    fn json(status: u16, v: &Value) -> Reply {
        Reply::send(status, "application/json; charset=utf-8", v.to_string().into_bytes())
    }
    fn error(status: u16, code: &str) -> Reply {
        Reply::json(status, &json!({ "error": code }))
    }
    fn html(status: u16, page: String) -> Reply {
        Reply::send(status, "text/html; charset=utf-8", page.into_bytes())
    }
    fn text(status: u16, text: &str) -> Reply {
        Reply::send(status, "text/plain; charset=utf-8", text.as_bytes().to_vec())
    }
    fn bytes(content_type: &str, cache: &str, body: Vec<u8>) -> Reply {
        let mut r = Reply::send(200, content_type, body);
        r.headers.push(("Cache-Control".into(), cache.into()));
        r
    }
    fn header(mut self, name: &str, value: &str) -> Reply {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.headers.push((name.into(), value.into()));
        self
    }
    fn redirect(ctx: &Ctx, status: u16, location: &str) -> Reply {
        let phrase = if status == 303 { "See Other" } else if status == 301 { "Moved Permanently" } else { "Found" };
        let wants_html = ctx.header("accept").is_some_and(|a| {
            let a = a.to_ascii_lowercase();
            let html = a.find("text/html");
            let text = a.find("text/plain");
            html.is_some() && text.is_none_or(|t| html.unwrap_or(usize::MAX) < t)
        });
        let encoded = encode_url(location);
        let mut r = if wants_html {
            let esc = location.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;");
            Reply::html(status, format!("<!DOCTYPE html><head><title>{phrase}</title></head><body><p>{phrase}. Redirecting to {esc}</p></body>"))
        } else {
            Reply::text(status, &format!("{phrase}. Redirecting to {location}"))
        };
        r.headers.insert(0, ("Vary".into(), "Accept".into()));
        r.headers.insert(0, ("Location".into(), encoded));
        // res.redirect ends the response directly: no ETag, no freshness check
        if let Some(bytes) = r.sent.take() {
            r.headers.push(("Content-Length".into(), bytes.len().to_string()));
            r.body = Body::from(bytes);
        }
        r
    }
    fn page(status: u16, html: String) -> Reply {
        Reply::html(status, html)
    }
}

/// encodeurl: percent-encode what is not allowed in a URL, keep existing escapes
fn encode_url(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let keep = c.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?#[]".contains(&c);
        if c == b'%' && b.get(i + 1).is_some_and(u8::is_ascii_hexdigit) && b.get(i + 2).is_some_and(u8::is_ascii_hexdigit) {
            out.push('%');
        } else if keep {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
        i += 1;
    }
    out
}

fn cookie(name: &str, value: &str, path: &str, max_age_s: Option<i64>, secure: bool) -> String {
    let mut c = format!("{name}={value}");
    match max_age_s {
        Some(age) => {
            c.push_str(&format!("; Max-Age={age}; Path={path}"));
            let expires = std::time::SystemTime::now() + std::time::Duration::from_secs(age.max(0) as u64);
            c.push_str(&format!("; Expires={}", httpdate::fmt_http_date(expires)));
        }
        None => c.push_str(&format!("; Path={path}; Expires=Thu, 01 Jan 1970 00:00:00 GMT")),
    }
    c.push_str("; HttpOnly");
    if secure {
        c.push_str("; Secure");
    }
    c.push_str("; SameSite=Lax");
    c
}

// ---- Routing ----------------------------------------------------------------------------

/// Matches `pattern` ("/api/edit/:id") case-insensitively; params are raw (still encoded)
fn route<'a>(segs: &[&'a str], pattern: &str) -> Option<Vec<&'a str>> {
    let pat: Vec<&str> = pattern.trim_start_matches('/').split('/').collect();
    if pat.len() != segs.len() {
        return None;
    }
    let mut params = Vec::new();
    for (p, s) in pat.iter().zip(segs) {
        if p.starts_with(':') {
            if s.is_empty() {
                return None;
            }
            params.push(*s);
        } else if !p.eq_ignore_ascii_case(s) {
            return None;
        }
    }
    Some(params)
}

/// The handler outcome: a reply, an error for the error handler, or "not mine" (next())
enum Flow {
    Reply(Reply),
    Next,
}

pub async fn handle(app: Arc<App>, req: Request<Body>) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let query = parts.uri.query().map(String::from);
    let is_head = parts.method == Method::HEAD;
    let mut reply = match dispatch(&app, parts.method.clone(), &path, query.as_deref(), parts.headers.clone(), body).await {
        Ok(r) => r,
        Err(failed) => error_reply(&failed.0, &failed.1),
    };
    // Security headers on everything (serve-static's directory redirect sets its own CSP)
    reply.headers.insert(0, ("Referrer-Policy".into(), "same-origin".into()));
    reply.headers.insert(0, ("X-Content-Type-Options".into(), "nosniff".into()));
    if !reply.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("content-security-policy")) {
        reply.headers.insert(0, ("Content-Security-Policy".into(), CSP.into()));
    }
    finish(reply, &parts.headers, is_head)
}

fn finish(mut reply: Reply, req_headers: &HeaderMap, is_head: bool) -> Response<Body> {
    let mut status = reply.status;
    let mut body = reply.body;
    if let Some(bytes) = reply.sent.take() {
        let etag = weak_etag(&bytes);
        let has_etag = reply.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("etag"));
        if !has_etag {
            reply.headers.push(("ETag".into(), etag.clone()));
        }
        let own_etag = reply.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("etag")).map(|(_, v)| v.clone());
        let lm = reply.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("last-modified")).map(|(_, v)| v.clone());
        if ((200..300).contains(&status) || status == 304) && fresh(req_headers, own_etag.as_deref(), lm.as_deref()) {
            status = 304;
            reply.headers.retain(|(n, _)| !["content-type", "content-length", "transfer-encoding"].contains(&n.to_ascii_lowercase().as_str()));
            body = Body::empty();
        } else {
            reply.headers.push(("Content-Length".into(), bytes.len().to_string()));
            body = if is_head { Body::empty() } else { Body::from(bytes) };
        }
    } else if is_head {
        body = Body::empty();
    }
    let mut res = Response::new(body);
    *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (n, v) in reply.headers {
        if let (Ok(name), Ok(value)) = (axum::http::HeaderName::from_bytes(n.as_bytes()), HeaderValue::from_str(&v)) {
            res.headers_mut().append(name, value);
        }
    }
    res
}

/// The final error handler of server.js
fn error_reply(ctx: &Ctx, e: &AppError) -> Reply {
    log::error!("{} {} failed: {}", ctx.method, ctx.path, e.message);
    let mut r = if ctx.path.starts_with("/api/") || ctx.path.starts_with("/media/") {
        Reply::error(502, "upstream_error")
    } else {
        let href = if ctx.path.starts_with("/auth/") { "/auth/login" } else { "/" };
        Reply::page(502, views::message_page("Photos are unavailable", "Immich could not be reached. Try again in a moment.", Some(Action { href, label: "Try again" })))
    };
    apply_ctx(ctx, &mut r);
    r
}

/// Headers the middleware set before the handler ran (cookies, Cache-Control)
fn apply_ctx(ctx: &Ctx, r: &mut Reply) {
    if !ctx.path.starts_with("/media/") && !r.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("cache-control")) {
        r.headers.insert(0, ("Cache-Control".into(), "private, no-store".into()));
    }
    for c in &ctx.set_cookies {
        r.headers.push(("Set-Cookie".into(), c.clone()));
    }
}

/// express.json({ limit }): only for JSON content types; strict (object/array); errors → handler
async fn json_body(ctx: &Ctx, body: Body, limit: usize) -> Result<Option<Value>, AppError> {
    let ct = ctx.header("content-type").unwrap_or_default().to_ascii_lowercase();
    let essence = ct.split(';').next().unwrap_or("").trim().to_string();
    if essence != "application/json" {
        return Ok(None);
    }
    if let Some(charset) = ct.split(';').skip(1).find_map(|p| p.trim().strip_prefix("charset=").map(|c| c.trim_matches('"').to_string())) {
        if !charset.starts_with("utf-") {
            return Err(AppError::new(415, format!("unsupported charset \"{}\"", charset.to_uppercase())));
        }
    }
    let bytes = axum::body::to_bytes(body, limit).await.map_err(|_| AppError::new(413, "request entity too large"))?;
    if bytes.is_empty() {
        return Ok(Some(json!({})));
    }
    let text = String::from_utf8_lossy(&bytes);
    let first = text.trim_start_matches([' ', '\t', '\n', '\r']).chars().next();
    if first != Some('{') && first != Some('[') {
        return Err(AppError::new(400, "Unexpected token"));
    }
    serde_json::from_str(&text).map(Some).map_err(|e| AppError::new(400, e.to_string()))
}

type Out = Result<Reply, Box<(Ctx, AppError)>>;

async fn dispatch(app: &Arc<App>, method: Method, path: &str, query: Option<&str>, headers: HeaderMap, body: Body) -> Out {
    let is_get = method == Method::GET || method == Method::HEAD;
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let segs: Vec<&str> = trimmed.split('/').collect();
    let mut ctx = Ctx { method: method.clone(), path: path.to_string(), query: query.map(String::from), headers, cookies: HashMap::new(), session: None, set_cookies: Vec::new() };

    if is_get && route(&segs, "/healthz").is_some() {
        return Ok(Reply::text(200, "ok"));
    }
    if is_get && segs.first().is_some_and(|s| s.eq_ignore_ascii_case("static")) {
        if let Some(r) = serve_static(app, &ctx, path) {
            return Ok(r);
        }
    }

    ctx.cookies = parse_cookies(&ctx.header("cookie").unwrap_or_default());
    ctx.session = app.store.get_session(ctx.cookies.get(SESSION_COOKIE).map(String::as_str));
    if let Some(s) = ctx.session.clone() {
        enroll_existing(app, &s);
    }
    let q = Query::parse(query);
    let result = routes(app, &mut ctx, &method, &segs, &q, body).await;
    match result {
        Ok(Flow::Reply(mut r)) => {
            apply_ctx(&ctx, &mut r);
            Ok(r)
        }
        Ok(Flow::Next) => {
            let mut r = if path.starts_with("/api/") || path.starts_with("/media/") {
                Reply::error(404, "not_found")
            } else {
                Reply::page(404, views::message_page("Not found", "This page does not exist.", Some(Action { href: "/", label: "Back to photos" })))
            };
            apply_ctx(&ctx, &mut r);
            Ok(r)
        }
        Err(e) => Err(Box::new((ctx, e))),
    }
}

/// Sessions from before background work existed get it set up on their first request
fn enroll_existing(app: &Arc<App>, session: &Session) {
    if app.background.knows(&session.user_id) {
        return;
    }
    let now = crate::db::now_ms();
    {
        let mut enrolling = lock(&app.enrolling);
        if enrolling.get(&session.user_id).is_some_and(|last| now - last < 10 * 60 * 1000) {
            return;
        }
        enrolling.insert(session.user_id.clone(), now);
    }
    let (app, s) = (app.clone(), session.clone());
    tokio::spawn(async move {
        match app.background.ensure_user(&s.token, &s.user_id).await {
            Ok(()) => {
                lock(&app.enrolling).remove(&s.user_id);
            }
            Err(e) => log::warn!("Background setup for existing session failed: {}", e.message),
        }
    });
}

fn mime_of(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("html") => "text/html; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/vnd.microsoft.icon",
        Some("txt") => "text/plain; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("map") => "application/json; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// express.static(public, { maxAge: 0 }): ETag W/"size-mtime", Last-Modified, 304s, dir redirect
fn serve_static(app: &App, ctx: &Ctx, path: &str) -> Option<Reply> {
    let rest = &path["/static".len()..];
    let decoded = decode_component(rest).ok()?;
    if decoded.split('/').any(|p| p == ".." || p.starts_with('.')) {
        return None;
    }
    let file = app.public_dir.join(decoded.trim_start_matches('/'));
    let meta = std::fs::metadata(&file).ok()?;
    if meta.is_dir() {
        if decoded.ends_with('/') || decoded.is_empty() {
            return None;
        }
        let location = format!("{path}/");
        let body = format!("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Redirecting</title>\n</head>\n<body>\n<pre>Redirecting to {}</pre>\n</body>\n</html>\n", location);
        let mut r = Reply::send(301, "text/html; charset=UTF-8", Vec::new());
        r.sent = None;
        r.headers.insert(0, ("Content-Security-Policy".into(), "default-src 'none'".into()));
        r.headers.push(("Content-Length".into(), body.len().to_string()));
        r.headers.push(("Location".into(), encode_url(&location)));
        r.body = Body::from(body);
        return Some(r);
    }
    let mtime = meta.modified().ok()?;
    let ms = mtime.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let etag = format!("W/\"{:x}-{:x}\"", meta.len(), ms);
    let last_modified = httpdate::fmt_http_date(mtime);
    let mut headers = vec![
        ("Accept-Ranges".to_string(), "bytes".to_string()),
        ("Cache-Control".into(), "public, max-age=0".into()),
        ("Last-Modified".into(), last_modified.clone()),
        ("ETag".into(), etag.clone()),
    ];
    if fresh(&ctx.headers, Some(&etag), Some(&last_modified)) {
        return Some(Reply { status: 304, headers, body: Body::empty(), sent: None });
    }
    let bytes = std::fs::read(&file).ok()?;
    headers.push(("Content-Type".into(), mime_of(&file).into()));
    // A single byte range (send's Range support; If-Range is not checked)
    if let Some((start, end)) = ctx.header("range").and_then(|r| byte_range(&r, bytes.len())) {
        headers.push(("Content-Range".into(), format!("bytes {start}-{end}/{}", bytes.len())));
        headers.push(("Content-Length".into(), (end - start + 1).to_string()));
        return Some(Reply { status: 206, headers, body: Body::from(bytes[start..=end].to_vec()), sent: None });
    }
    headers.push(("Content-Length".into(), bytes.len().to_string()));
    Some(Reply { status: 200, headers, body: Body::from(bytes), sent: None })
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n` for one range inside the file
fn byte_range(header: &str, len: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || len == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: usize = n.parse().ok()?;
            (len.saturating_sub(n), len - 1)
        }
        (a, "") => (a.parse().ok()?, len - 1),
        (a, b) => (a.parse().ok()?, b.parse::<usize>().ok()?.min(len - 1)),
    };
    (start <= end && start < len).then_some((start, end))
}

fn page(status: u16, html: String) -> Flow {
    Flow::Reply(Reply::page(status, html))
}
fn json_flow(status: u16, v: Value) -> Flow {
    Flow::Reply(Reply::json(status, &v))
}

/// asUser: an Immich 401 ends the session (the Immich session ended elsewhere)
fn as_user(ctx: &mut Ctx, app: &App, r: AppResult<Flow>, secure: bool) -> AppResult<Flow> {
    match r {
        Err(e) if e.unauthorized => {
            app.store.delete_session(ctx.cookies.get(SESSION_COOKIE).map(String::as_str));
            ctx.set_cookies.push(cookie(SESSION_COOKIE, "", "/", None, secure));
            Ok(json_flow(401, json!({ "error": "signed_out" })))
        }
        other => other,
    }
}

/// editorRoute: client errors (status < 500) are answered with their message
fn editor_route(ctx: &mut Ctx, app: &App, r: AppResult<Flow>, secure: bool) -> AppResult<Flow> {
    let r = match r {
        Err(e) if !e.unauthorized && e.client_status().is_some() => Ok(json_flow(e.client_status().unwrap_or(500), json!({ "error": e.message }))),
        other => other,
    };
    as_user(ctx, app, r, secure)
}

fn param(p: &str) -> AppResult<String> {
    decode_component(p)
}

#[allow(clippy::too_many_lines)]
async fn routes(app: &Arc<App>, ctx: &mut Ctx, method: &Method, segs: &[&str], q: &Query, body: Body) -> AppResult<Flow> {
    let get = *method == Method::GET || *method == Method::HEAD;
    let post = *method == Method::POST;
    let secure = app.config.base_url.starts_with("https://");
    let base = app.config.base_url.clone();

    // Immich's workflow webhook (server-to-server): only the per-user secret
    if post {
        if let Some(p) = route(segs, "/hooks/immich/:userId") {
            let user_id = param(p[0])?;
            let payload = json_body(ctx, body, 1024 * 1024).await?;
            if !app.background.verify_webhook(&user_id, ctx.header("x-editor-photos-secret").as_deref()) {
                return Ok(json_flow(403, json!({ "error": "forbidden" })));
            }
            app.background.on_webhook(&user_id, payload.as_ref().unwrap_or(&Value::Null));
            return Ok(json_flow(202, json!({ "ok": true })));
        }
    }

    // ---- Mobile API: authenticated with the app's own Immich token ----
    if get && route(segs, "/api/mobile/info").is_some() {
        return Ok(json_flow(200, json!({ "service": "editor-photos", "apiVersion": 1, "features": ["suggestions", "masks", "feedback"] })));
    }
    let mobile_routes = [(get, "/api/mobile/suggestions"), (get, "/api/mobile/suggestions/:id/:which"), (post, "/api/mobile/suggestions/:id/feedback"), (get, "/api/mobile/assets/:id/masks"), (get, "/api/mobile/assets/:id/masks/:kind")];
    if let Some((pattern, params)) = mobile_routes.iter().find_map(|(ok, p)| if *ok { route(segs, p).map(|m| (*p, m)) } else { None }) {
        let feedback_body = if pattern.ends_with("feedback") { json_body(ctx, body, 256 * 1024).await? } else { None };
        let (token, user_id) = match mobile_auth(app, ctx).await {
            Ok(v) => v,
            Err(flow) => return Ok(flow),
        };
        let private = |r: Reply| Flow::Reply(r.header("Cache-Control", "private, no-store"));
        return Ok(match pattern {
            "/api/mobile/suggestions" => private(Reply::json(200, &app.suggester.greeting(&user_id))),
            "/api/mobile/suggestions/:id/:which" => {
                let (id, which) = (param(params[0])?, param(params[1])?);
                if which != "before" && which != "after" {
                    return Ok(private(Reply::error(404, "not_found")));
                }
                match app.suggester.preview(&user_id, &id, &which) {
                    Some(bytes) => Flow::Reply(Reply::bytes("image/jpeg", "private, max-age=86400", bytes)),
                    None => private(Reply::error(404, "not_found")),
                }
            }
            "/api/mobile/suggestions/:id/feedback" => {
                let id = param(params[0])?;
                let body = feedback_body.unwrap_or(Value::Null);
                let action = body.get("action").and_then(|a| a.as_str()).unwrap_or("");
                let Some(row) = app.suggester.get(&user_id, &id) else { return Ok(private(Reply::error(404, "not_found"))) };
                match action {
                    "dismissed" => {
                        app.suggester.dismiss(&user_id, &row.id);
                    }
                    "applied" | "tweaked" => {
                        let recipe = if action == "tweaked" && body.get("recipe").is_some_and(truthy) { body["recipe"].clone() } else { row.recipe() };
                        app.suggester.accepted(&user_id, &row.id, &recipe).map_err(AppError::other)?;
                    }
                    _ => return Ok(private(Reply::error(400, "invalid_action"))),
                }
                private(Reply::json(200, &json!({ "ok": true })))
            }
            "/api/mobile/assets/:id/masks" => {
                let id = param(params[0])?;
                if !is_uuid(&id) {
                    return Ok(private(Reply::error(400, "invalid_asset")));
                }
                private(Reply::json(200, &app.mask_store.info(&Auth::from(&token), &id).await?))
            }
            _ => {
                let (id, kind) = (param(params[0])?, param(params[1])?);
                if !is_uuid(&id) {
                    return Ok(private(Reply::error(400, "invalid_asset")));
                }
                if app.immich.asset(&Auth::from(&token), &id).await.is_err() {
                    return Ok(private(Reply::error(404, "not_found")));
                }
                match app.mask_store.png(&id, kind.strip_suffix(".png").unwrap_or(&kind)) {
                    Some(bytes) => Flow::Reply(Reply::bytes("image/png", "private, max-age=86400", bytes)),
                    None => private(Reply::error(404, "not_found")),
                }
            }
        });
    }

    // State-changing requests must come from our own pages
    if !(get || *method == Method::OPTIONS) && ctx.header("origin").as_deref() != Some(base.as_str()) {
        return Ok(Flow::Reply(Reply::text(403, "Cross-origin request refused")));
    }

    let signed_out = || Ok(json_flow(401, json!({ "error": "signed_out" })));
    let back = || Some(Action { href: "/", label: "Back to photos" });

    if get && route(segs, "/").is_some() {
        let Some(s) = &ctx.session else { return Ok(Flow::Reply(Reply::redirect(ctx, 302, "/auth/login"))) };
        return Ok(page(200, views::app_page(&s.name)));
    }
    if get && route(segs, "/signed-out").is_some() {
        if ctx.session.is_some() {
            return Ok(Flow::Reply(Reply::redirect(ctx, 302, "/")));
        }
        return Ok(page(200, views::message_page("Signed out", "You are signed out of Photos.", Some(Action { href: "/auth/login", label: "Sign in again" }))));
    }
    if get && route(segs, "/auth/login").is_some() {
        let mut b = [0u8; 24];
        rand::rng().fill_bytes(&mut b);
        let state = URL_SAFE_NO_PAD.encode(b);
        let mut v = [0u8; 32];
        rand::rng().fill_bytes(&mut v);
        let verifier = URL_SAFE_NO_PAD.encode(v);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let url = app.immich.authorize(&format!("{base}/auth/callback"), &state, &challenge).await?;
        app.store.save_login_state(&state, LoginState { verifier, return_to: safe_return_path(q.string("return")) });
        ctx.set_cookies.push(cookie(LOGIN_COOKIE, &state, "/auth", Some(LOGIN_COOKIE_MAX_AGE_S), secure));
        return Ok(Flow::Reply(Reply::redirect(ctx, 302, &url)));
    }
    if get && route(segs, "/auth/callback").is_some() {
        let expected = ctx.cookies.get(LOGIN_COOKIE).cloned();
        ctx.set_cookies.push(cookie(LOGIN_COOKIE, "", "/auth", None, secure));
        let retry = || Some(Action { href: "/auth/login", label: "Try again" });
        if q.string("error").is_some() {
            return Ok(page(400, views::message_page("Sign-in failed", "The sign-in was cancelled or refused.", retry())));
        }
        let state = q.string("state");
        let login = match (state, expected.as_deref().filter(|e| !e.is_empty())) {
            (Some(s), Some(e)) if s.len() == e.len() && bool::from(s.as_bytes().ct_eq(e.as_bytes())) => app.store.take_login_state(s),
            _ => None,
        };
        let Some(login) = login else {
            return Ok(page(400, views::message_page("Sign-in expired", "This sign-in link is invalid or has expired.", retry())));
        };
        let original_url = match &ctx.query {
            Some(qs) => format!("{}?{qs}", ctx.path),
            None => ctx.path.clone(),
        };
        let result = app.immich.callback(&format!("{base}{original_url}"), state.unwrap_or_default(), &login.verifier, ctx.header("user-agent")).await;
        return match result {
            Ok((token, user_id, name)) => {
                let cookie_value = app.store.create_session(&token, &user_id, &name);
                // Set up (or check) the background API key without delaying the sign-in
                let (bg, t, u) = (app.background.clone(), token.clone(), user_id.clone());
                tokio::spawn(async move {
                    if let Err(e) = bg.ensure_user(&t, &u).await {
                        log::warn!("Background setup failed: {}", e.message);
                    }
                });
                ctx.set_cookies.push(cookie(SESSION_COOKIE, &cookie_value, "/", Some(SESSION_IDLE_MS / 1000), secure));
                Ok(Flow::Reply(Reply::redirect(ctx, 303, &login.return_to)))
            }
            Err(e) if e.status().is_some_and(|s| (400..500).contains(&s)) => {
                log::warn!("Immich refused a sign-in: {e}");
                Ok(page(403, views::message_page("Sign-in refused", "Immich did not accept this account. Ask the administrator to create or link your Immich user.", retry())))
            }
            Err(e) => Err(e.into()),
        };
    }
    if post && route(segs, "/auth/logout").is_some() {
        if let Some(s) = &ctx.session {
            if let Err(e) = app.immich.logout(&s.token).await {
                if !e.is_unauthorized() {
                    log::warn!("Immich sign-out failed: {e}");
                }
            }
        }
        app.store.delete_session(ctx.cookies.get(SESSION_COOKIE).map(String::as_str));
        ctx.set_cookies.push(cookie(SESSION_COOKIE, "", "/", None, secure));
        return Ok(Flow::Reply(Reply::redirect(ctx, 303, "/signed-out")));
    }

    let session = ctx.session.clone();
    macro_rules! require_session {
        () => {
            match &session {
                Some(s) => s.clone(),
                None => return signed_out(),
            }
        };
    }

    if get && route(segs, "/api/background").is_some() {
        let s = require_session!();
        return Ok(json_flow(200, app.background.status(&s.user_id)));
    }
    if post && route(segs, "/background/unstack-raw").is_some() {
        let s = require_session!();
        let r = async {
            let undone = app.background.unstack_raw_pairs(&s.token, &s.user_id).await?;
            app.background.disable_user(&s.token, &s.user_id).await;
            Ok(page(200, views::message_page("RAW pairs unstacked", &format!("{undone} RAW+JPEG stacks created by this app were removed. New pairs are no longer stacked until you turn background work on again."), back())))
        }
        .await;
        return as_user(ctx, app, r, secure);
    }
    if post && route(segs, "/background/stop").is_some() {
        let s = require_session!();
        app.background.disable_user(&s.token, &s.user_id).await;
        return Ok(page(200, views::message_page("Background work stopped", "The app deleted its Immich API key and upload webhook. Signing in again turns it back on.", back())));
    }

    // ---- Suggestions ----
    if get && route(segs, "/api/suggestions").is_some() {
        let s = require_session!();
        if let Some(asset) = q.string("asset").filter(|a| is_uuid(a)) {
            return Ok(json_flow(200, json!({ "suggestions": app.suggester.for_asset(&s.user_id, asset) })));
        }
        return Ok(json_flow(200, app.suggester.greeting(&s.user_id)));
    }
    if get {
        if let Some(p) = route(segs, "/api/suggestions/:id") {
            let s = require_session!();
            let id = param(p[0])?;
            let Some(row) = app.suggester.get(&s.user_id, &id) else { return Ok(json_flow(404, json!({ "error": "not_found" }))) };
            return Ok(json_flow(200, json!({ "id": row.id, "assetId": row.asset_id, "name": row.name, "why": row.why, "recipe": row.recipe(), "status": row.status })));
        }
        if let Some(p) = route(segs, "/api/suggestions/:id/:which") {
            let s = require_session!();
            let which = param(p[1])?;
            if which == "before" || which == "after" {
                let id = param(p[0])?;
                return Ok(match app.suggester.preview(&s.user_id, &id, &which) {
                    Some(bytes) => Flow::Reply(Reply::bytes("image/jpeg", "private, max-age=86400", bytes)),
                    None => json_flow(404, json!({ "error": "not_found" })),
                });
            }
        }
        if let Some(p) = route(segs, "/api/suggestions/:id/subject") {
            let s = require_session!();
            let id = param(p[0])?;
            let r = async {
                let Some(row) = app.suggester.get(&s.user_id, &id) else { return Ok(json_flow(404, json!({ "error": "not_found" }))) };
                let auth = Auth::from(&s.token);
                let subject = app.suggester.subject(&s.user_id, &auth, &row.id).await?.ok_or_else(|| AppError::other("Cannot destructure the subject"))?;
                let present = futures_util::future::join_all(subject.ids.iter().map(|id| app.immich.asset(&auth, id))).await;
                let others: Vec<&String> = subject.ids.iter().zip(present).filter(|(_, a)| a.as_ref().is_ok_and(|a| !a.get("isTrashed").is_some_and(truthy))).map(|(id, _)| id).collect();
                let keep = if subject.keep.is_null() { Value::String(row.asset_id.clone()) } else { subject.keep.clone() };
                let keeps_raw = truthy(&subject.keep) && js_string(&subject.keep) != row.asset_id;
                Ok(json_flow(200, json!({ "assetId": keep, "keepsRaw": keeps_raw, "others": others })))
            }
            .await;
            return as_user(ctx, app, r, secure);
        }
    }
    if post {
        if let Some(p) = route(segs, "/api/suggestions/:id/apply") {
            let s = require_session!();
            let body = json_body(ctx, body, 256 * 1024).await?;
            let id = param(p[0])?;
            let r = async {
                let Some(row) = app.suggester.get(&s.user_id, &id).filter(|r| r.status == "ready") else { return Ok(json_flow(404, json!({ "error": "not_found" }))) };
                let asked: Vec<String> = body.as_ref().and_then(|b| b.get("trashSubject")).and_then(|t| t.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                let trash: Vec<String> = if asked.is_empty() { Vec::new() } else { app.suggester.stored_subject(&s.user_id, &row.id).ids.into_iter().filter(|i| asked.contains(i)).collect() };
                app.suggester.set_status(&row.id, "applying");
                let (sug, uid, rid, recipe) = (app.suggester.clone(), s.user_id.clone(), row.id.clone(), row.recipe());
                let job = app.editor.start_save(SaveRequest {
                    token: s.token.clone(),
                    user_id: s.user_id.clone(),
                    original_id: row.asset_id.clone(),
                    recipe: row.recipe(),
                    source: "suggestion".into(),
                    replace: false,
                    trash,
                    keep_raw: true,
                    on_done: Some(Box::new(move |result: &Value| {
                        let accepted = sug.accepted(&uid, &rid, &recipe);
                        let trashed: Vec<String> = result.get("trashed").and_then(|t| t.as_array()).map(|a| a.iter().map(js_string).collect()).unwrap_or_default();
                        if accepted.is_ok() && !trashed.is_empty() {
                            sug.retire(&uid, &trashed);
                        }
                        accepted
                    })),
                });
                Ok(json_flow(202, json!({ "jobId": job })))
            }
            .await;
            return editor_route(ctx, app, r, secure);
        }
        if let Some(p) = route(segs, "/api/suggestions/:id/dismiss") {
            let s = require_session!();
            let body = json_body(ctx, body, 256 * 1024).await?;
            let id = param(p[0])?;
            let trash: Vec<String> = body.as_ref().and_then(|b| b.get("trash")).and_then(|t| t.as_array()).map(|a| a.iter().filter_map(|v| v.as_str()).filter(|v| is_uuid(v)).map(String::from).collect()).unwrap_or_default();
            let r = async {
                if trash.is_empty() {
                    if !app.suggester.dismiss(&s.user_id, &id) {
                        return Ok(json_flow(404, json!({ "error": "not_found" })));
                    }
                    return Ok(json_flow(200, json!({ "ok": true, "trashed": 0 })));
                }
                match app.suggester.dismiss_and_trash(&s.user_id, &Auth::from(&s.token), &id, &trash).await? {
                    None => Ok(json_flow(404, json!({ "error": "not_found" }))),
                    Some(result) => {
                        let mut out = json!({ "ok": true });
                        for (k, v) in result.as_object().into_iter().flatten() {
                            out[k] = v.clone();
                        }
                        Ok(json_flow(200, out))
                    }
                }
            }
            .await;
            return as_user(ctx, app, r, secure);
        }
    }
    if get && route(segs, "/api/cleanup").is_some() {
        let s = require_session!();
        let ids = app.suggester.cleanup_candidates(&s.user_id, &Auth::from(&s.token)).await;
        return Ok(json_flow(200, json!({ "assetIds": ids })));
    }
    if post && route(segs, "/api/cleanup/apply").is_some() {
        let s = require_session!();
        let body = json_body(ctx, body, 256 * 1024).await?;
        let ids: Vec<String> = body.as_ref().and_then(|b| b.get("trash")).and_then(|t| t.as_array()).map(|a| a.iter().filter_map(|v| v.as_str()).filter(|v| is_uuid(v)).map(String::from).collect()).unwrap_or_default();
        let r = app.suggester.apply_cleanup(&s.user_id, &Auth::from(&s.token), &ids).await.map(|v| json_flow(200, v)).map_err(AppError::from);
        return as_user(ctx, app, r, secure);
    }
    if post && route(segs, "/api/cleanup/dismiss").is_some() {
        let s = require_session!();
        app.suggester.dismiss_cleanup(&s.user_id);
        return Ok(json_flow(200, json!({ "ok": true })));
    }
    if post && route(segs, "/api/suggestions/prepare").is_some() {
        let s = require_session!();
        let body = json_body(ctx, body, 256 * 1024).await?;
        return Ok(prepare(app, &s, body.unwrap_or(Value::Null)));
    }
    if post && route(segs, "/api/background/check").is_some() {
        let s = require_session!();
        app.background.enqueue(&s.user_id, "poll", "", 0);
        return Ok(json_flow(200, json!({ "ok": true })));
    }
    if get && route(segs, "/api/timeline/buckets").is_some() {
        let s = require_session!();
        let r = app.immich.buckets(&s.token).await.map(|v| json_flow(200, v)).map_err(AppError::from);
        return as_user(ctx, app, r, secure);
    }
    if get && route(segs, "/api/timeline/bucket").is_some() {
        let s = require_session!();
        let Some(month) = q.string("month").filter(|m| is_month(m)) else { return Ok(json_flow(400, json!({ "error": "invalid_month" }))) };
        let r = app.immich.bucket(&s.token, month).await.map(|v| json_flow(200, v)).map_err(AppError::from);
        return as_user(ctx, app, r, secure);
    }

    // ---- Editor ----
    if get {
        if let Some(p) = route(segs, "/edit/:id") {
            let id = param(p[0])?;
            if !is_uuid(&id) {
                return Ok(page(404, views::message_page("Not found", "This photo does not exist.", back())));
            }
            if ctx.session.is_none() {
                return Ok(Flow::Reply(Reply::redirect(ctx, 302, &format!("/auth/login?return={}", encode_component(&format!("/edit/{id}"))))));
            }
            return Ok(page(200, views::editor_page(&id)));
        }
    }
    let edit_routes: [(bool, &str); 10] = [
        (get, "/api/edit/:id"),
        (post, "/api/edit/:id/save"),
        (post, "/api/edit/:id/discard"),
        (post, "/api/edit/:id/show"),
        (get, "/api/edit/:id/look.jpg"),
        (get, "/api/edit/:id/raw"),
        (get, "/api/edit/:id/raw/preview"),
        (get, "/api/assets/:id/masks"),
        (get, "/api/jobs/:id"),
        (get, "/api/assets/:id/masks/:kind"),
    ];
    if let Some((pattern, params)) = edit_routes.iter().find_map(|(ok, p)| if *ok { route(segs, p).map(|m| (*p, m)) } else { None }) {
        let s = require_session!();
        let body = if *method == Method::POST { json_body(ctx, body, 256 * 1024).await? } else { None };
        let id = param(params[0])?;
        if pattern == "/api/jobs/:id" {
            return Ok(match app.editor.job(&id, &s.user_id) {
                Some(j) => json_flow(200, j),
                None => json_flow(404, json!({ "error": "not_found" })),
            });
        }
        if pattern == "/api/assets/:id/masks/:kind" {
            if !is_uuid(&id) {
                return Ok(json_flow(400, json!({ "error": "invalid_asset" })));
            }
            if app.immich.asset(&Auth::from(&s.token), &id).await.is_err() {
                return Ok(json_flow(404, json!({ "error": "not_found" })));
            }
            let kind = param(params[1])?;
            return Ok(match app.mask_store.png(&id, kind.strip_suffix(".png").unwrap_or(&kind)) {
                Some(bytes) => Flow::Reply(Reply::bytes("image/png", "private, max-age=86400", bytes)),
                None => json_flow(404, json!({ "error": "not_found" })),
            });
        }
        let r = edit_route(app, &s, pattern, &id, body).await;
        return editor_route(ctx, app, r, secure);
    }

    if get {
        if let Some(p) = route(segs, "/media/:id/:size") {
            let s = require_session!();
            let (id, size) = (param(p[0])?, param(p[1])?);
            if !is_uuid(&id) || !MEDIA_SIZES.contains(&size.as_str()) {
                return Ok(json_flow(400, json!({ "error": "invalid_media" })));
            }
            let r = media(app, ctx, &s, &id, &size).await;
            return as_user(ctx, app, r, secure);
        }
    }
    Ok(Flow::Next)
}

fn encode_component(s: &str) -> String {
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

async fn mobile_auth(app: &App, ctx: &Ctx) -> Result<(String, String), Flow> {
    let header = ctx.header("authorization").unwrap_or_default();
    let Some(token) = header.strip_prefix("Bearer ").filter(|t| !t.is_empty()).map(String::from) else { return Err(json_flow(401, json!({ "error": "token_required" }))) };
    let key = crate::sessions::hex(&Sha256::digest(token.as_bytes()));
    let now = crate::db::now_ms();
    let cached = lock(&app.mobile_tokens).iter().find(|(k, _, _)| *k == key).cloned();
    let user_id = match cached {
        Some((_, user, until)) if until >= now => user,
        _ => match app.immich.me(&Auth::from(&token)).await {
            Ok(me) => {
                let user = me.get("id").map(js_string).unwrap_or_else(|| "undefined".into());
                let mut tokens = lock(&app.mobile_tokens);
                tokens.retain(|(k, _, _)| *k != key);
                tokens.push_back((key, user.clone(), now + 5 * 60 * 1000));
                if tokens.len() > 1000 {
                    tokens.pop_front();
                }
                user
            }
            Err(e) => {
                lock(&app.mobile_tokens).retain(|(k, _, _)| *k != key);
                return Err(json_flow(if e.is_unauthorized() { 401 } else { 502 }, json!({ "error": "invalid_token" })));
            }
        },
    };
    Ok((token, user_id))
}

/// Prepares suggestions for recent uploads right away, with the signed-in session
fn prepare(app: &Arc<App>, s: &Session, body: Value) -> Flow {
    let user_id = s.user_id.clone();
    if let Some(state) = lock(&app.preparing).get(&user_id).cloned() {
        let v = lock(&state).clone();
        if v["running"] == json!(true) {
            return json_flow(200, v);
        }
    }
    let days_raw = ep_math::js::number(body.get("days"));
    let days = 90f64.min(1f64.max(if days_raw == 0.0 || days_raw.is_nan() { 28.0 } else { days_raw }));
    let ids: Option<Vec<String>> = body.get("assetIds").and_then(|a| a.as_array()).map(|a| a.iter().map(js_string).filter(|id| is_uuid(id)).take(50).collect());
    let state = Arc::new(Mutex::new(json!({ "running": true, "done": 0, "total": 0, "outcomes": {} })));
    lock(&app.preparing).insert(user_id.clone(), state.clone());
    let snapshot = lock(&state).clone();
    let (app, token) = (app.clone(), s.token.clone());
    tokio::spawn(async move {
        let auth = Auth::from(&token);
        let run = async {
            let targets = match ids {
                Some(ids) => ids,
                None => {
                    let since = crate::render::iso(crate::db::now_ms() - (days * 24.0 * 3600e3) as i64);
                    let (items, _) = app.immich.search_metadata(&auth, json!({ "createdAfter": since, "type": "IMAGE", "size": 60, "page": 1 })).await?;
                    items.iter().filter(|a| !a.get("ownerId").is_some_and(truthy) || a.get("ownerId").map(js_string).as_deref() == Some(user_id.as_str())).map(|a| a.get("id").map(js_string).unwrap_or_default()).collect()
                }
            };
            lock(&state)["total"] = json!(targets.len());
            for id in targets {
                let outcome = match app.suggester.process(&user_id, &auth, &id).await {
                    Ok(o) => o,
                    Err(e) => {
                        log::warn!("Suggestions for {id} failed: {e}");
                        "error".into()
                    }
                };
                let mut st = lock(&state);
                let n = st["outcomes"][&outcome].as_i64().unwrap_or(0) + 1;
                st["outcomes"][&outcome] = json!(n);
                let done = st["done"].as_i64().unwrap_or(0) + 1;
                st["done"] = json!(done);
            }
            if let Err(e) = app.suggester.prepare_subjects(&user_id, &auth).await {
                log::warn!("Subjects failed: {e}");
            }
            // Asked for while looking at the app: no push notification for these
            let pending = app.suggester.pending_notification(&user_id);
            app.suggester.mark_notified(&user_id, &pending);
            Ok::<(), crate::immich::ImmichError>(())
        };
        if let Err(e) = run.await {
            log::error!("Preparing suggestions for {user_id} failed: {e}");
        }
        lock(&state)["running"] = json!(false);
    });
    json_flow(202, snapshot)
}

async fn edit_route(app: &Arc<App>, s: &Session, pattern: &str, id: &str, body: Option<Value>) -> AppResult<Flow> {
    if !is_uuid(id) {
        return Ok(json_flow(400, json!({ "error": "invalid_asset" })));
    }
    let auth = Auth::from(&s.token);
    let body = body.unwrap_or(Value::Null);
    match pattern {
        "/api/edit/:id" => Ok(json_flow(200, app.editor.context(&s.token, id).await?)),
        "/api/edit/:id/save" => {
            let original_id = app.editor.resolve_original(&auth, id).await?;
            let suggestion = body.get("suggestionId").and_then(|v| v.as_str()).and_then(|sid| app.suggester.get(&s.user_id, sid));
            let recipe = body.get("recipe").cloned().unwrap_or(Value::Null);
            let on_done: Option<crate::edits::OnDone> = suggestion.as_ref().map(|sg| {
                let (sug, uid, sid, r) = (app.suggester.clone(), s.user_id.clone(), sg.id.clone(), recipe.clone());
                Box::new(move |_: &Value| sug.accepted(&uid, &sid, &r)) as crate::edits::OnDone
            });
            let job = app.editor.start_save(SaveRequest {
                token: s.token.clone(),
                user_id: s.user_id.clone(),
                original_id,
                recipe,
                source: if suggestion.is_some() { "suggestion".into() } else { "manual".into() },
                replace: body.get("replace") == Some(&Value::Bool(true)),
                trash: Vec::new(),
                keep_raw: false,
                on_done,
            });
            Ok(json_flow(202, json!({ "jobId": job })))
        }
        "/api/edit/:id/discard" => {
            let edit_id = if body.get("all") == Some(&Value::Bool(true)) { Some("all".to_string()) } else { body.get("editId").and_then(|v| v.as_str()).map(String::from) };
            let Some(edit_id) = edit_id else { return Ok(json_flow(400, json!({ "error": "invalid_edit" }))) };
            let original_id = app.editor.resolve_original(&auth, id).await?;
            Ok(json_flow(200, app.editor.discard(&s.token, &original_id, &edit_id, &s.user_id).await?))
        }
        "/api/edit/:id/show" => {
            let edit_id = match body.get("editId") {
                None | Some(Value::Null) => None,
                Some(Value::String(e)) => Some(e.clone()),
                Some(_) => return Ok(json_flow(400, json!({ "error": "invalid_edit" }))),
            };
            let original_id = app.editor.resolve_original(&auth, id).await?;
            app.editor.show(&s.token, &original_id, edit_id.as_deref()).await?;
            Ok(json_flow(200, json!({ "ok": true })))
        }
        "/api/edit/:id/look.jpg" => {
            // The camera look of a RAW kept as the original (always available, not only with RAW_EDITS)
            let preview = match &app.raw_service {
                Some(rs) => rs.preview(&auth, id).await?,
                None => None,
            };
            Ok(match preview {
                Some(bytes) => Flow::Reply(Reply::bytes("image/jpeg", "private, max-age=86400", bytes)),
                None => json_flow(404, json!({ "error": "not_found" })),
            })
        }
        "/api/edit/:id/raw" => {
            let Some(rs) = app.raw_edits_service() else { return Ok(json_flow(200, json!({ "available": false, "reason": "unavailable" }))) };
            let original_id = app.editor.resolve_original(&auth, id).await?;
            let mut info = rs.info(&auth, &original_id).await?;
            let available = info.get("available").is_some_and(truthy);
            let baseline = info.as_object_mut().and_then(|o| o.shift_remove("baseline"));
            if available {
                if let Some(b) = baseline {
                    info["baseline"] = b;
                }
            }
            Ok(json_flow(200, info))
        }
        "/api/edit/:id/raw/preview" => {
            let original_id = app.editor.resolve_original(&auth, id).await?;
            Ok(match app.raw_edits_service().and_then(|rs| rs.preview_binary(&original_id)) {
                Some(bytes) => Flow::Reply(Reply::bytes("application/octet-stream", "private, max-age=3600", bytes)),
                None => json_flow(404, json!({ "error": "not_found" })),
            })
        }
        _ => Ok(json_flow(200, app.mask_store.info(&auth, id).await?)),
    }
}

impl App {
    /// The RAW service as server.js got it: the shared one (main.js passes `rawService`)
    fn raw_edits_service(&self) -> Option<&Arc<RawService>> {
        self.raw_service.as_ref()
    }
}

async fn media(app: &App, ctx: &Ctx, s: &Session, id: &str, size: &str) -> AppResult<Flow> {
    let upstream = app.immich.media(&Auth::from(&s.token), id, size, ctx.header("if-none-match"), ctx.header("if-modified-since")).await?;
    let status = upstream.status().as_u16();
    let header = |n: &str| upstream.headers().get(n).and_then(|v| v.to_str().ok()).map(String::from);
    let mut pass = vec![("Cache-Control".to_string(), "private, max-age=86400".to_string())];
    for n in ["etag", "last-modified"] {
        if let Some(v) = header(n) {
            pass.push((if n == "etag" { "ETag".into() } else { "Last-Modified".into() }, v));
        }
    }
    if status == 304 {
        return Ok(Flow::Reply(Reply { status: 304, headers: pass, body: Body::empty(), sent: None }));
    }
    let content_type = header("content-type").unwrap_or_default();
    if !upstream.status().is_success() || !content_type.starts_with("image/") {
        let st = if status == 404 { 404 } else { 502 };
        return Ok(json_flow(st, json!({ "error": if st == 404 { "not_found" } else { "upstream_error" } })));
    }
    pass.push(("Content-Type".into(), content_type));
    if let Some(len) = header("content-length") {
        pass.push(("Content-Length".into(), len));
    }
    let stream = upstream.bytes_stream();
    Ok(Flow::Reply(Reply { status: 200, headers: pass, body: Body::from_stream(stream), sent: None }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_paths_are_local_only() {
        for bad in ["//evil.example/", "https://evil.example/", "/\\evil.example"] {
            assert_eq!(safe_return_path(Some(bad)), "/");
        }
        assert_eq!(safe_return_path(Some("/?from=test")), "/?from=test");
        assert_eq!(safe_return_path(None), "/");
    }

    #[test]
    fn routes_like_express() {
        assert_eq!(route(&["API", "Edit", "abc"], "/api/edit/:id"), Some(vec!["abc"]));
        assert_eq!(route(&["api", "edit", ""], "/api/edit/:id"), None);
        assert!(is_month("2026-12") && !is_month("2026-13") && !is_month("2026-1"));
        assert!(is_uuid("6b1c7a52-3f0e-4c2a-9d51-2f6e8a0c4b17") && !is_uuid("not-a-uuid"));
        assert!(decode_component("%E0%A4%A").is_err());
        assert_eq!(weak_etag(b"ok"), "W/\"2-eoX0dku9ba8cNUXvu/DyeabcC+s\"");
        assert_eq!(byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(byte_range("bytes=95-", 100), Some((95, 99)));
        assert_eq!(byte_range("bytes=100-", 100), None);
    }
}
