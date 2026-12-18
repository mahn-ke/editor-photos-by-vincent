// One shared ONNX Runtime environment; sessions are created like onnxruntime-node's
// InferenceSession.create (CPU execution provider, graph optimisation "all", the given intra-op
// thread count). ort's own default device policy would register CoreML on macOS, whose results differ.
use ort::session::builder::{AutoDevicePolicy, GraphOptimizationLevel};
use ort::session::Session;
use std::path::Path;
use std::sync::OnceLock;

fn environment() -> Result<&'static ort::environment::Environment, String> {
    static ENV: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| ort::init().with_name("editor-photos").build().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(Clone::clone)
}

pub fn create(file: &Path, intra_threads: usize) -> Result<Session, String> {
    let err = |e: ort::Error<_>| e.to_string();
    Session::builder(environment()?)
        .map_err(|e| e.to_string())?
        .with_auto_device(AutoDevicePolicy::PreferCPU)
        .map_err(err)?
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(err)?
        .with_intra_threads(intra_threads)
        .map_err(err)?
        .commit_from_file(file)
        .map_err(|e| e.to_string())
}
