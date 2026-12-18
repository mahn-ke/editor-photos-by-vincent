//! Image math shared by the server and the benchmark: a bit-exact port of app/public/edit/*.js
//! (pipeline, geometry, recipe, filters, tools, auto, horizon). Images are RGB f32 in 0..1.

// A literal translation of the JS modules: index loops and NaN-preserving min/max chains keep it
// bit-exact with V8, so these two lints stay off for the whole crate
#![allow(clippy::needless_range_loop, clippy::manual_clamp)]

pub mod auto;
pub mod horizon;
pub mod js;
pub mod jsm;
pub mod pipeline;
pub mod presets;
pub mod recipe;
pub mod rgb16;
pub mod tools;

/// `{ width, height, data: Float32Array RGB }` of the JS pipeline
#[derive(Clone)]
pub struct Img {
    pub w: usize,
    pub h: usize,
    pub d: Vec<f32>,
}

impl Img {
    pub fn new(w: usize, h: usize) -> Img {
        Img { w, h, d: vec![0.0; w * h * 3] }
    }
}
