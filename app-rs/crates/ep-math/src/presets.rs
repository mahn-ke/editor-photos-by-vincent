//! Edit patterns learned from the owner's Google Photos edits (port of learned-presets.js).
//! `share` is the learner's prior; `adjust` keeps the JS object order.

pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub share: f64,
    /// recipe.filter (id, strength), when the preset has one
    pub filter: Option<(&'static str, f64)>,
    pub adjust: &'static [(&'static str, f64)],
}

pub static LEARNED_PRESETS: [Preset; 6] = [
    Preset {
        id: "learned-vivid",
        name: "Vivid look",
        share: 10.0 / 35.0,
        filter: Some(("vivid", 1.0)),
        adjust: &[("saturation", 0.41), ("blueTone", 0.14), ("skinTone", -0.24), ("pop", 0.12), ("whitePoint", 0.11), ("shadows", 0.1), ("highlights", -0.08), ("contrast", 0.08)],
    },
    Preset {
        id: "learned-enhance",
        name: "Gentle enhance",
        share: 10.0 / 35.0,
        filter: None,
        adjust: &[("pop", 0.12), ("saturation", 0.12), ("shadows", 0.07), ("contrast", 0.08), ("highlights", -0.04), ("skinTone", -0.07)],
    },
    Preset {
        id: "learned-blue-sky",
        name: "Deep blue sky",
        share: 8.0 / 35.0,
        filter: None,
        adjust: &[("saturation", 0.74), ("blueTone", 0.34), ("highlights", -0.28), ("contrast", 0.12), ("whitePoint", 0.05)],
    },
    Preset {
        id: "learned-warm-lift",
        name: "Warm lift",
        share: 4.0 / 35.0,
        filter: Some(("golden", 0.5)),
        adjust: &[("shadows", 0.26), ("pop", 0.15), ("whitePoint", 0.13), ("saturation", 0.12)],
    },
    Preset {
        id: "learned-mono-contrast",
        name: "B&W contrast",
        share: 2.0 / 35.0,
        filter: None,
        adjust: &[("saturation", -1.0), ("contrast", 0.48), ("highlights", 0.6), ("blackPoint", 0.17), ("shadows", 0.13), ("whitePoint", -0.23), ("vignette", 0.08)],
    },
    Preset {
        id: "learned-sepia",
        name: "Sepia contrast",
        share: 1.0 / 35.0,
        filter: Some(("sepia", 1.0)),
        adjust: &[("contrast", 0.5), ("blackPoint", 0.25), ("highlights", 0.4)],
    },
];

/// Straightening: offered whenever the horizon detector is confident
pub struct Straighten {
    pub id: &'static str,
    pub name: &'static str,
    pub share: f64,
    pub max_angle: f64,
}
pub static STRAIGHTEN: Straighten = Straighten { id: "straighten", name: "Straighten", share: 4.0 / 35.0, max_angle: 8.0 };
