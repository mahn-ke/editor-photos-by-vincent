//! `editor-photos verify-data`: checks a data directory (normally a restored backup copy) the way
//! the server will read it, printing only PASS/FAIL and counts — never row contents, tokens or keys.

use crate::background::load_master_key;
use crate::sessions::{blob_of, open};
use rusqlite::{Connection, OpenFlags};

fn line(ok: bool, name: &str, detail: &str) -> bool {
    println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
    ok
}

/// Returns whether every check passed
pub fn verify_data(config: &crate::config::Config) -> bool {
    let mut ok = true;
    let key = load_master_key_readonly(config);
    ok &= line(key.is_ok(), "master key", match &key {
        Ok(_) if !config.app_secret.is_empty() => "APP_SECRET is set and decodes to 32 bytes",
        Ok(_) => "master.key present and decodes to 32 bytes",
        Err(_) => "missing or not a 32-byte base64url key",
    });
    let file = config.data_dir.join("sessions.sqlite");
    let conn = match Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(e) => return line(false, "database", &format!("cannot open sessions.sqlite ({e})")),
    };
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1) };
    // Background API keys must decrypt with this master key, or background work stops for good
    if let Ok(key) = &key {
        let mut stmt = conn.prepare("SELECT api_key FROM bg_users WHERE api_key IS NOT NULL").ok();
        let blobs: Vec<Vec<u8>> = stmt.as_mut().and_then(|s| s.query_map([], |r| Ok(blob_of(r.get_ref(0)?))).ok().map(|rows| rows.flatten().collect())).unwrap_or_default();
        let good = blobs.iter().filter(|b| open(key, b).is_some()).count();
        ok &= line(good == blobs.len(), "background API keys decrypt", &format!("{good}/{}", blobs.len()));
    }
    let sessions = count("SELECT COUNT(*) FROM sessions");
    let malformed = count("SELECT COUNT(*) FROM sessions WHERE length(id) != 64 OR typeof(token) != 'blob' OR length(token) < 28");
    ok &= line(sessions >= 0 && malformed == 0, "session rows well-formed", &format!("{} of {sessions} malformed (tokens stay encrypted: their key is in the browser cookie)", malformed.max(0)));
    let json_ok = |sql: &str| -> (usize, usize) {
        let mut stmt = match conn.prepare(sql) {
            Ok(s) => s,
            Err(_) => return (0, 0),
        };
        let values: Vec<Option<String>> = stmt.query_map([], |r| r.get(0)).map(|rows| rows.flatten().collect()).unwrap_or_default();
        let good = values.iter().filter(|v| v.as_deref().is_none_or(|t| serde_json::from_str::<serde_json::Value>(t).is_ok())).count();
        (good, values.len())
    };
    for (name, sql) in [
        ("learner states parse", "SELECT state FROM learner_models"),
        ("suggestion recipes parse", "SELECT recipe FROM suggestions"),
        ("suggestion scores parse", "SELECT scores FROM suggestions"),
        ("suggestion subjects parse", "SELECT subject FROM suggestions"),
        ("embeddings parse", "SELECT embedding FROM asset_embeddings"),
    ] {
        let (good, all) = json_ok(sql);
        ok &= line(good == all, name, &format!("{good}/{all}"));
    }
    let mut stmt = conn.prepare("SELECT id FROM suggestions WHERE status = 'ready'").ok();
    let ready: Vec<String> = stmt.as_mut().and_then(|s| s.query_map([], |r| r.get(0)).ok().map(|rows| rows.flatten().collect())).unwrap_or_default();
    let dir = config.data_dir.join("suggestions");
    let with_previews = ready.iter().filter(|id| dir.join(format!("{id}-before.jpg")).exists() && dir.join(format!("{id}-after.jpg")).exists()).count();
    ok &= line(with_previews == ready.len(), "previews of open suggestions present", &format!("{with_previews}/{}", ready.len()));
    ok
}

/// load_master_key without creating a key when none exists
fn load_master_key_readonly(config: &crate::config::Config) -> Result<[u8; 32], String> {
    if config.app_secret.is_empty() && !config.data_dir.join("master.key").exists() {
        return Err("no master.key".into());
    }
    load_master_key(&config.app_secret, &config.data_dir)
}
