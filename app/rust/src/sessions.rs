//! Sessions (src/sessions.js): the Immich token is encrypted with AES-256-GCM under a key that
//! only exists in the browser's cookie (HKDF-SHA256 of the cookie bytes); the row id is
//! sha256(cookie). Byte-compatible with sessions written by the JS server.

use crate::db::{now_ms, Db};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use rand::RngCore;
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::Mutex;

pub const SESSION_IDLE_MS: i64 = 90 * 24 * 60 * 60 * 1000;
const LAST_SEEN_RESOLUTION_MS: i64 = 60 * 60 * 1000;
const LOGIN_STATE_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_LOGIN_STATES: usize = 1000;

/// /^[A-Za-z0-9_-]{43}$/
pub fn is_cookie(value: &str) -> bool {
    value.len() == 43 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn session_id(cookie: &str) -> String {
    hex(&Sha256::digest(cookie.as_bytes()))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Node's `Buffer.from(cookie, 'base64url')` (lenient: stops at the first invalid character)
fn base64url_lenient(s: &str) -> Vec<u8> {
    let valid: String = s.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    let usable = valid.len() - valid.len() % 4 + if valid.len() % 4 >= 2 { valid.len() % 4 } else { 0 };
    URL_SAFE_NO_PAD.decode(&valid[..usable]).unwrap_or_default()
}

fn session_key(cookie: &str) -> [u8; 32] {
    let ikm = base64url_lenient(cookie);
    // hkdfSync('sha256', ikm, salt = empty, info, 32): an empty salt is HashLen zeros (RFC 5869)
    let hk = Hkdf::<Sha256>::new(Some(&[]), &ikm);
    let mut okm = [0u8; 32];
    hk.expand(b"editor-photos immich token", &mut okm).expect("32 bytes is a valid HKDF length");
    okm
}

/// iv (12) ‖ tag (16) ‖ ciphertext, like the JS `encrypt`/`seal`
pub fn seal(key: &[u8; 32], plaintext: &str) -> Vec<u8> {
    let cipher = Aes256Gcm::new(key.into());
    let mut iv = [0u8; 12];
    rand::rng().fill_bytes(&mut iv);
    let sealed = cipher.encrypt(Nonce::from_slice(&iv), plaintext.as_bytes()).expect("AES-GCM encryption");
    // aes-gcm appends the tag; Node stores it before the ciphertext
    let (ct, tag) = sealed.split_at(sealed.len() - 16);
    let mut out = Vec::with_capacity(12 + sealed.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(tag);
    out.extend_from_slice(ct);
    out
}

pub fn open(key: &[u8; 32], blob: &[u8]) -> Option<String> {
    if blob.len() < 28 {
        return None;
    }
    let cipher = Aes256Gcm::new(key.into());
    let mut joined = blob[28..].to_vec();
    joined.extend_from_slice(&blob[12..28]);
    let plain = cipher.decrypt(Nonce::from_slice(&blob[..12]), joined.as_ref()).ok()?;
    // Node decodes as UTF-8 with replacement characters
    Some(String::from_utf8_lossy(&plain).into_owned())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub token: String,
    pub user_id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoginState {
    pub verifier: String,
    pub return_to: String,
}

pub struct Store {
    pub db: Db,
    login_states: Mutex<VecDeque<(String, LoginState, i64)>>,
    now: fn() -> i64,
}

impl Store {
    pub fn open(db: Db) -> rusqlite::Result<Store> {
        db.lock().execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                token BLOB NOT NULL,
                user_id TEXT NOT NULL,
                name TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                last_seen INTEGER NOT NULL
            );",
        )?;
        Ok(Store { db, login_states: Mutex::new(VecDeque::new()), now: now_ms })
    }

    pub fn create_session(&self, token: &str, user_id: &str, name: &str) -> String {
        let mut raw = [0u8; 32];
        rand::rng().fill_bytes(&mut raw);
        let cookie = URL_SAFE_NO_PAD.encode(raw);
        let time = (self.now)();
        let blob = seal(&session_key(&cookie), token);
        let _ = self.db.lock().execute(
            "INSERT INTO sessions (id, token, user_id, name, created_at, last_seen) VALUES (?, ?, ?, ?, ?, ?)",
            params![session_id(&cookie), blob, user_id, name, time, time],
        );
        cookie
    }

    pub fn get_session(&self, cookie: Option<&str>) -> Option<Session> {
        let cookie = cookie.filter(|c| is_cookie(c))?;
        let id = session_id(cookie);
        let conn = self.db.lock();
        let row: Option<(Vec<u8>, String, String, i64)> = conn
            .query_row("SELECT token, user_id, name, last_seen FROM sessions WHERE id = ?", [&id], |r| {
                Ok((blob_of(r.get_ref(0)?), r.get(1)?, r.get(2)?, r.get::<_, f64>(3)? as i64))
            })
            .optional()
            .ok()
            .flatten();
        let (blob, user_id, name, last_seen) = row?;
        let time = (self.now)();
        if last_seen < time - SESSION_IDLE_MS {
            let _ = conn.execute("DELETE FROM sessions WHERE id = ?", [&id]);
            return None;
        }
        let Some(token) = open(&session_key(cookie), &blob) else {
            let _ = conn.execute("DELETE FROM sessions WHERE id = ?", [&id]);
            return None;
        };
        if time - last_seen > LAST_SEEN_RESOLUTION_MS {
            let _ = conn.execute("UPDATE sessions SET last_seen = ? WHERE id = ?", params![time, id]);
        }
        Some(Session { token, user_id, name })
    }

    pub fn delete_session(&self, cookie: Option<&str>) {
        if let Some(c) = cookie.filter(|c| is_cookie(c)) {
            let _ = self.db.lock().execute("DELETE FROM sessions WHERE id = ?", [session_id(c)]);
        }
    }

    pub fn prune(&self) {
        let _ = self.db.lock().execute("DELETE FROM sessions WHERE last_seen < ?", [(self.now)() - SESSION_IDLE_MS]);
        self.drop_expired();
    }

    fn drop_expired(&self) {
        let now = (self.now)();
        self.login_states.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, _, expires)| *expires > now);
    }

    pub fn save_login_state(&self, state: &str, login: LoginState) {
        self.drop_expired();
        let mut states = self.login_states.lock().unwrap_or_else(|e| e.into_inner());
        // A Map keeps the first insertion position when a key is set again
        if let Some(entry) = states.iter_mut().find(|(s, _, _)| s == state) {
            entry.1 = login;
            entry.2 = (self.now)() + LOGIN_STATE_TTL_MS;
            return;
        }
        while states.len() >= MAX_LOGIN_STATES {
            states.pop_front();
        }
        states.push_back((state.to_string(), login, (self.now)() + LOGIN_STATE_TTL_MS));
    }

    pub fn take_login_state(&self, state: &str) -> Option<LoginState> {
        let mut states = self.login_states.lock().unwrap_or_else(|e| e.into_inner());
        let pos = states.iter().position(|(s, _, _)| s == state)?;
        let (_, login, expires) = states.remove(pos)?;
        if expires <= (self.now)() {
            return None;
        }
        Some(login)
    }
}

