//! editor-photos server: Rust port of app/main.js. Same environment, data directory, SQLite
//! schemas and HTTP interface; serves the unchanged browser code from app/public.

mod background;
mod config;
mod db;
mod edits;
mod error;
mod immich;
mod learn;
mod mask_store;
mod notify;
mod raw_pairs;
mod raw_service;
mod render;
mod server;
mod sessions;
mod suggest;
mod verify;
mod views;

use std::path::PathBuf;
use std::sync::Arc;

/// console.log / console.warn: info to stdout, warnings and errors to stderr
struct ConsoleLogger;
impl log::Log for ConsoleLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        // Dependencies (ort, hyper, …) only matter when they warn
        let ours = r.target().starts_with("editor_photos") || r.target().starts_with("ep_");
        if !ours && r.level() > log::Level::Warn {
            return;
        }
        if r.level() <= log::Level::Warn {
            eprintln!("{}", r.args());
        } else {
            println!("{}", r.args());
        }
    }
    fn flush(&self) {}
}
static LOGGER: ConsoleLogger = ConsoleLogger;

/// Where the browser code lives: PUBLIC_DIR, else public/ next to the cwd, the binary or this crate (app/rust → app/public)
fn public_dir() -> PathBuf {
    if let Ok(p) = std::env::var("PUBLIC_DIR") {
        return PathBuf::from(p);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)).unwrap_or_default();
    for candidate in [cwd.join("public"), exe_dir.join("public"), cwd.join("../app/public"), cwd.join("app/public"), cwd.join("../public"), PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../public")] {
        if candidate.join("app.js").exists() {
            return candidate;
        }
    }
    cwd.join("public")
}

fn main() {
    log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Info)).expect("logger");
    let config = match config::Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    // `editor-photos verify-data`: offline checks of DATA_DIR (see scripts/verify-backup.sh)
    if std::env::args().nth(1).as_deref() == Some("verify-data") {
        std::process::exit(if verify::verify_data(&config) { 0 } else { 1 });
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    if let Err(e) = runtime.block_on(run(config)) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

async fn run(config: config::Config) -> Result<(), String> {
    // Caches used to live in the (backed-up) data volume; drop those copies once they moved
    let canon = |p: &PathBuf| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
    if canon(&config.cache_dir) != canon(&config.data_dir) {
        for dir in ["models", "masks", "raw"] {
            let _ = std::fs::remove_dir_all(config.data_dir.join(dir));
        }
    }
    let db = db::Db::open(&config.data_dir.join("sessions.sqlite")).map_err(|e| format!("Cannot open the database: {e}"))?;
    let store = sessions::Store::open(db.clone()).map_err(|e| e.to_string())?;
    let immich = immich::Immich::new(&config.immich_url);
    let learner = Arc::new(learn::Learner::new(db.clone(), suggest::arm_priors()).map_err(|e| e.to_string())?);
    let grader = Arc::new(ep_ml::grader::Grader::new(config.model_dir.clone()));
    let raw_service = Arc::new(raw_service::RawService::new(immich.clone(), &config.cache_dir));
    // RAW-first edits are opt-in (RAW_EDITS=1); RAWs already kept as originals always preview correctly
    let raw_edits = config.raw_edits.then(|| raw_service.clone());
    let suggester = Arc::new(suggest::Suggester::new(db.clone(), immich.clone(), grader, learner, config.data_dir.clone(), raw_edits.clone()).map_err(|e| e.to_string())?);
    let masker = Arc::new(ep_ml::masks::Masker::new(config.model_dir.clone()));
    let mask_store = Arc::new(mask_store::MaskStore::new(masker, immich.clone(), &config.cache_dir, raw_service.clone()));
    let editor = Arc::new(edits::Editor::new(immich.clone(), mask_store.clone(), raw_edits, suggester.clone()));
    let master_key = background::load_master_key(&config.app_secret, &config.data_dir)?;
    let bg = background::Background::new(db.clone(), immich.clone(), &config.base_url, master_key).map_err(|e| e.to_string())?;
    bg.set_handlers(background::Handlers { suggester: suggester.clone(), editor: editor.clone(), notifier: notify::Notifier::new(&config.gotify_url, &config.gotify_token) });
    let port = config.port;
    let (base, immich_url) = (config.base_url.clone(), config.immich_url.clone());
    let app = Arc::new(server::App::new(config, store, immich, editor, bg.clone(), suggester, mask_store, Some(raw_service), public_dir()));
    bg.start();

    app.store.prune();
    let pruner = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            pruner.store.prune();
        }
    });

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.map_err(|e| format!("listen EADDRINUSE or similar on :{port}: {e}"))?;
    println!("editor-photos listening on :{port} for {base}, Immich at {immich_url}");
    let service_app = app.clone();
    let router = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let app = service_app.clone();
        async move { server::handle(app, req).await }
    });
    axum::serve(listener, router).with_graceful_shutdown(shutdown()).await.map_err(|e| e.to_string())?;
    bg.stop();
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = term => {}
    }
}
