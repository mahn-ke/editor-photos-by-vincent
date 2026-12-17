//! RAW development (dcraw_emu + exiftool) and the RAW → camera-JPEG baseline: a port of
//! app/src/raw.js and app/src/raw-worker.js.
//!
//! - [`raw`]: pixel math (bit-exact with V8; shared with the lang-ports benchmark)
//! - [`dng`]: tags, development, opcode parsers, colour, `prepare_source`, `crop_for_baseline`
//! - [`fit`]: alignment, `build_baseline`, sharpening fit, `fit_detail`
//! - [`worker`]: the worker jobs `fit` and `render`
//! - [`json`]: the baseline's JSON, compatible with what JS stores

pub mod dng;
pub mod fit;
pub mod json;
pub mod raw;
pub mod resample;
pub mod worker;

pub use ep_math::{jsm, Img};
pub use fit::{MAX_DELTA_E, MAX_SHARPEN};
pub use raw::{Alignment, Baseline, SharpenFit};
pub use worker::{fit, render, FitResult, Rgb16};
