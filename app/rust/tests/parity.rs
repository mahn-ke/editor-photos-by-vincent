//! The black-box scenarios of the former JS test suite (app/rust/parity), run against this server
//! and compared with the goldens recorded from the JS server (commit f94bfff): per scenario the
//! responses (status, content type, caching, cookies, redirects, JSON shape, HTML hash) and the
//! Immich calls made with the user's token, plus the reference renders, masks and suggestion outcomes.
//!
//! The scenarios and the fake Immich are test-only Node code, so this needs `node` and
//! `npm ci` in app/; it is ignored by default and run with:
//!   cargo build --release && cargo test --release --test parity -- --ignored
//! Set PARITY_MODEL_DIR to the five ONNX models to include the suggestion and mask suites.

use std::path::PathBuf;
use std::process::Command;

#[test]
#[ignore = "needs node, app/node_modules and a few minutes; run with --ignored"]
fn scenarios_match_the_js_goldens() {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // The release binary: debug renders of 12 MP images would time the scenarios out
    let bin = crate_dir.join("target/release/editor-photos");
    assert!(bin.exists(), "build the release binary first: cargo build --release");
    let status = Command::new("node")
        .arg(crate_dir.join("parity/run.mjs"))
        .args(["--server", "rust", "--golden", "--bin"])
        .arg(&bin)
        .status()
        .expect("node must be installed to run the parity scenarios");
    assert!(status.success(), "parity scenarios failed (details above)");
}