/// A BLOB column (JS writes Buffers); tolerate TEXT for hand-edited rows
pub fn blob_of(v: rusqlite::types::ValueRef<'_>) -> Vec<u8> {
    match v {
        rusqlite::types::ValueRef::Blob(b) => b.to_vec(),
        rusqlite::types::ValueRef::Text(t) => t.to_vec(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::open(Db::open(std::path::Path::new(":memory:")).unwrap()).unwrap()
    }

    #[test]
    fn stores_the_token_encrypted_and_keyed_by_a_hash_of_the_cookie() {
        let s = store();
        let cookie = s.create_session("immich-session-token-0123456789abcdef", "u1", "Test User");
        assert!(is_cookie(&cookie));
        let (id, blob): (String, Vec<u8>) = s.db.lock().query_row("SELECT id, token FROM sessions", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_ne!(id, cookie);
        assert!(!blob.windows(10).any(|w| w == b"immich-ses"));
        assert_eq!(s.get_session(Some(&cookie)), Some(Session { token: "immich-session-token-0123456789abcdef".into(), user_id: "u1".into(), name: "Test User".into() }));
    }

    #[test]
    fn unknown_malformed_or_tampered_cookies_find_no_session() {
        let s = store();
        let cookie = s.create_session("t", "u1", "A");
        assert_eq!(s.get_session(None), None);
        assert_eq!(s.get_session(Some("short")), None);
        let last = if cookie.ends_with('A') { 'B' } else { 'A' };
        let tampered = format!("{}{}", &cookie[..42], last);
        assert_eq!(s.get_session(Some(&tampered)), None);
        let other = s.create_session("other", "u2", "Other");
        let stolen: Vec<u8> = s.db.lock().query_row("SELECT token FROM sessions WHERE user_id = 'u1'", [], |r| r.get(0)).unwrap();
        s.db.lock().execute("UPDATE sessions SET token = ? WHERE user_id = 'u2'", [stolen]).unwrap();
        assert_eq!(s.get_session(Some(&other)), None);
    }

    #[test]
    fn decrypts_a_session_sealed_by_node() {
        // Vector from Node: hkdfSync + aes-256-gcm with a fixed IV, as sessions.js encrypt()
        let cookie = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
        let key = session_key(cookie);
        assert_eq!(hex(&key), "cb0875cb56f6b6b351bab3d57a71ac6513d015e357c7613474da7f1356e0da8e");
        assert_eq!(session_id(cookie), "ea866a757e4c38babfa8127cbe9a409d3e1f93a00ff1488ff735fcf917afffd0");
        let node: Vec<u8> = (0..39).map(|i| u8::from_str_radix(&"010101010101010101010101448026fd081e1d3014ee9248ac2f803947962a9d5cd513af569250"[i * 2..i * 2 + 2], 16).unwrap()).collect();
        assert_eq!(open(&key, &node).as_deref(), Some("token-value"));
        let blob = seal(&key, "token-value");
        assert_eq!(open(&key, &blob).as_deref(), Some("token-value"));
    }

    #[test]
    fn login_states_are_single_use() {
        let s = store();
        s.save_login_state("s1", LoginState { verifier: "v1".into(), return_to: "/".into() });
        assert_eq!(s.take_login_state("s1"), Some(LoginState { verifier: "v1".into(), return_to: "/".into() }));
        assert_eq!(s.take_login_state("s1"), None);
    }
}
