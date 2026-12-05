//! The grading pipeline: linear raw in, display-ready sRGB out.

use crate::analyze;
use crate::curve;
use crate::geometry::{in_frame, stats_view_img, stats_view_plane, Framing, Rect};
use kit::{Image, Lab, Range, Plane, Report, round_to, with};
use rayon::prelude::*;
use serde_json::{json, Value};
use std::collections::HashMap;

pub const EPS: f32 = 1e-6;

/// The most the automatic white balance may move one channel, in stops.
pub const WB_LIMIT_EV: f32 = 0.8;

/// How much of vibrance and the wheels is kept off skin unless asked otherwise.
pub const SKIN_PROTECT: f32 = 0.55;

/// Taste knobs.  The *decisions* stay automatic; these scale them.
#[derive(Clone, Debug)]
pub struct Preset {
    pub name: String,
    pub wb_strength: f32,
    pub exposure_strength: f32,
    pub target_key: f32,
    pub comfortable_stops: f32,
    pub detail_boost: f32,
    pub levels_strength: f32,
    pub contrast_amount: f32,
    pub target_chroma: f32,
    pub max_boost: f32,
    pub sharpen: f32,
    /// Chroma gain on every colour, a look's own saturation, as a camera's
    /// picture style has; vibrance (`target_chroma`) then lifts what is muted.
    pub saturation: f32,
    pub denoise: bool,
    /// How much of what the highlight guard held back the tone map gives back
    /// to the rest of the frame: half of it by day (all of it brightened every
    /// frame a stop past the camera's own rendering), none of it by night,
    /// when dark is what the picture is (see `profile::tune`).
    pub give_back: f32,
    /// The tone map brings the highlights under the shoulder however far it
    /// has to squeeze: for a merged bracket, which was shot to keep both its
    /// shadows and its highlights.
    pub keep_highlights: bool,
    /// How much of the shadows' compression `Opening` may take up, 0..1: for a
    /// merged bracket, which saw into them, but not for a night, which is dark
    /// on purpose.
    pub open_shadows: f32,
    /// Where the frame's highlights stop counting for the automatic white
    /// balance: 1, except for a merged bracket (see `profile::tune`).
    pub wb_ceiling: f32,
    /// For a merged bracket, the faintest light its brightest frame saw clear
    /// of its noise, in the merged frame's values; zero for any other frame.
    /// With `keep_highlights`, what `Vouched` holds the development to.
    pub bracket_floor: f32,
}

impl Default for Preset {
    fn default() -> Self {
        Preset {
            name: "natural".into(),
            wb_strength: 1.0,
            exposure_strength: 1.0,
            target_key: 0.10,
            comfortable_stops: 6.5,
            detail_boost: 1.15,
            levels_strength: 0.60,
            contrast_amount: 0.55,
            target_chroma: 0.078,
            max_boost: 1.55,
            sharpen: 0.55,
            saturation: 1.10,
            denoise: true,
            give_back: 0.5,
            keep_highlights: false,
            open_shadows: 0.0,
            wb_ceiling: 1.0,
            bracket_floor: 0.0,
        }
    }
}

pub fn preset_by_name(name: &str) -> Preset {
    let base = Preset::default();
    match name {
        "punchy" => Preset {
            name: "punchy".into(),
            target_key: 0.145,
            comfortable_stops: 6.0,
            detail_boost: 1.25,
            levels_strength: 0.75,
            contrast_amount: 0.70,
            target_chroma: 0.095,
            max_boost: 1.8,
            sharpen: 0.75,
            saturation: 1.2,
            ..base
        },
        "flat" => Preset {
            name: "flat".into(),
            wb_strength: 0.8,
            exposure_strength: 0.85,
            comfortable_stops: 8.0,
            detail_boost: 1.0,
            levels_strength: 0.35,
            contrast_amount: 0.2,
            target_chroma: 0.062,
            max_boost: 1.2,
            sharpen: 0.35,
            saturation: 1.0,
            ..base
        },
        _ => base,
    }
}

/// Every automatic correction the user is allowed to switch off, in the order
/// the pipeline applies them.
pub const TOGGLES: [(&str, &str, &str, &str); 15] = [
    ("lens_vignetting", "Vignetting", "Lens", "vignetting"),
    ("lens_distortion", "Distortion", "Lens", "distortion"),
    ("lens_tca", "Chromatic aberration", "Lens", "chromatic aberration"),
    ("white_balance", "White balance", "Colour", "white balance"),
    ("exposure", "Exposure", "Tone", "exposure"),
    ("tone_map", "Local tone mapping", "Tone", "tone mapping"),
    ("blue", "Blues", "Colour", "blues"),
    ("levels", "Black & white point", "Tone", "levels"),
    ("contrast", "Contrast", "Tone", "contrast"),
    ("vibrance", "Vibrance", "Colour", "vibrance"),
    ("defringe", "Purple fringes", "Detail", "fringes"),
    ("denoise_chroma", "Colour noise", "Detail", "colour noise"),
    ("denoise_luma", "Luminance noise", "Detail", "luminance noise"),
    ("refocus", "Focus recovery", "Detail", "focus recovery"),
    ("sharpen", "Sharpening", "Detail", "sharpening"),
];

/// What the automatic stages decided for a frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Decisions {
    /// The white balance gains `adapt` applied, before temperature and tint.
    pub wb: Option<[f32; 3]>,
    /// The whole exposure gain, the photographer's bias included.
    pub exposure: f32,
    /// The tone map's compression, and the base level it pivots on (log2).
    pub tone: (f32, f32),
    /// The level (log2) the tone map brought a merged bracket's bright areas
    /// to before any shoulder, which each range's is fitted to.
    pub bright: Option<f32>,
    /// How an HDR picture lets go of the compression; see `Release`.
    pub release: Release,
    /// How a merged bracket's shadows are opened; see `Opening`.
    pub opening: Opening,
    /// Black and white point, when levels were applied.
    pub levels: Option<(f32, f32)>,
    /// The contrast curve's amount and pivot.
    pub contrast: (f32, f32),
    /// The vibrance boost as applied, one when it was not.
    pub vibrance: f32,
    /// The colour of the air dehazing measured, when it ran.
    pub air: Option<[f32; 3]>,
    /// How many stops the highlight guard held the exposure back: the tone map
    /// gives them back to everything below the highlights.
    pub held_back: f32,
    /// What the tone map gave back of it: a lift of this many stops (log2) at
    /// and below the first base level, fading to none at the second.
    pub lift: (f32, f32, f32),
}

impl Default for Decisions {
    fn default() -> Self {
        Decisions { wb: None, exposure: 1.0, tone: (1.0, 0.0), bright: None, release: Release::default(),
                    opening: Opening::default(), levels: None,
                    contrast: (0.0, 0.5), vibrance: 1.0, air: None, held_back: 0.0,
                    lift: (0.0, 0.0, 0.0) }
    }
}

/// Where an image sits in the frame it belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    /// Where the image's top-left pixel is in the frame.
    pub x: usize,
    pub y: usize,
    /// The whole frame's size.
    pub w: usize,
    pub h: usize,
}

impl Window {
    pub fn whole(img: &Image) -> Window {
        Window { x: 0, y: 0, w: img.w, h: img.h }
    }
    pub fn long_edge(&self) -> usize {
        self.w.max(self.h)
    }
    /// The frame as fractions of this image, for the stages that place
    /// things in the frame (local filters): None when the image is all of it.
    pub fn frame(&self, img: &Image) -> Option<Rect> {
        if self.x == 0 && self.y == 0 && self.w == img.w && self.h == img.h {
            return None;
        }
        let (iw, ih) = (img.w as f32, img.h as f32);
        Some((-(self.x as f32) / iw, -(self.y as f32) / ih, self.w as f32 / iw, self.h as f32 / ih))
    }
}

/// Everything the user chose.  `None` means "decide it automatically".
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub framing: Framing,
    pub exposure_rect: Option<Rect>,
    pub exposure_bias: f32,
    pub wb_rect: Option<Rect>,
    pub temperature: f32,
    pub tint: f32,
    pub vibrance: f32,
    /// Tone zones, -1..1 each, riding on top of `exposure_bias`.
    pub shadows: f32,
    pub midtones: f32,
    pub highlights: f32,
    /// How hard to pull a soft frame back, 0..1. Left at zero unless the
    /// frame was measured soft and the photographer asked for it.
    pub refocus: f32,
    /// Local contrast, -1..1: how much more or less of the fine structure the
    /// tone map keeps than it would by itself. Zero is what it decided.
    pub clarity: f32,
    /// Haze taken out (up to 1) or put in (down to -1); see `dehaze`.
    pub dehaze: f32,
    /// Noise reduction, -1..1, on top of the amount measured for this frame.
    /// Zero is the measured amount; -1 turns it off, 1 is as much as it goes.
    pub denoise: f32,
    /// Graduated and radial filters, in fractions of the framed picture.
    pub filters: Vec<crate::local::Filter>,
    /// Healed spots, in fractions of the framed picture.
    pub spots: Vec<crate::local::Spot>,
    pub preset: String,
    /// The grade: a curve on all three channels and one each on red, green and
    /// blue.
    pub curves: curve::Stack,
    /// Eight hue bands, each with a hue, a saturation and a lightness. What
    /// curves cannot do: pick out one colour and leave the rest.
    pub mixer: crate::mixer::Mixer,
    /// Colour grading wheels; see `wheels.rs`.
    pub wheels: crate::wheels::Wheels,
    /// What skin looks like here, and how much of vibrance and the wheels to
    /// keep off it, 0..1.
    pub skin: Skin,
    pub skin_protect: f32,
    /// How much of the loaded 3D table to apply, 0..1.
    pub lut: f32,
    /// The three things a curve cannot do, each 0..1. See `effects.rs`.
    pub monochrome: f32,
    pub vignette: f32,
    pub grain: f32,
    /// The lens to correct for: empty to find it from the file, "camera" for
    /// the corrections the camera wrote, or a lens's model in the database.
    pub lens: String,
    pub enabled: HashMap<String, bool>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            framing: Framing::default(),
            exposure_rect: None,
            exposure_bias: 0.0,
            wb_rect: None,
            temperature: 0.0,
            tint: 0.0,
            vibrance: 0.0,
            shadows: 0.0,
            midtones: 0.0,
            highlights: 0.0,
            refocus: 0.0,
            clarity: 0.0,
            dehaze: 0.0,
            denoise: 0.0,
            filters: Vec::new(),
            spots: Vec::new(),
            preset: "natural".into(),
            curves: curve::Stack::identity(),
            mixer: crate::mixer::Mixer::default(),
            wheels: crate::wheels::Wheels::default(),
            skin: Skin::default(),
            skin_protect: SKIN_PROTECT,
            lut: 0.0,
            monochrome: 0.0,
            vignette: 0.0,
            grain: 0.0,
            lens: String::new(),
            enabled: HashMap::new(),
        }
    }
}

impl Settings {
    pub fn on(&self, key: &str) -> bool {
        *self.enabled.get(key).unwrap_or(&true)
    }
    pub fn preset_obj(&self) -> Preset {
        preset_by_name(&self.preset)
    }

    pub fn from_json(v: &Value) -> Settings {
        let mut s = Settings::default();
        let obj = match v.as_object() {
            Some(o) => o,
            None => return s,
        };
        let f = |k: &str| obj.get(k).and_then(|x| x.as_f64()).map(|x| x as f32);
        s.exposure_rect = obj.get("exposure_rect").and_then(rect_of);
        s.wb_rect = obj.get("wb_rect").and_then(rect_of);
        s.exposure_bias = f("exposure_bias").unwrap_or(0.0);
        s.temperature = f("temperature").unwrap_or(0.0);
        s.tint = f("tint").unwrap_or(0.0);
        s.vibrance = f("vibrance").unwrap_or(0.0);
        s.shadows = f("shadows").unwrap_or(0.0).clamp(-1.0, 1.0);
        s.midtones = f("midtones").unwrap_or(0.0).clamp(-1.0, 1.0);
        s.highlights = f("highlights").unwrap_or(0.0).clamp(-1.0, 1.0);
        s.refocus = f("refocus").unwrap_or(0.0).clamp(0.0, 1.0);
        s.clarity = f("clarity").unwrap_or(0.0).clamp(-1.0, 1.0);
        s.dehaze = f("dehaze").unwrap_or(0.0).clamp(-1.0, 1.0);
        s.denoise = f("denoise").unwrap_or(0.0).clamp(-1.0, 1.0);
        s.filters = crate::local::filters_from_json(obj.get("filters"));
        s.spots = crate::local::spots_from_json(obj.get("spots"));
        if let Some(p) = obj.get("preset").and_then(|x| x.as_str()) {
            s.preset = p.to_string();
        }
        if let Some(l) = obj.get("lens").and_then(|x| x.as_str()) {
            s.lens = l.to_string();
        }
        s.curves = curve::Stack::from_json(obj.get("curves"));
        s.mixer = crate::mixer::Mixer::from_json(obj.get("mixer"));
        s.wheels = crate::wheels::Wheels::from_json(obj.get("wheels"));
        s.skin = Skin::from_json(obj.get("skin"));
        s.skin_protect = f("skin_protect").unwrap_or(SKIN_PROTECT).clamp(0.0, 1.0);
        s.lut = f("lut").unwrap_or(0.0).clamp(0.0, 1.0);
        s.monochrome = f("monochrome").unwrap_or(0.0).clamp(0.0, 1.0);
        s.vignette = f("vignette").unwrap_or(0.0).clamp(0.0, 1.0);
        s.grain = f("grain").unwrap_or(0.0).clamp(0.0, 1.0);
        if let Some(fr) = obj.get("framing").and_then(|x| x.as_object()) {
            let g = |k: &str| fr.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
            s.framing.angle = g("angle");
            s.framing.perspective_v = g("perspective_v");
            s.framing.perspective_h = g("perspective_h");
            s.framing.auto_fit = fr.get("auto_fit").and_then(|x| x.as_bool()).unwrap_or(true);
            s.framing.crop = fr.get("crop").and_then(rect_of);
            s.framing.within = fr.get("within").and_then(rect_of);
        }
        if let Some(en) = obj.get("enabled").and_then(|x| x.as_object()) {
            for (k, v) in en {
                if let Some(b) = v.as_bool() {
                    s.enabled.insert(k.clone(), b);
                }
            }
        }
        s
    }
}

/// A rectangle sent as `[x0, y0, x1, y1]`; anything shorter is no rectangle.
fn rect_of(v: &Value) -> Option<Rect> {
    let a = v.as_array()?;
    if a.len() < 4 {
        return None;
    }
    let g = |i: usize| a[i].as_f64().unwrap_or(0.0) as f32;
    Some((g(0), g(1), g(2), g(3)))
}

/// What skin looks like in this photograph, so the stages that move colour
/// can leave faces alone: an Oklab hue and chroma, measured from the faces in
/// the frame (see `skin`), a typical skin until the frame has been looked at,
/// and none once it has and nobody is in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Skin {
    pub hue: f32,
    pub chroma: f32,
    pub source: SkinSource,
}

/// Where the skin being protected comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SkinSource {
    /// Nobody has looked for faces yet: a typical skin, broadly.
    Typical,
    /// Read off this photograph's faces.
    Measured,
    /// Looked for and none found: a landscape's oranges are not skin.
    NoFaces,
}

impl Default for Skin {
    fn default() -> Self {
        let lin = [0.76f32, 0.57, 0.46].map(kit::srgb_decode_scalar);
        let (_, a, b) = kit::rgb_to_oklab_px(lin[0], lin[1], lin[2]);
        Skin { hue: b.atan2(a), chroma: a.hypot(b), source: SkinSource::Typical }
    }
}

impl Skin {
    pub fn from_json(v: Option<&Value>) -> Skin {
        let read = |k: &str| v.and_then(|v| v.get(k)).and_then(|x| x.as_f64()).map(|x| x as f32);
        match (read("hue"), read("chroma")) {
            (Some(hue), Some(chroma)) if chroma > 0.005 =>
                Skin { hue, chroma: chroma.min(0.3), source: SkinSource::Measured },
            _ if read("faces") == Some(0.0) => Skin { source: SkinSource::NoFaces, ..Skin::default() },
            _ => Skin::default(),
        }
    }

    /// How much a colour is this skin, 0..1. A measured skin is a narrower
    /// target than the typical one: it is known, so less has to be guessed.
    pub fn likeness(&self, hue: f32, chroma: f32) -> f32 {
        let mut d = (hue - self.hue).abs();
        while d > std::f32::consts::PI {
            d = (std::f32::consts::TAU - d).abs();
        }
        match self.source {
            SkinSource::NoFaces => return 0.0,
            SkinSource::Typical => return (1.0 - kit::smoothstep(0.25, 0.60, d))
                * (1.0 - kit::smoothstep(0.10, 0.20, chroma)),
            SkinSource::Measured => {}
        }
        let c = self.chroma;
        (1.0 - kit::smoothstep(0.15, 0.40, d))
            * kit::smoothstep(0.25 * c, 0.55 * c, chroma)
            * (1.0 - kit::smoothstep(1.6 * c, 2.6 * c, chroma))
    }
}

// Region sampling
/// Pixels inside a rectangle given in fractions of the kept `frame`, with blown
/// ones dropped.
pub fn sample_rect(img: &Image, rect: Rect, frame: Option<Rect>) -> Option<Vec<[f32; 3]>> {
    let (w, h) = (img.w as f32, img.h as f32);
    let (x, y, rw, rh) = in_frame(rect, frame);
    let x0 = (x.clamp(0.0, 1.0) * w) as usize;
    let y0 = (y.clamp(0.0, 1.0) * h) as usize;
    let x1 = ((x + rw).clamp(0.0, 1.0) * w) as usize;
    let y1 = ((y + rh).clamp(0.0, 1.0) * h) as usize;
    let (x0, x1) = (x0.min(x1), x0.max(x1).max(x0 + 1).min(img.w));
    let (y0, y1) = (y0.min(y1), y0.max(y1).max(y0 + 1).min(img.h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let mut all = Vec::with_capacity((x1 - x0) * (y1 - y0));
    for yy in y0..y1 {
        all.extend_from_slice(&img.px()[yy * img.w + x0..yy * img.w + x1]);
    }
    let keep: Vec<[f32; 3]> =
        all.iter().copied().filter(|px| px[0].max(px[1]).max(px[2]) < 0.99).collect();
    Some(if keep.len() >= 16 { keep } else { all })
}

// Scene-linear stages
/// White balance, on the frame and on its measuring thumbnail alike.
pub fn apply_white_balance(img: &mut Image, thumb: &mut Image, s: &Settings, p: &Preset,
                           frame: Option<Rect>, d: &mut Decisions, frozen: bool,
                           report: &mut Report) {
    if frozen {
        if let Some(gains) = d.wb {
            adapt(img, gains);
        }
        apply_temp_tint(img, thumb, s, report);
        return;
    }
    d.wb = None;
    if !s.on("white_balance") {
        report.skipped("white balance", "switched_off", json!({}));
        apply_temp_tint(img, thumb, s, report);
        return;
    }
    if let Some(patch) = s.wb_rect.and_then(|r| sample_rect(img, r, frame)).filter(|p| p.len() >= 4) {
        let n = patch.len() as f32;
        let mut mean = [0f32; 3];
        for px in &patch {
            for c in 0..3 {
                mean[c] += px[c];
            }
        }
        let mean = mean.map(|m| (m / n).max(EPS));
        let avg = (mean[0] + mean[1] + mean[2]) / 3.0;
        let gains = [avg / mean[0], avg / mean[1], avg / mean[2]];
        let norm = kit::luminance_px(&gains);
        let gains = gains.map(|g| g / norm);
        report.add("white balance", json!({"applied": true, "source": "selection",
            "gains": gains.map(|g| round_to(g, 4)), "patch_px": patch.len()}));
        d.wb = Some(gains);
        adapt(img, gains);
        adapt(thumb, gains);
        apply_temp_tint(img, thumb, s, report);
        return;
    }
    // The tuned preset, not the named one: the capture decides how far the
    // automatic balance may be trusted (see `profile::tune`), and not at all
    // when the camera balanced the shot itself.
    if p.wb_strength <= 0.0 {
        report.skipped("white balance", "camera_balanced", json!({"source": "automatic"}));
        apply_temp_tint(img, thumb, s, report);
        return;
    }
    let (gains, info) = analyze::auto_white_balance(thumb, p.wb_strength, WB_LIMIT_EV,
                                                    p.wb_ceiling);
    let info = with(info, json!({"source": "automatic", "strength": round_to(p.wb_strength, 2)}));
    let applied = info.get("applied").and_then(|v| v.as_bool()).unwrap_or(false);
    report.add("white balance", info);
    if applied {
        d.wb = Some(gains);
        adapt(img, gains);
        adapt(thumb, gains);
    }
    apply_temp_tint(img, thumb, s, report);
}

fn apply_temp_tint(img: &mut Image, thumb: &mut Image, s: &Settings, report: &mut Report) {
    if s.temperature.abs() < 1e-3 && s.tint.abs() < 1e-3 {
        return;
    }
    let gains = temp_tint_gains(s.temperature, s.tint);
    report.add("temp/tint", json!({"applied": true, "temperature": round_to(s.temperature,3),
        "tint": round_to(s.tint,3), "gains": gains.map(|g| round_to(g, 4))}));
    adapt(img, gains);
    adapt(thumb, gains);
}

/// The channel gains a temperature and tint slider ask for, centred so the
/// colour moves and the luminance holds. Local filters use the same ones.
pub fn temp_tint_gains(temperature: f32, tint: f32) -> [f32; 3] {
    let log_gain = [
        0.35 * temperature - 0.125 * tint,
        0.25 * tint,
        -0.35 * temperature - 0.125 * tint,
    ];
    let weighted = kit::luminance_px(&log_gain);
    log_gain.map(|g| (g - weighted).exp2())
}

/// The white balance correction that per-channel `gains` describe, applied as a
/// change of light rather than as three volume knobs.
///
/// A pixel blown in every channel holds no colour to correct: the decoder
/// made it white, and white it stays, at the brightness the correction gives
/// it. Corrected as a colour, a blown sky or sun would take the opposite of
/// the correction's tint.
pub fn adapt(img: &mut Image, gains: [f32; 3]) {
    if gains.iter().all(|g| (g - 1.0).abs() < 1e-6) {
        return;
    }
    let white = [1.0 / gains[0].max(1e-6), 1.0 / gains[1].max(1e-6), 1.0 / gains[2].max(1e-6)];
    let m = kit::bradford_adaptation(white);
    img.px_mut().par_iter_mut().for_each(|px| {
        let blown = kit::smoothstep(0.95, 0.99, px[0].min(px[1]).min(px[2]));
        let out = m.apply(*px);
        let y = kit::luminance_px(&out);
        for c in 0..3 {
            px[c] = out[c] + (y - out[c]) * blown;
        }
    });
}

pub fn apply_exposure(img: &mut Image, thumb: &Image, s: &Settings, p: &Preset,
                      frame: Option<Rect>, d: &mut Decisions, frozen: bool,
                      report: &mut Report) -> f32 {
    let gain = if frozen {
        d.exposure
    } else {
        let (gain, held) = decide_exposure(img, thumb, s, p, frame, report);
        d.held_back = held;
        gain
    };
    d.exposure = gain;
    img.scale(gain);
    gain
}

/// The exposure gain, and how many stops the highlight guard held it back.
fn decide_exposure(img: &Image, thumb: &Image, s: &Settings, p: &Preset, frame: Option<Rect>,
                   report: &mut Report) -> (f32, f32) {
    if !s.on("exposure") {
        report.skipped("exposure", "switched_off", json!({}));
        return (s.exposure_bias.exp2(), 0.0);
    }
    if let Some(patch) = s.exposure_rect.and_then(|r| sample_rect(img, r, frame)) {
        // Geometric mean: a few bright specks in the selection should not
        // drag the whole frame down.
        let log_sum: f64 = patch
            .iter()
            .map(|px| kit::luminance_px(px).max(EPS).log2() as f64)
            .sum();
        let level = ((log_sum / patch.len() as f64) as f32).exp2();
        let gain = (p.target_key / level).clamp(2f32.powi(-6), 2f32.powi(8));
        // What the selection decided, without the photographer's own bias,
        // the same as the automatic path reports it.
        report.add("exposure", json!({"applied": true, "source": "selection",
            "patch_level": round_to(level, 5), "gain_ev": round_to(gain.log2(), 3),
            "bias_ev": round_to(s.exposure_bias, 2)}));
        return (gain * s.exposure_bias.exp2(), 0.0);
    }
    let (mut gain, info) =
        analyze::auto_exposure(thumb, p.target_key, p.exposure_strength, 3.2);
    gain *= s.exposure_bias.exp2();
    let held = info.get("highlight_guard_ev").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
    report.add("exposure", with(info, json!({"source": "automatic",
                                              "bias_ev": round_to(s.exposure_bias, 2)})));
    (gain, held)
}

/// Haze out or in, on the frame and on the thumbnail the tone map measures.
fn apply_dehaze(img: &mut Image, thumb: &mut Image, s: &Settings, long_edge: usize,
                d: &mut Decisions, frozen: bool, report: &mut Report) {
    if s.dehaze.abs() < 1e-3 {
        d.air = None;
        report.skipped("dehaze", "not_asked", json!({}));
        return;
    }
    let air = match (frozen, d.air) {
        (true, Some(air)) => air,
        _ => crate::dehaze::air_light(thumb),
    };
    d.air = Some(air);
    crate::dehaze::apply(img, air, s.dehaze, long_edge);
    if !frozen {
        let edge = thumb.w.max(thumb.h);
        crate::dehaze::apply(thumb, air, s.dehaze, edge);
    }
    report.add("dehaze", json!({"applied": true, "amount": round_to(s.dehaze, 2),
                                "air": air.map(|v| round_to(v, 4))}));
}

/// Compress the scene's range on the low-frequency layer only.
pub fn apply_local_tone_map(img: &mut Image, thumb: &Image, s: &Settings, p: &Preset,
                            long_edge: usize, d: &mut Decisions, frozen: bool,
                            held: Option<&[u8]>, range: Range, report: &mut Report) -> f32 {
    let (mut factor, info) = if frozen {
        (d.tone.0, json!({}))
    } else {
        analyze::auto_tone_compression(thumb, p.comfortable_stops, TONE_FLOOR)
    };
    // Clarity scales the fine-structure layer of this same split.
    let detail_boost = p.detail_boost * (1.0 + 0.6 * s.clarity);
    let info = with(info, json!({"detail_boost": round_to(detail_boost, 3),
                                 "clarity": round_to(s.clarity, 2)}));
    if !s.on("tone_map") {
        d.tone.0 = factor;
        report.skipped("tone mapping", "switched_off", info);
        return 1.0;
    }

    let y = kit::luminance(img);
    let mut log_y = Plane::new(y.w, y.h);
    log_y.d.par_iter_mut().zip(&y.d).for_each(|(l, y)| *l = kit::fast_log2(y.max(1e-5)));
    let radius = ((long_edge as f32 / 45.0).round() as usize).max(8);
    let base = kit::guided_filter(&log_y, &log_y, radius, 0.15, 4);

    // Anchor on the 55th percentile of the base layer, every 4th pixel.
    let mut lift = 0.0;
    let anchor = if frozen {
        d.tone.1
    } else {
        d.lift = (0.0, 0.0, 0.0);
        let mut sample: Vec<f32> = Vec::with_capacity(base.d.len() / 16 + 1);
        for yy in (0..base.h).step_by(4) {
            for xx in (0..base.w).step_by(4) {
                sample.push(base.d[yy * base.w + xx]);
            }
        }
        let q = kit::percentiles(&sample, &[(analyze::CRUSH_BUDGET * 100.0) as f64, 55.0, 99.5,
                                            SHOULDER_FITS_PCT, RELEASE_WIDE_PCT,
                                            OPENING_PCT]);
        let (low, middle, high, bright, wide, dark) = (q[0], q[1], q[2], q[3], q[4], q[5]);
        let mut anchor = middle;
        // The stops the highlight guard held the exposure back are given back
        // to the middle of the frame here, so a room is not left dark for its
        // window: a lift of that much at and below the middle, fading to none
        // at the highlights, which stay where the guard put them. The shadows
        // rise with the middle and no further, so what was black stays black
        // against it; and no more is given than keeps a third of the contrast
        // between the middle and the highlights.
        let held = (d.held_back * p.give_back).clamp(0.0, analyze::MAX_RESCUE_EV);
        if held > 0.0 && high > middle {
            d.lift = (held.min((1.0 - HELD_FLOOR) * (high - middle)), middle, high);
        }
        // Shadows still below the display's floor are lifted the same way:
        // the pivot moves up toward the highlights, so everything below it
        // rises; then, if that is not enough, the compression deepens.
        let need = (analyze::DISPLAY_FLOOR.log2() - low).clamp(0.0, analyze::MAX_RESCUE_EV);
        if need > 0.0 && high > low {
            (anchor, factor) = lift_shadows(low, anchor, high, factor, need);
            lift = (anchor - low) * (1.0 - factor);
        }
        // Compression keeps the order of the base levels, so the percentile of
        // the compressed light is the compressed percentile. A merged bracket's
        // shoulder is fitted to the brightest of it, and an HDR picture's
        // release to the middle, the bright tenth and the brightest.
        let squeezed = |v: f32| anchor + (v - anchor) * factor;
        d.bright = p.keep_highlights.then_some(squeezed(bright));
        let given = if p.keep_highlights { d.lift.0 } else { 0.0 };
        let shown = |v: f32| squeezed(v) + given;
        d.opening = Opening::fitting(shown(middle), shown(dark), unseen_light(p, d.exposure),
                                     p.open_shadows);
        d.release = Release::fitting([middle, wide, bright].map(shown), factor);
        anchor
    };
    d.tone = (factor, anchor);
    let (given, from, to) = d.lift;
    let info = with(info, json!({"compression": round_to(factor, 3),
                                 "shadow_lift_ev": round_to(lift, 2),
                                 "held_back_ev": round_to(d.held_back, 2),
                                 "given_back_ev": round_to(given, 2)}));
    let release = d.release;
    let shoulder = d.bright.and_then(|b| match range {
        Range::Sdr | Range::Wide => Shoulder::fitting(b, range),
        Range::Hdr => Shoulder::fitting(release.apply(b + given), range),
    });
    let info = match shoulder {
        Some(s) => with(info, json!({"shoulder_knee": round_to(s.knee.exp2(), 3),
                                     "shoulder_bend": round_to(s.bend, 3)})),
        None => info,
    };
    report.add("tone mapping", info);
    if factor >= 0.995 && (detail_boost - 1.0).abs() < 1e-3 && given <= 0.0
        && shoulder.is_none() && held.is_none() && d.opening.gain <= 0.0
        && (range != Range::Hdr || release.gain <= 0.0) {
        return factor;
    }
    let ceiling = HeldCeiling::new(range);
    // What the guard held back was for an ordinary screen's white: an HDR one
    // has room for it, so a bracket's highlights get back what its middle does.
    let give_all = range == Range::Hdr && p.keep_highlights;

    img.px_mut().par_iter_mut().enumerate().for_each(|(i, px)| {
        let detail = log_y.d[i] - base.d[i];
        let given_here = if give_all {
            given
        } else if given > 0.0 {
            given * (1.0 - kit::smoothstep(from, to, base.d[i]))
        } else {
            0.0
        };
        let mut level = d.opening.apply(anchor + (base.d[i] - anchor) * factor + given_here, base.d[i]);
        if range == Range::Hdr {
            level = release.apply(level);
        }
        let mut new_log = shoulder.map_or(level, |s| s.apply(level)) + detail * detail_boost;
        // What the dark frames held is rolled off under white here, detail
        // and all, rather than flattened there by the curve after: a street
        // light rides on the detail layer, which the shoulder never sees.
        if let Some(w) = held.map(|h| h[i] as f32 / 255.0).filter(|w| *w > 0.0) {
            let top = (px[0].max(px[1]).max(px[2]).max(EPS)).log2() + new_log - log_y.d[i];
            new_log -= w * (top - ceiling.apply(top));
        }
        let scale = kit::fast_exp2(new_log - log_y.d[i]);
        for v in px.iter_mut() {
            *v *= scale;
        }
    });
    factor
}

/// Where the tone map pivots, and how hard it compresses, to lift shadows at
/// `low` by `need` stops (all in log2 of the base layer): the pivot moves up
/// from `anchor` toward the highlights at `high`, so everything below it
/// rises; if even the highlights are not high enough, the compression
/// deepens.
fn lift_shadows(low: f32, anchor: f32, high: f32, factor: f32, need: f32) -> (f32, f32) {
    let reach = |anchor: f32| (anchor - low) * (1.0 - factor);
    if reach(anchor) >= need {
        return (anchor, factor);
    }
    // The pivot that lifts them exactly that far. Decided on where it falls,
    // not on its lift recomputed, which rounding can put a hair short.
    let wanted = if factor < 0.999 { low + need / (1.0 - factor) } else { f32::INFINITY };
    if wanted <= high {
        return (wanted, factor);
    }
    (high, factor.min(1.0 - need / (high - low)).max(TONE_FLOOR))
}

/// The brightest a channel may be taken by vibrance and saturation, short of
/// white, so that a boosted gradient keeps its steps.
const BOOST_HEADROOM: f32 = 0.97;

/// The most the tone map compresses a scene's range.
const TONE_FLOOR: f32 = 0.45;

/// What the tone map keeps of the contrast between the middle and the
/// highlights when it gives back what the highlight guard held back.
const HELD_FLOOR: f32 = 0.65;

/// The scene light, after exposure, where the HDR curve leaves the ordinary
/// one: about a white sheet of paper's.
const HDR_KNEE: f32 = 0.5;

/// The dark tenth of the frame, which `Opening` is fitted to.
const OPENING_PCT: f64 = 10.0;
/// What a merged bracket's dark tenth is brought to, in scene light after
/// exposure, and the light its opening starts below at most.
const OPENING_TO: f32 = 0.035;
const OPENING_KNEE: f32 = 0.12;
/// The most of their contrast that the deepest shadows give up for it.
const OPENING_MOST: f32 = 0.6;

/// How far under the brightest frame's noise floor (`Preset::bracket_floor`)
/// the opening ends, and how many stops it takes to: what no frame saw is
/// left as dark as it came, rather than lifted as noise.
const UNSEEN_STOPS: f32 = 4.5;
const SEEN_STOPS: f32 = 2.0;

/// The light under which a merged bracket's brightest frame saw nothing, at
/// this exposure.
fn unseen_light(p: &Preset, exposure: f32) -> f32 {
    (p.bracket_floor * exposure).max(1e-12).log2() - UNSEEN_STOPS
}

/// How much of its colour noise an opened shadow has taken out, in full below
/// the first lightness (Oklab) and fading to none at the second.
const OPENED_CHROMA: f32 = 0.9;
const OPENED_BELOW: (f32, f32) = (0.3, 0.5);

/// How a merged bracket's shadows are opened on the tone map's large-scale
/// light, below the middle of the frame: nothing at `knee` (log2), smooth
/// through it, and further down closer together by `gain`, with the detail
/// put back on top like everywhere else.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Opening {
    knee: f32,
    gain: f32,
    /// The scene light (log2, before compression) under which nothing is opened;
    /// in full from `SEEN_STOPS` above it.
    unseen: f32,
}

impl Opening {
    /// For the compressed levels (log2) of the frame's middle and dark tenth.
    fn fitting(middle: f32, dark: f32, unseen: f32, share: f32) -> Opening {
        let knee = middle.min(OPENING_KNEE.log2());
        let gain = bend_to(knee - dark, OPENING_TO.log2() - dark).min(OPENING_MOST);
        Opening { knee, gain: share * gain, unseen }
    }

    #[inline]
    fn apply(&self, level: f32, light: f32) -> f32 {
        if self.gain <= 0.0 || level >= self.knee || light <= self.unseen {
            return level;
        }
        level + bend(self.knee - level, self.gain)
            * kit::smoothstep(self.unseen, self.unseen + SEEN_STOPS, light)
    }
}

/// A bend that starts at nothing and tends to `gain` stops a stop, `x` stops
/// past where it starts.
#[inline]
fn bend(x: f32, gain: f32) -> f32 {
    if x <= 0.0 { 0.0 } else { gain * x * x / (x + 1.0) }
}

/// The gain that bends `x` by `by`.
fn bend_to(x: f32, by: f32) -> f32 {
    if x <= 0.0 || by <= 0.0 { 0.0 } else { by * (x + 1.0) / (x * x) }
}

/// The share of the frame an HDR picture leaves at about white or under: what
/// shines past it is the rest, as it is on the screens people master HDR on.
const RELEASE_WIDE_PCT: f64 = 90.0;
/// Where the release may start, in scene light: the middle of the frame, but
/// never in the deep shadows of a night picture, nor above its whites.
const RELEASE_KNEE: (f32, f32) = (0.07, 0.3);
/// What it brings the brightest light of the frame to, and the bright tenth of
/// it at most: the HDR curve shows 1 at about 1.1, and 1.8 at 2.3.
const RELEASE_TOP: f32 = 2.3;
const RELEASE_WIDE: f32 = 1.1;
/// The most contrast the highlights may have, against the scene's own.
const RELEASE_CONTRAST: f32 = 1.25;

/// How an HDR picture lets go of the compression in the light above the middle
/// of the frame: untouched at `knee` (log2), smooth through it, and past it as
/// far apart as the scene was, or a little further where that leaves the
/// highlights short of what an HDR screen is for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Release {
    knee: f32,
    gain: f32,
}

impl Release {
    /// For the compressed levels (log2) of the frame's middle, its bright tenth
    /// and its brightest light.
    fn fitting([middle, wide, bright]: [f32; 3], factor: f32) -> Release {
        let knee = middle.clamp(RELEASE_KNEE.0.log2(), RELEASE_KNEE.1.log2());
        // The gain that brings a level to a target: any will do under the knee.
        let to = |level: f32, target: f32| {
            if level <= knee { f32::INFINITY } else { bend_to(level - knee, target.log2() - level) }
        };
        let most = RELEASE_CONTRAST / factor.max(0.1) - 1.0;
        let gain = to(bright, RELEASE_TOP).min(to(wide, RELEASE_WIDE)).min(most);
        Release { knee, gain: gain.max(0.0) }
    }

    #[inline]
    fn apply(&self, level: f32) -> f32 {
        level + bend(level - self.knee, self.gain)
    }
}

/// Above this share of the peak, the HDR curve rolls off toward it.
const HDR_ROLL_OFF: f32 = 0.5;

/// The filmic curve for an HDR screen: the same up to the knee, then straight
/// on at the slope it has there, then rolled off toward the peak.
#[inline]
fn curve_hdr(x: f32) -> f32 {
    if x <= HDR_KNEE {
        return curve(x);
    }
    let (knee, slope) = hdr_line();
    let y = knee + slope * (x - HDR_KNEE);
    let from = HDR_ROLL_OFF * kit::HDR_PEAK;
    let room = kit::HDR_PEAK - from;
    if y <= from { y } else { from + room * (y - from) / (room + y - from) }
}

/// Where the straight part of the HDR curve starts, and how steep it is.
#[inline]
fn hdr_line() -> (f32, f32) {
    let knee = curve(HDR_KNEE);
    (knee, filmic_log_slope(HDR_KNEE) * knee / HDR_KNEE)
}

/// The scene level the HDR curve takes to `y`, in its roll-off.
fn curve_hdr_inverse(y: f32) -> f32 {
    let from = HDR_ROLL_OFF * kit::HDR_PEAK;
    let room = kit::HDR_PEAK - from;
    let t = (y - from) / room;
    let (knee, slope) = hdr_line();
    HDR_KNEE + (from + room * t / (1.0 - t) - knee) / slope
}

/// The filmic curve, y = x (A x + B) / (C x² + D x + E).
const FILMIC: [f32; 5] = [2.51, 0.03, 2.43, 0.59, 0.14];

#[inline]
fn curve(x: f32) -> f32 {
    let [a, b, c, d, e] = FILMIC;
    let x = x.max(0.0);
    ((x * (a * x + b)) / (x * (c * x + d) + e)).clamp(0.0, 1.0)
}

/// The curve's log-slope, d ln y / d ln x.
#[inline]
fn filmic_log_slope(x: f32) -> f32 {
    let [a, b, c, d, e] = FILMIC;
    1.0 + a * x / (a * x + b) - x * (2.0 * c * x + d) / (x * (c * x + d) + e)
}

/// How much a curve laid on each channel, as a camera lays its own, would
/// deepen a colour `filmic` has laid it on by its brightest channel: the
/// factor its chroma for its lightness takes. The curve raises each ratio
/// to the brightest channel to its log-slope γ (d ln y / d ln x) there,
/// which widens the spread between the channels for their luminance; that
/// is where a camera's colour gets its depth through the shadows and the
/// middle, and without it they come out a third greyer than the camera's.
/// One where the curve flattens, toward the shoulder (the bleaching there
/// is `filmic`'s), for a grey, and for a colour with a channel below zero,
/// outside sRGB, which has no ratio to raise.
fn filmic_depth(px: [f32; 3]) -> f32 {
    let [a, b, c, d, e] = FILMIC;
    let (top, weakest) = (px[0].max(px[1]).max(px[2]), px[0].min(px[1]).min(px[2]));
    if weakest <= 0.0 || top >= 1.0 || weakest >= top {
        return 1.0;
    }
    // The scene level the curve took to `top`: the positive root of
    // (top C - A) x² + (top D - B) x + top E = 0.
    let (qa, qb, qc) = (top * c - a, top * d - b, top * e);
    let x = (-qb - (qb * qb - 4.0 * qa * qc).max(0.0).sqrt()) / (2.0 * qa);
    let gamma = filmic_log_slope(x);
    if gamma <= 1.0 {
        return 1.0;
    }
    // r^γ = r r^(γ-1), to first order in γ - 1 (at most 0.6 here).
    let steep = px.map(|v| v * (1.0 - (gamma - 1.0) * (1.0 - v / top)));
    let weakest_steep = steep[0].min(steep[1]).min(steep[2]);
    let (y, y_steep) = (kit::luminance_px(&px), kit::luminance_px(&steep));
    ((top - weakest_steep) * y) / ((top - weakest) * y_steep).max(EPS)
}

/// What share of the large-scale light a merged bracket's shoulder brings
/// under `SHOULDER_TOP`.
const SHOULDER_FITS_PCT: f64 = 99.0;
/// Where the shoulder starts, in scene light after exposure: a little above
/// middle grey, so the shadows and midtones stay as the exposure set them.
const SHOULDER_KNEE: f32 = 0.3;
/// Where it brings the bright areas to: the filmic curve shows 1 at about
/// 80 %, which leaves room for the detail riding on them.
const SHOULDER_TOP: f32 = 0.65;

/// The same on an HDR screen: the HDR curve shows 3 at a little over twice
/// white, short of where it starts to roll off.
const HDR_SHOULDER_TOP: f32 = 3.0;

/// A roll-off on the tone map's large-scale light above a knee, for a merged
/// bracket: the exposure is set for the shadows the bright frames held, and
/// this brings down the highlights the dark frames held, with their detail
/// put back on top like everywhere else. In stops, `x` above the knee goes
/// to `x / (1 + bend x)`: untouched at the knee, and smooth through it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shoulder {
    knee: f32,
    bend: f32,
}

impl Shoulder {
    /// The shoulder that brings `bright` (log2) to the top, or none when it
    /// is there already.
    fn fitting(bright: f32, range: Range) -> Option<Shoulder> {
        let (knee, top) = match range {
            Range::Sdr | Range::Wide => (SHOULDER_KNEE.log2(), SHOULDER_TOP.log2()),
            Range::Hdr => (HDR_KNEE.log2(), HDR_SHOULDER_TOP.log2()),
        };
        let (x, t) = (bright - knee, top - knee);
        (x > t).then(|| Shoulder { knee, bend: (x / t - 1.0) / x })
    }

    fn apply(&self, level: f32) -> f32 {
        let x = level - self.knee;
        if x <= 0.0 { level } else { self.knee + x / (1.0 + self.bend * x) }
    }
}

/// Where a merged bracket's frames vouch for a pixel, from its merged value:
/// how far it is below the darkest frame's ceiling (`held`), and above the
/// brightest frame's noise (`seen`), each 0..255. A held pixel must not come
/// out clipped, nor a seen one black: what one of the frames showed, the
/// merge shows too.
#[derive(Clone)]
pub struct Vouched {
    pub w: usize,
    pub held: Vec<u8>,
    pub seen: Vec<u8>,
    /// How far each pixel was clipped, and so how little its colour is to be
    /// trusted: in a merge, by the darkest frame; in a single raw, by its own
    /// sensor (`clipped`), which vouches for nothing else.
    pub clip: Vec<u8>,
}

/// Below this share of the darkest frame's ceiling a merged value was held.
const HELD_BELOW: f32 = 0.95;
/// From this share of the sensor's ceiling a channel's reading is in doubt.
pub(crate) const CLIPPED_FROM: f32 = 0.9;

impl Vouched {
    /// The weights as an image, `[held, seen, clip]`, from a merged frame's own
    /// values (in the darkest frame's light, so 1 is its ceiling) and the
    /// brightest frame's noise floor in them (`Preset::bracket_floor`). An
    /// image, so that it can go through the same lens geometry and framing
    /// as the frame: measured after them, a corrected vignette would have
    /// moved the ceiling.
    pub fn marks(img: &Image, floor: f32) -> Image {
        let mut out = Image::new(img.w, img.h);
        for (m, px) in out.px_mut().iter_mut().zip(img.px()) {
            let top = px[0].max(px[1]).max(px[2]);
            // Fully seen from half the floor: the merge averages the darker
            // frames' readings in, which can leave it a little under what the
            // brightest frame alone saw.
            let clip = kit::smoothstep(HELD_BELOW, 1.0, top);
            *m = [1.0 - clip, kit::smoothstep(0.25 * floor, 0.5 * floor, top), clip];
        }
        out
    }

    /// The marks of a single raw, from how full its sensor was at each pixel.
    pub fn clipped(full: &[f32], w: usize, h: usize) -> Image {
        let mut out = Image::new(w, h);
        for (m, f) in out.px_mut().iter_mut().zip(full) {
            m[2] = kit::smoothstep(CLIPPED_FROM, 1.0, *f);
        }
        out
    }

    /// The weights of a single raw, once its marks have been through the same.
    /// It vouches for nothing: `held` and `seen` are empty.
    pub fn from_clip(clip: &Plane) -> Vouched {
        Vouched { w: clip.w, held: Vec::new(), seen: Vec::new(),
                  clip: clip.d.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8).collect() }
    }

    /// The weights kept, a byte each, once the marks have been through
    /// whatever moves the frame.
    pub fn from_marks(marks: &Image) -> Vouched {
        let weight = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        Vouched {
            w: marks.w,
            held: marks.px().iter().map(|m| weight(m[0])).collect(),
            seen: marks.px().iter().map(|m| weight(m[1])).collect(),
            clip: marks.px().iter().map(|m| weight(m[2])).collect(),
        }
    }

    /// The weights of a piece of the frame, as `Image::crop` cuts it.
    pub fn crop(&self, x: usize, y: usize, w: usize, h: usize) -> Vouched {
        // A single raw's has only its clipping.
        let rows = |v: &[u8]| if v.is_empty() { Vec::new() } else {
            (y..y + h).flat_map(|r| v[r * self.w + x..][..w].iter().copied()).collect()
        };
        Vouched { w, held: rows(&self.held), seen: rows(&self.seen), clip: rows(&self.clip) }
    }

    /// For a merged frame (`Preset::keep_highlights`) straight from the merge,
    /// with no lens correction or framing between; none for any other frame.
    pub fn measure(img: &Image, p: &Preset) -> Option<Vouched> {
        (p.keep_highlights && p.bracket_floor > 0.0)
            .then(|| Vouched::from_marks(&Vouched::marks(img, p.bracket_floor)))
    }

    /// Hold a finished development, display-linear, to what the frames
    /// vouched for: a held pixel's channels under the range's top, a seen pixel's
    /// luminance over black. Both are soft, so that what was already clear of
    /// them barely moves and nothing that was in order turns over.
    pub fn enforce(&self, img: &mut Image, range: Range) -> (usize, usize) {
        let (peak, white) = (range.peak(), range.top_lightness());
        let (mut capped, mut lifted) = (0, 0);
        for (i, px) in img.px_mut().iter_mut().enumerate() {
            let (h, s) = (self.held[i] as f32 / 255.0, self.seen[i] as f32 / 255.0);
            let y = kit::luminance_px(px);
            if s > 0.0 && y < 3.0 * SEEN_FLOOR_Y {
                // (Y⁴ + floor⁴)^¼: the floor at black, the pixel itself well
                // above it. The light it lacks is added to every channel
                // alike, rather than the pixel scaled: that close to black its
                // colour is mostly the sensor's noise, which scaling would
                // bring up with it, magenta and all.
                let m = s * SEEN_FLOOR_Y;
                let target = (y.max(0.0).powi(4) + m.powi(4)).powf(0.25);
                let add = target - y.max(0.0);
                *px = range.to_srgb(range.primaries(*px).map(|v| v.max(0.0) + add));
                lifted += 1;
            }
            let top = px[0].max(px[1]).max(px[2]);
            if h > 0.0 && top > peak * (HELD_TOP_RGB - 0.06) {
                let (mut l, a, b) = kit::rgb_to_oklab_px(px[0], px[1], px[2]);
                // The same on the distance from the top, in lightness.
                let m = h * white * (1.0 - HELD_TOP_RGB.cbrt());
                let x = (white - l).max(0.0);
                l = white - (x.powi(4) + m.powi(4)).powf(0.25);
                // And the colour drawn in until every channel fits under the
                // ceiling, keeping its hue and lightness.
                let limit = peak * (1.0 - h * (1.0 - HELD_TOP_RGB));
                let bounded = |k: f32| {
                    let (r, g, bl) = kit::oklab_to_rgb_px(l, a * k, b * k);
                    range.primaries([r, g, bl])
                };
                let fits = |k: f32| {
                    let [r, g, bl] = bounded(k);
                    r.max(g).max(bl) <= limit
                };
                let mut keep = 1.0;
                if !fits(keep) {
                    let (mut lo, mut hi) = (0.0f32, 1.0f32);
                    for _ in 0..12 {
                        let mid = 0.5 * (lo + hi);
                        if fits(mid) { lo = mid } else { hi = mid }
                    }
                    keep = lo;
                }
                *px = range.to_srgb(bounded(keep).map(|v| v.clamp(0.0, limit)));
                capped += 1;
            }
        }
        (capped, lifted)
    }
}

/// The brightest a held pixel's channels may come out, display-linear: code
/// 253 of 255.
const HELD_TOP_RGB: f32 = 0.98;
/// The darkest a seen pixel's luminance may come out, display-linear: code 10
/// of 255, clear of the 8 that counts as crushed.
const SEEN_FLOOR_Y: f32 = 0.003;

/// Where `filmic` brings a held highlight's brightest channel at most, and how
/// far below that the roll-off toward it starts, in stops.
const HELD_TOP_DISPLAY: f32 = 0.9;
const HELD_KNEE_STOPS: f32 = 1.5;

/// A roll-off, in log2 of the brightest channel, toward the scene level
/// `filmic` shows at `HELD_TOP_DISPLAY`: untouched below the knee, smooth
/// through it, and never reaching the top.
struct HeldCeiling {
    knee: f32,
    room: f32,
}

impl HeldCeiling {
    fn new(range: Range) -> HeldCeiling {
        let x = match range {
            Range::Sdr | Range::Wide => {
                // The scene level the curve takes to the top: the positive root of
                // (t C - A) x² + (t D - B) x + t E = 0.
                let [a, b, c, d, e] = FILMIC;
                let t = HELD_TOP_DISPLAY;
                let (qa, qb, qc) = (t * c - a, t * d - b, t * e);
                (-qb - (qb * qb - 4.0 * qa * qc).sqrt()) / (2.0 * qa)
            }
            Range::Hdr => curve_hdr_inverse(HELD_TOP_DISPLAY * kit::HDR_PEAK),
        };
        let top = x.log2();
        HeldCeiling { knee: top - HELD_KNEE_STOPS, room: HELD_KNEE_STOPS }
    }

    fn apply(&self, level: f32) -> f32 {
        if level <= self.knee {
            level
        } else {
            self.knee + self.room * ((level - self.knee) / self.room).tanh()
        }
    }
}

/// Scene-linear -> display-linear with a filmic shoulder.
pub fn filmic(img: &mut Image) {
    filmic_in(img, Range::Sdr)
}

/// `filmic`, with its colours inside what `range` can show.
fn filmic_in(img: &mut Image, range: Range) {
    img.px_mut().par_iter_mut().for_each(|px| *px = filmic_px(*px, range, curve));
}

/// `filmic`, for an HDR screen. `clip` is how little each pixel's colour is to
/// be trusted (`Vouched::clip`): an ordinary screen's curve bleaches a clipped
/// highlight on its way to white, so one is given no more colour here than
/// that leaves it.
pub fn filmic_hdr(img: &mut Image, clip: Option<&[u8]>) {
    img.px_mut().par_iter_mut().enumerate().for_each(|(i, px)| {
        let out = filmic_px(*px, Range::Hdr, curve_hdr);
        let doubt = clip.map_or(0.0, |c| c[i] as f32 / 255.0);
        // Below where the ordinary curve starts to bleach, the two are one.
        if doubt <= 0.0 && px[0].max(px[1]).max(px[2]) < BLEACHES_FROM {
            *px = out;
            return;
        }
        let ordinary = filmic_px(*px, Range::Sdr, curve);
        let out = if doubt > 0.0 { bleached(out, ordinary, doubt) } else { out };
        *px = no_dimmer(out, ordinary);
    });
}

/// Average what the sensor clipped with what it clipped around it, over five
/// pixels. Where some photosites were full and others not, demosaicing leaves
/// their lattice, two pixels across, in the place of detail no one recorded;
/// an ordinary screen's white hides it and an HDR one shows it. Nothing that
/// was not clipped lends to the average or is changed by it.
pub fn smooth_clipped(img: &mut Image, clip: &[u8]) {
    const TAP: [f32; 5] = [1.0, 4.0, 6.0, 4.0, 1.0];
    let (w, h) = (img.w, img.h);
    // The rows as they were, from two above.
    let mut above: std::collections::VecDeque<Vec<[f32; 3]>> = Default::default();
    for y in 0..h {
        let here = img.px()[y * w..][..w].to_vec();
        for x in 0..w {
            let doubt = clip[y * w + x] as f32 / 255.0;
            if doubt <= 0.0 {
                continue;
            }
            let (mut sum, mut weight) = ([0f32; 3], 0f32);
            for (dy, ty) in TAP.iter().enumerate() {
                let Some(sy) = (y + dy).checked_sub(2).filter(|sy| *sy < h) else { continue };
                for (dx, tx) in TAP.iter().enumerate() {
                    let Some(sx) = (x + dx).checked_sub(2).filter(|sx| *sx < w) else { continue };
                    let k = ty * tx * clip[sy * w + sx] as f32;
                    let px = if sy < y { above[above.len() - (y - sy)][sx] }
                             else if sy == y { here[sx] }
                             else { img.px()[sy * w + sx] };
                    for c in 0..3 {
                        sum[c] += k * px[c];
                    }
                    weight += k;
                }
            }
            let out = &mut img.px_mut()[y * w + x];
            for c in 0..3 {
                out[c] += (sum[c] / weight - out[c]) * doubt;
            }
        }
        above.push_back(here);
        if above.len() > 2 {
            above.pop_front();
        }
    }
}

/// The scene level below which `filmic` bleaches nothing: its curve is under
/// 0.55 there.
const BLEACHES_FROM: f32 = 0.4;

/// `px`, at the lightness of `least` if it has less: bleaching a bright
/// saturated colour gives it light its own hue does not have, and an HDR
/// picture is not to be dimmer than the ordinary one for keeping the hue.
fn no_dimmer(px: [f32; 3], least: [f32; 3]) -> [f32; 3] {
    // Not luminance, which a channel below zero makes too little of.
    let lightness = |p: [f32; 3]| kit::rgb_to_oklab_px(p[0], p[1], p[2]).0;
    let (l, want) = (lightness(px), lightness(least));
    if l <= EPS || l >= want {
        return px;
    }
    let top = px[0].max(px[1]).max(px[2]);
    px.map(|v| v * (want / l).powi(3).min(kit::HDR_PEAK / top.max(EPS)))
}

/// `px` with its chroma, for its lightness, brought down to `to`'s, by `share`.
fn bleached(px: [f32; 3], to: [f32; 3], share: f32) -> [f32; 3] {
    let (l, a, b) = kit::rgb_to_oklab_px(px[0], px[1], px[2]);
    let (lt, at, bt) = kit::rgb_to_oklab_px(to[0], to[1], to[2]);
    let (chroma, want) = (a.hypot(b) / l.max(EPS), at.hypot(bt) / lt.max(EPS));
    if want >= chroma {
        return px;
    }
    let keep = 1.0 + (want / chroma - 1.0) * share;
    let (r, g, bl) = kit::oklab_to_rgb_px(l, a * keep, b * keep);
    [r, g, bl]
}

#[inline(always)]
fn filmic_px(px: [f32; 3], range: Range, tone: impl Fn(f32) -> f32) -> [f32; 3] {
    let peak = range.peak();
    // Scaled by the brightest channel, not by luminance: a saturated colour
    // has little luminance for its brightest channel, so a ratio taken from
    // luminance sends that channel past white, where it clips flat.
    let norm = px[0].max(px[1]).max(px[2]).max(EPS);
    let ty = tone(norm);
    let w = kit::smoothstep(0.55 * peak, peak, ty);
    let hue_preserving = [px[0] * (ty / norm), px[1] * (ty / norm), px[2] * (ty / norm)];
    let mut out = hue_preserving;
    if w > 0.0 {
        for c in 0..3 {
            out[c] = hue_preserving[c] * (1.0 - w) + tone(px[c]) * w;
        }
        // Keep the per-channel curve's lightness and chroma (it bleaches
        // bright colours toward white) but the hue-preserving curve's hue.
        let (_, a0, b0) = kit::rgb_to_oklab_px(hue_preserving[0], hue_preserving[1],
                                               hue_preserving[2]);
        let c0 = a0.hypot(b0);
        if c0 > 1e-4 {
            let (l, a, b) = kit::rgb_to_oklab_px(out[0], out[1], out[2]);
            let chroma = a.hypot(b);
            let at = |k: f32| {
                let (r, g, bl) = kit::oklab_to_rgb_px(l, a0 / c0 * chroma * k,
                                                      b0 / c0 * chroma * k);
                [r, g, bl]
            };
            let fits = |c: [f32; 3]| range.holds(c, 1e-4);
            out = at(1.0);
            // Turned back to the hue it should have, a colour near white
            // can land outside the gamut: take its chroma down until it
            // fits, keeping its lightness and its hue.
            if !fits(out) {
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..10 {
                    let mid = 0.5 * (lo + hi);
                    if fits(at(mid)) { lo = mid } else { hi = mid }
                }
                out = at(lo);
            }
        }
    }
    // Nothing the curve makes is past the top; below black stays loose, for
    // the gamut mapping at the end to deal with.
    out.map(|v| v.clamp(-1.0, peak))
}

// Perceptual stages (Oklab)
/// Steps in the contrast curve's per-render table.
const CURVE_STEPS: usize = 4096;

/// Smooth contrast curve anchored at the image's own midtone.
///
/// Midtone contrast only: the bend fades out toward black and white, so the
/// curve leaves both ends at their own slope instead of pressing shadows into
/// black and highlights into white.
pub fn s_curve(x: f32, amount: f32, pivot: f32) -> f32 {
    if amount <= 1e-3 {
        return x;
    }
    let g = (0.5f32).ln() / pivot.clamp(0.1, 0.9).ln();
    let t = x.clamp(0.0, 1.0).powf(g);
    let bend = (kit::smoothstep(0.0, 1.0, t) - t) * 4.0 * t * (1.0 - t);
    let y = (t + amount * bend).clamp(0.0, 1.0).powf(1.0 / g);
    // The bend fades toward black in `t`, but a low pivot stretches the
    // shadows out in `t`, and a deep shadow could lose a stop and a half. On
    // the dark side, the darkening also fades out in lightness itself.
    if y < x { x + (y - x) * kit::smoothstep(0.0, SHADOW_FADE, x) } else { y }
}

/// The lightness below which the contrast curve's darkening fades out.
const SHADOW_FADE: f32 = 0.25;

/// The most any one tone zone may move a lightness.
pub const ZONE_RANGE: f32 = 0.14;

/// How strongly each slider owns a given display lightness.
#[inline]
fn zone_weights(l: f32) -> (f32, f32, f32) {
    let shadow = 1.0 - kit::smoothstep(0.0, 0.5, l);
    let highlight = kit::smoothstep(0.5, 1.0, l);
    (shadow, 1.0 - shadow - highlight, highlight)
}

/// Shift one lightness by the three zone sliders.
#[inline]
pub fn apply_zones(l: f32, shadows: f32, midtones: f32, highlights: f32) -> f32 {
    apply_zones_to(l, shadows, midtones, highlights, 1.0)
}

/// `apply_zones`, up to the lightness `top`.
#[inline]
fn apply_zones_to(l: f32, shadows: f32, midtones: f32, highlights: f32, top: f32) -> f32 {
    if shadows == 0.0 && midtones == 0.0 && highlights == 0.0 {
        return l;
    }
    let (ws, wm, wh) = zone_weights(l);
    (l + ZONE_RANGE * (shadows * ws + midtones * wm + highlights * wh)).clamp(0.0, top)
}

/// The part of a plane the estimators look at, at no more than 1024 pixels
/// on its long edge.
fn measured(p: &Plane, stats_rect: Option<Rect>) -> Plane {
    let view = stats_view_plane(p, stats_rect);
    let scale = (1024.0 / view.w.max(view.h) as f32).min(1.0);
    kit::resize_plane(&view, ((view.w as f32 * scale) as usize).max(1),
                      ((view.h as f32 * scale) as usize).max(1))
}

/// Why a noise reduction pass did not run.
fn denoise_skipped(on: bool, measured: f32) -> &'static str {
    if !on { "switched_off" } else if measured > 0.01 { "turned_down" } else { "clean_enough" }
}

/// The hue of purple fringes, 310° in Oklab, as its cosine and sine, and how near
/// it a colour is one of them, from 45° to 20°, as cosines.
const PURPLE_HUE: (f32, f32) = (0.642_788, -0.766_044);
const PURPLE_REACH: (f32, f32) = (0.707_107, 0.939_693);
/// How far around a fringe is looked, a pixel for this many across.
const FRINGE_ACROSS: usize = 350;
/// How much lighter it is around the dark side of an edge, from where a fringe is
/// believed and to where it is in full.
const FRINGE_EDGE: (f32, f32) = (0.03, 0.10);

/// Take the purple out of fringes: thin, on the dark side of a bright edge, and
/// far more purple than what is around them, which a purple thing is not. How
/// much of the frame it took it from.
fn defringe(lightness: &Plane, a: &mut Plane, b: &mut Plane, long_edge: usize) -> f32 {
    // Less than this is no fringe.
    const LEAST: f32 = 0.02;
    let mut purple = Plane::new(a.w, a.h);
    let any = purple.d.par_iter_mut().zip(&a.d).zip(&b.d).map(|((p, a), b)| {
        let near = a * PURPLE_HUE.0 + b * PURPLE_HUE.1;
        if near > LEAST {
            let chroma = a.hypot(*b);
            *p = chroma * kit::smoothstep(PURPLE_REACH.0, PURPLE_REACH.1, near / chroma);
        }
        *p > LEAST
    }).reduce(|| false, |x, y| x | y);
    if !any {
        return 0.0;
    }
    let radius = (long_edge / FRINGE_ACROSS).max(2);
    // How much of its colour each pixel has over what is around it.
    let mut over = kit::box_blur(&purple, radius);
    let any = over.d.par_iter_mut().zip(&purple.d).map(|(o, p)| {
        // At the edge of a purple thing half of what is around is it.
        let excess = p - 2.0 * *o;
        let is = excess > LEAST;
        *o = if is { (excess / p).min(1.0) } else { 0.0 };
        is
    }).reduce(|| false, |x, y| x | y);
    // Before the next one: a full-size frame has room for few planes.
    drop(purple);
    if !any {
        return 0.0;
    }
    let light = kit::box_blur(lightness, radius);
    let taken: usize = a.d.par_iter_mut().zip(&mut b.d).enumerate()
        .filter(|(i, _)| over.d[*i] > 0.0)
        .map(|(i, (a, b))| {
            let edge = kit::smoothstep(FRINGE_EDGE.0, FRINGE_EDGE.1, light.d[i] - lightness.d[i]);
            let keep = 1.0 - edge * over.d[i];
            *a *= keep;
            *b *= keep;
            usize::from(keep < 0.7)
        })
        .sum();
    taken as f32 / over.d.len().max(1) as f32
}

/// The hue bright blues lean from most, 235° in Oklab, as its cosine and sine.
const BLUE_HUE: (f32, f32) = (-0.573_576, -0.819_152);
/// How far from it they still lean, 50°, as a cosine.
const BLUE_REACH: f32 = 0.642_788;
/// How far they are turned back at most, 8°.
const BLUE_TURN: f32 = 0.139_626;
/// The lightness where the turn starts, and where it is full.
const BLUE_LIGHT: (f32, f32) = (0.4, 0.75);

/// A colour with the lean toward violet taken out of its bright blue. A
/// camera's curve, on every channel, turns a bright blue toward cyan; ours keeps
/// the hue, which leaves skies and water too violet.
#[inline]
fn truer_blue(l: f32, a: f32, b: f32) -> (f32, f32) {
    // How near the hue is, as a cosine: what is nowhere near is left as it is.
    let near = a * BLUE_HUE.0 + b * BLUE_HUE.1;
    if near <= 0.0 || l <= BLUE_LIGHT.0 {
        return (a, b);
    }
    let chroma = (a * a + b * b).sqrt();
    if near <= BLUE_REACH * chroma {
        return (a, b);
    }
    let turn = BLUE_TURN * kit::smoothstep(BLUE_REACH, 1.0, near / chroma)
        * kit::smoothstep(BLUE_LIGHT.0, BLUE_LIGHT.1, l);
    let (sin, cos) = turn.sin_cos();
    (a * cos + b * sin, b * cos - a * sin)
}

/// Levels, contrast, vibrance, denoising and sharpening in Oklab.
pub fn apply_perceptual(img: &Image, s: &Settings, p: &Preset, noise: f32, sharpen_sigma: f32,
                        focus_sigma: f32, render_scale: f32,
                        long_edge: usize, d: &mut Decisions, frozen: bool,
                        report: &mut Report, stats_rect: Option<Rect>, range: Range) -> Image {
    let top_lightness = range.top_lightness();
    let Lab { l: mut lightness, mut a, mut b } = Lab::from_rgb(img);
    let blue = s.on("blue");
    if blue {
        report.add("blues", json!({"applied": true}));
    } else {
        report.skipped("blues", "switched_off", json!({}));
    }
    lightness.d.par_iter_mut().zip(&mut a.d).zip(&mut b.d).for_each(|((l, a), b)| {
        // A colour far enough outside sRGB can have positive luminance and
        // still land below zero lightness here.
        if !(*l > 0.0) {
            (*l, *a, *b) = (0.0, 0.0, 0.0);
        }
        if blue {
            (*a, *b) = truer_blue(*l, *a, *b);
        }
    });

    if s.on("defringe") {
        let share = defringe(&lightness, &mut a, &mut b, long_edge);
        report.add("fringes", json!({"applied": true, "share": round_to(share, 5)}));
    } else {
        report.skipped("fringes", "switched_off", json!({}));
    }

    // Black/white point.
    let levels = if frozen {
        d.levels
    } else {
        let mut peak = Plane::new(img.w, img.h);
        peak.d.par_iter_mut().zip(img.px())
            .for_each(|(v, px)| *v = px[0].max(px[1]).max(px[2]).max(0.0).cbrt());
        let (black, mut white, mut info) =
            analyze::auto_levels(&measured(&lightness, stats_rect),
                                 &measured(&peak, stats_rect), p.levels_strength, 0.15);
        // A merged bracket was shot so that nothing at the top is lost: a
        // white point below one would push its brightest percentile, which
        // the dark frames held, to white. Measured on the preview, it would
        // push still more of the export there, whose peaks are sharper.
        if p.keep_highlights && white < 1.0 {
            white = 1.0;
            info = with(info, json!({"white": 1.0, "white_held": true}));
        }
        let levels_applied = info.get("applied").and_then(|v| v.as_bool()).unwrap_or(false);
        if s.on("levels") && levels_applied {
            report.add("levels", info);
            Some((black, white))
        } else {
            report.skipped("levels", if !s.on("levels") { "switched_off" } else { "not_needed" },
                           info);
            None
        }
    };
    d.levels = levels;
    let mut light_new = Plane::new(img.w, img.h);
    if let Some((black, white)) = levels {
        light_new.d.par_iter_mut().zip(&lightness.d)
            .for_each(|(v, l)| *v = analyze::levels(*l, black, white, top_lightness));
    } else {
        light_new.d.copy_from_slice(&lightness.d);
    }

    // Contrast.
    let (amount, pivot) = if frozen {
        d.contrast
    } else {
        let (amount, pivot, info) = analyze::auto_contrast(&measured(&light_new, stats_rect), 0.20,
                                                           p.contrast_amount);
        if s.on("contrast") {
            report.add("contrast", info);
        } else {
            report.skipped("contrast", "switched_off", info);
        }
        (amount, pivot)
    };
    d.contrast = (amount, pivot);
    if s.on("contrast") {
        // Tabulated: the curve costs two `powf` per evaluation.
        let table: Vec<f32> = (0..=CURVE_STEPS + 1)
            .map(|i| s_curve((i as f32 / CURVE_STEPS as f32).min(1.0), amount, pivot))
            .collect();
        light_new.d.par_iter_mut().zip(img.px()).for_each(|(v, px)| {
            // The bend is gone by white, and there is none past it.
            if *v > 1.0 {
                return;
            }
            let f = v.clamp(0.0, 1.0) * CURVE_STEPS as f32;
            let j = f as usize;
            let curved = table[j] + (table[j + 1] - table[j]) * (f - j as f32);
            // Brightening a colour whose brightest channel is already near the
            // top would take it out of the gamut, where the mapping at the end
            // presses it flat: a bright saturated gradient would lose its
            // steps. The lift fades out there; darkening is always kept.
            let room = 1.0 - kit::smoothstep(0.85, 1.0, px[0].max(px[1]).max(px[2]) / range.peak());
            *v = if curved > *v { *v + (curved - *v) * room } else { curved };
        });
    }

    // Tone zones.
    // The user's own shadows/midtones/highlights, on top of whatever the
    // automatic curve decided.
    if s.shadows != 0.0 || s.midtones != 0.0 || s.highlights != 0.0 {
        light_new.d.par_iter_mut().for_each(|l| {
            *l = apply_zones_to(*l, s.shadows, s.midtones, s.highlights, top_lightness);
        });
        report.add("tone zones", json!({"applied": true,
            "shadows": round_to(s.shadows, 3), "midtones": round_to(s.midtones, 3),
            "highlights": round_to(s.highlights, 3),
            "range": round_to(ZONE_RANGE, 3)}));
    } else {
        report.skipped("tone zones", "not_needed", json!({}));
    }

    // Scale chroma with the lightness change, or lifted shadows go grey. Partly
    // on the way up, so a lift does not oversaturate; fully on the way down,
    // or a darkened region keeps its chroma and reads more saturated (and any
    // tint in it stronger) than before.
    a.d.par_iter_mut().zip(&mut b.d).zip(&light_new.d).zip(&lightness.d)
        .for_each(|(((a, b), new), old)| {
            let ratio = (new.max(0.0) + 1e-3) / (old.max(0.0) + 1e-3);
            let exponent = if ratio < 1.0 { 1.0 } else { 0.35 };
            let comp = kit::fast_exp2(exponent * kit::fast_log2(ratio)).clamp(0.25, 1.8);
            *a *= comp;
            *b *= comp;
        });
    drop(lightness);

    // Colour noise. The slider moves the measured amount rather than
    // replacing it.
    let auto_chroma = if p.denoise { ((noise - 0.18) / 0.5).clamp(0.0, 1.0) * 0.85 } else { 0.0 };
    let chroma_blend = with_user(auto_chroma, s.denoise, 0.95);
    // Opened shadows bring their colour noise up with them, clean frame or not.
    let opened = if p.denoise { with_user(OPENED_CHROMA, s.denoise, 0.95) } else { 0.0 };
    let more = (opened - chroma_blend).max(0.0) * d.opening.gain / OPENING_MOST;
    if s.on("denoise_chroma") && chroma_blend.max(more) > 0.01 {
        let radius = ((long_edge as f32 / 350.0).round() as usize).max(3);
        let [fa, fb] = kit::guided_filter_each(&light_new, [&a, &b], radius, 4e-4, 2);
        let (dark, light) = OPENED_BELOW;
        a.d.par_iter_mut().zip(&mut b.d).enumerate().for_each(|(i, (a, b))| {
            let blend = if more > 0.0 {
                chroma_blend + more * (1.0 - kit::smoothstep(dark, light, light_new.d[i]))
            } else {
                chroma_blend
            };
            *a = *a * (1.0 - blend) + fa.d[i] * blend;
            *b = *b * (1.0 - blend) + fb.d[i] * blend;
        });
        report.add("colour noise",
            json!({"applied": true, "radius": radius, "blend": round_to(chroma_blend, 3),
                   "opened": round_to(more, 3), "measured": round_to(auto_chroma, 3), "user": round_to(s.denoise, 2)}));
    } else {
        report.skipped("colour noise", denoise_skipped(s.on("denoise_chroma"), auto_chroma),
                       json!({"noise": round_to(noise, 3)}));
    }

    // Luminance noise. The slider may go further than the automation does
    // on its own (0.85 against 0.55): only a person can judge the texture lost.
    let auto_luma = if p.denoise { ((noise - 0.30) / 0.6).clamp(0.0, 1.0) * 0.55 } else { 0.0 };
    let luma_blend = with_user(auto_luma, s.denoise, 0.85);
    if s.on("denoise_luma") && luma_blend > 0.01 {
        let radius = ((long_edge as f32 / 900.0).round() as usize).max(2);
        let blend = luma_blend;
        let fl = kit::guided_filter(&light_new, &light_new, radius, 2.5e-4, 2);
        light_new.d.par_iter_mut().zip(&fl.d).for_each(|(l, f)| *l = *l * (1.0 - blend) + f * blend);
        report.add("luminance noise",
            json!({"applied": true, "radius": radius, "blend": round_to(blend, 3),
                   "measured": round_to(auto_luma, 3), "user": round_to(s.denoise, 2)}));
    } else {
        report.skipped("luminance noise", denoise_skipped(s.on("denoise_luma"), auto_luma),
                       json!({"noise": round_to(noise, 3)}));
    }

    // Vibrance.
    let mut chroma = Plane::new(img.w, img.h);
    chroma.d.par_iter_mut().zip(&a.d).zip(&b.d).for_each(|((c, a), b)| *c = a.hypot(*b));
    let boost = if frozen { d.vibrance } else {
    let (mut boost, info) = analyze::auto_vibrance(
        &measured(&chroma, stats_rect),
        &measured(&light_new, stats_rect),
        p.target_chroma,
        p.max_boost,
    );
    // Chroma noise rides up with the colour.
    let restraint = (1.0 - 0.6 * noise).clamp(0.3, 1.0);
    boost = 1.0 + (boost - 1.0) * restraint;
    boost = (boost * (1.0 + 0.55 * s.vibrance)).clamp(0.45, 2.4);
    let info = with(info, json!({"noise_restraint": round_to(restraint, 3),
                                 "user": round_to(s.vibrance, 3),
                                 "final_boost": round_to(boost, 3)}));
    if !s.on("vibrance") {
        report.skipped("vibrance", "switched_off", info);
        boost = 1.0;
    } else {
        report.add("vibrance", info);
    }
    boost
    };
    d.vibrance = boost;
    // The look's own saturation, on every colour; switched off with vibrance.
    let saturation = if s.on("vibrance") { p.saturation } else { 1.0 };
    {
        a.d.par_iter_mut().zip(&mut b.d).enumerate().for_each(|(i, (a, b))| {
            let c = chroma.d[i];
            let hue = kit::fast_atan2(*b, *a);
            // Vibrance lifts what is muted and leaves what is already vivid.
            let muted = 1.0 - kit::smoothstep(0.10, 0.30, c);
            // Neither touches what is meant to be neutral (its colour is a
            // white balance error), nor what is nearly white, where there is
            // no room left in the gamut, nor skin, as far as it is protected.
            let room = kit::smoothstep(0.5 * analyze::NEUTRAL_CHROMA,
                                       2.0 * analyze::NEUTRAL_CHROMA, c)
                * (1.0 - kit::smoothstep(0.85, 0.97, light_new.d[i] / top_lightness))
                * (1.0 - s.skin_protect * s.skin.likeness(hue, c));
            // The curve's own depth, before levels and contrast moved the
            // colour, on every colour.
            let depth = filmic_depth(img.px()[i]);
            let mut gain = (1.0 + ((boost - 1.0) * muted + (saturation - 1.0)) * room) * depth;
            // Never to the gamut's edge: the mapping at the end would press the
            // colour onto it, and a bright saturated gradient would come out
            // flat there. Only as far as leaves a little room, and not at all
            // for a colour already that close.
            if gain > 1.0 {
                let l = light_new.d[i];
                let fits = |g: f32| {
                    let (r, gg, bl) = kit::oklab_to_rgb_px(l, *a * g, *b * g);
                    let [r, gg, bl] = range.primaries([r, gg, bl]);
                    r.min(gg).min(bl) >= 0.0 && r.max(gg).max(bl) <= BOOST_HEADROOM * range.peak()
                };
                if !fits(gain) {
                    let (mut lo, mut hi) = (1.0f32, gain);
                    if !fits(lo) {
                        hi = lo;
                    }
                    for _ in 0..8 {
                        let mid = 0.5 * (lo + hi);
                        if fits(mid) { lo = mid } else { hi = mid }
                    }
                    gain = lo;
                }
            }
            *a *= gain;
            *b *= gain;
        });
    }
    drop(chroma);

    // Focus recovery, before sharpening.
    if s.refocus > 0.0 && s.on("refocus") && focus_sigma > 0.0 {
        let iterations = recover_focus(&mut light_new, focus_sigma, s.refocus, noise,
                                       top_lightness);
        report.add("focus recovery", json!({"applied": true,
            "sigma_px": round_to(focus_sigma, 2), "amount": round_to(s.refocus, 2),
            "iterations": iterations}));
    } else {
        let reason = if !s.on("refocus") { "switched_off" }
                     else if focus_sigma <= 0.0 { "sharp_enough" }
                     else { "not_asked" };
        report.skipped("focus recovery", reason, json!({}));
    }

    // Sharpening.
    let amount = p.sharpen * (1.0 - 0.75 * noise) * output_sharpening(render_scale);
    if s.on("sharpen") && amount > 0.02 {
        let blurred = kit::gaussian_blur(&light_new, sharpen_sigma);
        let floor = 0.004 + 0.02 * noise;
        light_new.d.par_iter_mut().zip(&blurred.d).for_each(|(l, blurred)| {
            let mut detail = *l - blurred;
            detail *= kit::smoothstep(floor, floor * 3.0, detail.abs());
            *l = (*l + (detail * amount).clamp(-0.07, 0.07)).clamp(0.0, top_lightness);
        });
        report.add("sharpening", json!({"applied": true, "amount": round_to(amount, 3),
            "radius_px": round_to(sharpen_sigma, 2), "noise_floor": round_to(floor, 4)}));
    } else {
        let reason = if !s.on("sharpen") { "switched_off" } else { "too_noisy" };
        report.skipped("sharpening", reason, json!({"noise": round_to(noise, 3)}));
    }

    kit::to_gamut_in(range, &light_new, &a, &b)
}

/// How much more a picture is sharpened than the full-size one: reducing it
/// softens what is left at its finest.
fn output_sharpening(render_scale: f32) -> f32 {
    1.0 + (REDUCED_SHARPENING - 1.0) * (1.0 - kit::smoothstep(0.5, 1.0, render_scale))
}

const REDUCED_SHARPENING: f32 = 1.3;

/// A measured amount, moved by the photographer's -1..1.
fn with_user(measured: f32, user: f32, ceiling: f32) -> f32 {
    if user < 0.0 {
        measured * (1.0 + user)
    } else {
        measured + (ceiling - measured).max(0.0) * 0.6 * user
    }
}

/// Undo a measured blur, as far as a blur can be undone.
pub fn recover_focus(l: &mut Plane, sigma: f32, amount: f32, noise: f32, top: f32) -> usize {
    // A wide blur needs more rounds than a narrow one, and a noisy frame can
    // afford fewer.
    let rounds = ((2.0 + 3.0 * sigma * amount) * (1.0 - 0.5 * noise)).round()
        .clamp(1.0, 12.0) as usize;
    // Held below one on purpose.
    let step = 0.55 * amount;
    // How far any one pixel may be moved in total.
    let ceiling = (0.10 + 0.14 * amount).min(0.24);
    let guard = 0.004 + 0.02 * noise;

    let original = l.clone();
    for _ in 0..rounds {
        let blurred = kit::gaussian_blur(l, sigma);
        l.d.par_iter_mut().zip(&original.d).zip(&blurred.d).for_each(|((l, original), blurred)| {
            let residual = original - blurred;
            // Where the frame disagrees with its own blur by less than its
            // noise, the disagreement is the noise. Leave it alone.
            let live = residual * kit::smoothstep(guard, guard * 3.0, residual.abs());
            let moved = (*l + step * live - original).clamp(-ceiling, ceiling);
            *l = (original + moved).clamp(0.0, top);
        });
    }
    rounds
}

// Entry point
/// Where each stage sits along the run, for the progress bar.  Stage *codes*,
/// not sentences: the interface names them in its own language.
pub const STAGE_MARKS: [(f32, &str); 7] = [
    (0.00, "white_balance"),
    (0.07, "exposure"),
    (0.11, "noise"),
    (0.15, "tone_map"),
    (0.27, "tone_curve"),
    (0.40, "perceptual"),
    (1.00, "done"),
];

pub struct ProcessArgs<'a> {
    pub iso: f32,
    pub sharpen_sigma: f32,
    pub noise_prior: f32,
    pub stats_rect: Option<Rect>,
    /// This render's long edge over the full frame's: 1 for an export.
    pub render_scale: f32,
    pub preset: Preset,
    /// The noise floor measured once at full resolution.
    pub native_noise_floor: f32,
    /// The blur `analyze::focus_width` measured, in pixels of the *rendered*
    /// frame.
    pub focus_sigma: f32,
    /// Where this image sits in the frame; the whole of it, except for a
    /// piece developed on its own (`Development::render_region`).
    pub window: Window,
    /// Decisions to apply rather than make; see `Decisions`.
    pub decided: Option<Decisions>,
    /// The sky and subject masks the filters may follow, over the framed picture.
    pub masks: &'a crate::masks::Masks,
    /// For a merged bracket, `Vouched::marks` taken before the lens and the
    /// framing and put through them with the frame; measured on the frame
    /// itself when none are given.
    pub vouched: Option<Vouched>,
    /// What the picture is developed for. An HDR picture is given what was
    /// decided for the ordinary one, so that the two are one photograph.
    pub range: Range,
    pub progress: Option<&'a mut dyn FnMut(f32, &str)>,
}

/// Linear scene-referred RGB -> display-referred linear sRGB in the range
/// asked for ([0,1], but for HDR), with what was decided along the way.
pub fn process(mut img: Image, settings: &Settings, args: ProcessArgs, report: &mut Report)
               -> (Image, Decisions) {
    let p = args.preset;
    let frozen = args.decided.is_some();
    let mut d = args.decided.unwrap_or_default();
    let long_edge = args.window.long_edge();
    let frame = args.stats_rect.or(args.window.frame(&img));
    // Healing before anything is measured; see `local`.
    crate::local::heal(&mut img, &settings.spots, frame);
    report.add("healing", json!({"spots": settings.spots.len()}));
    let mut progress = args.progress;
    let mut mark = 0usize;
    let step = |progress: &mut Option<&mut dyn FnMut(f32, &str)>, mark: &mut usize| {
        if let Some(cb) = progress {
            let (f, code) = STAGE_MARKS[*mark];
            cb(f, code);
        }
        *mark += 1;
    };

    let measure = |img: &Image, rect: Option<Rect>| kit::thumbnail(&stats_view_img(img, rect), 1024);
    let range = args.range;
    let vouched = match args.vouched {
        Some(v) => Some(v),
        None => Vouched::measure(&img, &p),
    };

    step(&mut progress, &mut mark);
    // One thumbnail for every scene-linear measurement, carried through the
    // same white balance and exposure as the frame (see apply_white_balance).
    let mut thumb = if frozen { Image::new(1, 1) } else { measure(&img, args.stats_rect) };
    apply_white_balance(&mut img, &mut thumb, settings, &p, args.stats_rect, &mut d, frozen,
                        report);
    step(&mut progress, &mut mark);
    let exposure_gain = apply_exposure(&mut img, &thumb, settings, &p, args.stats_rect, &mut d,
                                       frozen, report);
    thumb.scale(exposure_gain);
    step(&mut progress, &mut mark);

    // Noise must be measured at native resolution.
    let (noise, info) = analyze::noise_from_floor(
        args.native_noise_floor * exposure_gain.max(1e-6).sqrt(), args.iso, args.noise_prior);
    report.add("noise", info);

    apply_dehaze(&mut img, &mut thumb, settings, long_edge, &mut d, frozen, report);

    step(&mut progress, &mut mark);
    apply_local_tone_map(&mut img, &thumb, settings, &p, long_edge, &mut d, frozen,
                         vouched.as_ref().map(|v| v.held.as_slice()).filter(|h| !h.is_empty()),
                         range, report);
    // Local filters on the light as it will be shown, before the shoulder
    // rolls it off; see `local` for why not earlier.
    crate::local::apply_filters(&mut img, &settings.filters, frame, args.masks);
    report.add("filters", json!({"count": settings.filters.len()}));
    step(&mut progress, &mut mark);
    match range {
        Range::Sdr | Range::Wide => filmic_in(&mut img, range),
        Range::Hdr => {
            let clip = vouched.as_ref().map(|v| v.clip.as_slice());
            // Reduced, the frame has been averaged already.
            if let Some(clip) = clip.filter(|_| args.render_scale > 0.5) {
                smooth_clipped(&mut img, clip);
            }
            filmic_hdr(&mut img, clip);
        }
    }
    step(&mut progress, &mut mark);
    let mut out = apply_perceptual(&img, settings, &p, noise, args.sharpen_sigma, args.focus_sigma, args.render_scale, long_edge, &mut d, frozen,
                               report, args.stats_rect, range);
    // Part of the tone mapping: with the shadows as they fell, a floor under those a
    // frame saw is an outline round those none did.
    let bounded = settings.on("tone_map");
    if let Some(v) = vouched.as_ref().filter(|v| bounded && !v.held.is_empty()) {
        let (capped, lifted) = v.enforce(&mut out, range);
        report.add("bracket bounds", json!({"capped": capped, "lifted": lifted}));
    }
    step(&mut progress, &mut mark);
    (out, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounds a merged bracket's frames set: a held pixel is brought
    /// under white, a seen one over black, and a pixel clear of both, or one
    /// no frame vouched for, is left exactly as it was.
    #[test]
    fn what_the_frames_vouched_for_is_kept_and_nothing_else_moves() {
        let mut img = Image::new(4, 1);
        img.px_mut().copy_from_slice(&[[1.0, 0.9, 0.2], [0.0002, 0.0001, 0.0003],
                                       [0.3, 0.2, 0.1], [1.0, 1.0, 1.0]]);
        let before = img.clone();
        let v = Vouched { w: 4, held: vec![255, 0, 255, 0], seen: vec![0, 255, 255, 0],
                          clip: vec![0; 4] };
        let (capped, lifted) = v.enforce(&mut img, Range::Sdr);
        assert_eq!((capped, lifted), (1, 1));
        let [held, seen, clear, unvouched] = [0, 1, 2, 3].map(|i| img.px()[i]);
        assert!(held.iter().all(|c| *c <= HELD_TOP_RGB + 1e-4), "{held:?}");
        assert!(held[0] > held[1] && held[1] > held[2], "the colour kept its order: {held:?}");
        assert!(kit::luminance_px(&seen) >= SEEN_FLOOR_Y * 0.999, "{seen:?}");
        let spread = |p: [f32; 3]| p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]);
        assert!((spread(seen) - spread(before.px()[1])).abs() < 1e-6,
                "the noise was lifted, not amplified: {seen:?}");
        assert_eq!(clear, before.px()[2]);
        assert_eq!(unvouched, before.px()[3], "blown in every frame, white it may stay");
        let piece = v.crop(1, 0, 2, 1);
        assert_eq!((piece.held, piece.seen), (vec![0, 255], vec![255, 255]));
    }

    /// The HDR curve is the ordinary one up to its knee, and past it goes on
    /// rising, without a kink, short of the peak.
    #[test]
    fn the_hdr_curve_goes_on_from_the_ordinary_one() {
        assert_eq!(curve_hdr(0.3), curve(0.3));
        let smooth = |f: &dyn Fn(f32) -> f32, at: f32| {
            let slope = |from: f32, to: f32| (f(to) - f(from)) / (to - from);
            let (a, b) = (slope(at - 0.01, at), slope(at, at + 0.01));
            assert!((a - b).abs() < 0.03 * a, "a kink at {at}: {a} then {b}");
        };
        smooth(&curve_hdr, HDR_KNEE);
        let mut last = 0.0;
        for i in 0..4000 {
            let y = curve_hdr(i as f32 * 0.01);
            assert!(y >= last && y <= kit::HDR_PEAK, "{last} then {y}");
            last = y;
        }
    }

    /// Letting go of the compression leaves the middle alone, bends without a
    /// kink, and takes the brightest light to where an HDR screen shows it, but
    /// for a frame that is bright all over, or one with no room for it.
    #[test]
    fn an_hdr_picture_lets_go_of_the_compression_above_the_middle() {
        let dusk = Release::fitting([-3.85, -2.1, -0.57], 0.706);
        assert_eq!(dusk.apply(-5.0), -5.0);
        let (a, b) = ((dusk.apply(dusk.knee) - dusk.apply(dusk.knee - 0.01)) / 0.01,
                      (dusk.apply(dusk.knee + 0.01) - dusk.knee) / 0.01);
        assert!((a - b).abs() < 0.03, "a kink: {a} then {b}");
        assert!((dusk.apply(-0.57).exp2() - RELEASE_TOP).abs() < 0.02);
        // Never more contrast than the bound, over the scene's own.
        for (levels, factor) in [([-3.85, -2.1, -0.57], 0.706), ([-3.0, -1.2, -0.6], 0.675),
                                 ([-5.0, -4.5, -4.0], 0.5)] {
            let r = Release::fitting(levels, factor);
            let slope = (r.apply(9.0) - r.apply(8.9)) / 0.1 * factor;
            assert!(slope <= RELEASE_CONTRAST + 1e-3, "{slope}");
        }
        // A frame that is bright all over keeps nine tenths of it near white.
        let bright = Release::fitting([-1.8, -0.3, 0.1], 0.8);
        assert!(bright.apply(-0.3) <= RELEASE_WIDE.log2() + 1e-3);
        assert_eq!(Release::fitting([-1.0, 0.5, 1.5], 0.8).gain, 0.0, "already there");
    }

    /// A merged bracket's shadows are opened below the middle: in order, without
    /// a kink, to where the dark tenth is wanted, and not what no frame saw, nor
    /// any frame but a bracket's.
    #[test]
    fn a_brackets_shadows_are_opened_but_not_what_it_never_saw() {
        let o = Opening::fitting(-3.85, -5.96, -11.0, 1.0);
        assert_eq!(o.apply(-3.0, -3.0), -3.0, "above the middle");
        let lifted = o.apply(-5.96, -8.3);
        assert!(lifted > -5.96 + 0.8 && lifted <= OPENING_TO.log2() + 1e-3, "{lifted}");
        let mut last = f32::MIN;
        for i in 0..800 {
            let level = -12.0 + i as f32 * 0.01;
            let to = o.apply(level, -4.0);
            assert!(to > last && to >= level, "{level} to {to}, after {last}");
            last = to;
        }
        assert!((o.apply(o.knee - 0.01, -4.0) - o.knee + 0.01).abs() < 1e-3, "a kink");
        assert_eq!(o.apply(-9.0, -11.0), -9.0, "no frame saw it");
        assert_eq!(Opening::fitting(-3.85, -5.96, -11.0, 0.0).apply(-6.0, -6.0), -6.0);
        assert_eq!(Opening::fitting(-3.0, -4.0, -11.0, 1.0).gain, 0.0, "already open");
    }

    /// A full-size picture gets no extra sharpening, and a smaller one more,
    /// without a step between sizes.
    #[test]
    fn a_reduced_picture_is_sharpened_more() {
        assert_eq!(output_sharpening(1.0), 1.0);
        assert_eq!(output_sharpening(0.2), REDUCED_SHARPENING);
        let mut last = output_sharpening(0.0);
        for i in 1..=100 {
            let now = output_sharpening(i as f32 / 100.0);
            assert!(now <= last && last - now < 0.02, "a step at {i}");
            last = now;
        }
    }

    /// A thin purple fringe on the dark side of a bright edge loses its purple,
    /// and a purple thing beside the same edge, or a thin one on grey, does not.
    #[test]
    fn a_purple_fringe_goes_and_a_purple_thing_stays() {
        let (w, h) = (600usize, 80usize);
        let (pa, pb) = (0.15 * PURPLE_HUE.0, 0.15 * PURPLE_HUE.1);
        // Lightness and purple, by column.
        let run = |of: &dyn Fn(usize) -> (f32, bool)| {
            let (mut l, mut a, mut b) = (Plane::new(w, h), Plane::new(w, h), Plane::new(w, h));
            for i in 0..w * h {
                let (light, purple) = of(i % w);
                l.d[i] = light;
                (a.d[i], b.d[i]) = if purple { (pa, pb) } else { (0.0, 0.0) };
            }
            defringe(&l, &mut a, &mut b, w);
            let row = 40 * w;
            move |x: usize| a.d[row + x].hypot(b.d[row + x])
        };
        let fringe = run(&|x| (if x < 300 { 0.2 } else { 0.9 }, x == 299));
        assert!(fringe(299) < 0.07, "{}", fringe(299));
        let thing = run(&|x| (if x < 300 { 0.2 } else { 0.9 }, x < 300));
        assert!((100..300).all(|x| thing(x) > 0.14), "a purple thing lost its colour");
        let line = run(&|x| (0.5, x == 299));
        assert!(line(299) > 0.14, "a purple line on grey lost its colour");
    }

    /// Bright blues are turned toward cyan, and nothing else is: the hues stay in
    /// order, the chroma stays, and so do dark blues, greys and other colours.
    #[test]
    fn bright_blues_are_turned_from_violet_and_nothing_else_is() {
        let turned = |l: f32, hue: f32| {
            let (b, a) = hue.to_radians().sin_cos();
            let (x, y) = truer_blue(l, 0.1 * a, 0.1 * b);
            assert!((x.hypot(y) - 0.1).abs() < 1e-6, "the chroma moved");
            y.atan2(x).to_degrees().rem_euclid(360.0)
        };
        assert!((turned(0.8, 235.0) - 227.0).abs() < 0.1);
        assert!((turned(0.3, 235.0) - 235.0).abs() < 1e-3, "a dark blue");
        for hue in [0.0, 30.0, 110.0, 150.0, 180.0, 290.0, 330.0] {
            assert!((turned(0.8, hue) - hue).abs() < 1e-3, "{hue} turned");
        }
        let mut last = 0.0;
        for i in 0..720 {
            let hue = turned(0.8, 170.0 + i as f32 * 0.2);
            assert!(hue > last, "the hues turned over at {hue}");
            last = hue;
        }
        assert_eq!(truer_blue(0.8, 0.0, 0.0), (0.0, 0.0));
    }

    /// The roll-off toward a held highlight's ceiling leaves what is below its
    /// knee alone, bends without a kink, and never arrives.
    #[test]
    fn the_held_ceiling_bends_without_a_kink_and_never_arrives() {
        let c = HeldCeiling::new(Range::Sdr);
        assert_eq!(c.apply(c.knee - 1.0), c.knee - 1.0);
        let slope = (c.apply(c.knee + 1e-3) - c.knee) / 1e-3;
        assert!((slope - 1.0).abs() < 0.01, "a kink at the knee: {slope}");
        let top = c.knee + c.room;
        assert!(c.apply(top + 2.0) < top - 0.01, "short of the top a little over it");
        assert!(c.apply(top + 20.0) <= top, "and never past it");
        assert!((curve(top.exp2()) - HELD_TOP_DISPLAY).abs() < 1e-3);
    }

    /// The same on an HDR screen, where a held highlight ends up short of the
    /// peak and a bright area past white.
    #[test]
    fn an_hdr_screen_has_its_own_ceiling_and_shoulder() {
        let c = HeldCeiling::new(Range::Hdr);
        let top = (c.knee + c.room).exp2();
        assert!((curve_hdr(top) - HELD_TOP_DISPLAY * kit::HDR_PEAK).abs() < 1e-2, "{}", curve_hdr(top));
        let s = Shoulder::fitting(5.0, Range::Hdr).expect("six stops over the knee needs one");
        assert_eq!(s.apply(HDR_KNEE.log2()), HDR_KNEE.log2());
        assert!((s.apply(5.0).exp2() - HDR_SHOULDER_TOP).abs() < 1e-3);
        assert!(curve_hdr(HDR_SHOULDER_TOP) > 2.0 && curve_hdr(HDR_SHOULDER_TOP) < HDR_ROLL_OFF * kit::HDR_PEAK);
        assert!(Shoulder::fitting(HDR_SHOULDER_TOP.log2() - 0.1, Range::Hdr).is_none());
        // Held pixels past the peak come back under it, in order.
        let mut img = Image::new(2, 1);
        img.px_mut().copy_from_slice(&[[kit::HDR_PEAK, 4.0, 1.0], [kit::HDR_PEAK; 3]]);
        Vouched { w: 2, held: vec![255, 0], seen: vec![0, 0], clip: vec![0, 255] }.enforce(&mut img, Range::Hdr);
        let [held, free] = [img.px()[0], img.px()[1]];
        assert!(Range::Hdr.primaries(held).iter().all(|v| *v <= kit::HDR_PEAK * HELD_TOP_RGB + 1e-3), "{held:?}");
        assert!(held[0] > held[1] && held[1] > held[2]);
        assert_eq!(free, [kit::HDR_PEAK; 3]);
    }

    /// A bright saturated colour keeps its hue on an HDR screen without being
    /// dimmer than the ordinary picture, and goes on rising.
    #[test]
    fn a_bright_colour_is_never_dimmer_in_hdr() {
        for colour in [[0.15, 0.3, 1.0], [1.0, 0.1, 0.08], [1.0, 0.45, 0.08], [0.6, 0.1, 1.0]] {
            let mut last = 0.0;
            for i in 1..400 {
                let light = colour.map(|c: f32| c * i as f32 * 0.01);
                let (mut sdr, mut hdr) = (Image::filled(1, 1, light), Image::filled(1, 1, light));
                filmic(&mut sdr);
                filmic_hdr(&mut hdr, None);
                let light_of = |p: &[f32]| kit::rgb_to_oklab_px(p[0], p[1], p[2]).0;
                let (ys, yh) = (light_of(&sdr.d), light_of(&hdr.d));
                assert!(yh >= ys * 0.999, "{light:?}: {yh} against {ys}");
                assert!(yh >= last, "{light:?} turned back");
                last = yh;
            }
        }
    }

    /// A lattice in what was clipped is averaged out, and what was not clipped
    /// beside it neither changes nor bleeds in.
    #[test]
    fn a_lattice_in_a_clipped_highlight_is_averaged_out() {
        let mut img = Image::new(16, 8);
        let mut clip = vec![0u8; 16 * 8];
        for (i, px) in img.px_mut().iter_mut().enumerate() {
            let (x, y) = (i % 16, i / 16);
            *px = if x < 8 { [0.1; 3] } else { [if (x + y) % 2 == 0 { 3.0 } else { 2.0 }; 3] };
            clip[i] = if x < 8 { 0 } else { 255 };
        }
        smooth_clipped(&mut img, &clip);
        for (i, px) in img.px().iter().enumerate() {
            match i % 16 {
                x if x < 8 => assert_eq!(*px, [0.1; 3]),
                _ => assert!((px[0] - 2.5).abs() < 0.11, "{px:?}"),
            }
        }
    }

    /// A clipped highlight is given no more colour on an HDR screen than an
    /// ordinary one leaves it, at the same lightness; one that was not clipped
    /// keeps its own.
    #[test]
    fn a_clipped_highlight_keeps_no_colour_it_did_not_record() {
        let sat = |p: [f32; 3]| {
            let (l, a, b) = kit::rgb_to_oklab_px(p[0], p[1], p[2]);
            (a.hypot(b) / l, l)
        };
        let light = [2.0, 1.7, 1.2];
        let mut img = Image::new(2, 1);
        img.px_mut().copy_from_slice(&[light; 2]);
        let mut sdr = img.clone();
        filmic(&mut sdr);
        filmic_hdr(&mut img, Some(&[255, 0]));
        let ((clipped, lc), (kept, lk)) = (sat(img.px()[0]), sat(img.px()[1]));
        let (ordinary, _) = sat(sdr.px()[0]);
        assert!((clipped - ordinary).abs() < 1e-3, "{clipped} against {ordinary}");
        assert!(kept > 2.0 * clipped, "{kept} against {clipped}");
        assert!((lc - lk).abs() < 1e-3, "the lightness moved: {lc} against {lk}");
    }

    /// A merged bracket's shoulder leaves the shadows and midtones where the
    /// exposure put them and brings the highlights down to its top, smoothly.
    #[test]
    fn the_shoulder_fits_the_highlights_and_leaves_the_rest() {
        let s = Shoulder::fitting(2.0, Range::Sdr).expect("two stops over white needs one");
        for level in [-6.0, -3.0, SHOULDER_KNEE.log2()] {
            assert_eq!(s.apply(level), level, "{level} was moved");
        }
        assert!((s.apply(2.0) - SHOULDER_TOP.log2()).abs() < 1e-4);
        let mut last = f32::MIN;
        for i in 0..200 {
            let out = s.apply(-4.0 + i as f32 * 0.05);
            assert!(out > last, "not rising at {i}");
            last = out;
        }
        let slope = (s.apply(SHOULDER_KNEE.log2() + 1e-3) - SHOULDER_KNEE.log2()) / 1e-3;
        assert!((slope - 1.0).abs() < 0.01, "a kink at the knee: {slope}");
        assert!(Shoulder::fitting(SHOULDER_TOP.log2() - 0.1, Range::Sdr).is_none(), "nothing to fit");
    }

    /// Unmeasured skin keeps the broad default target, measured skin is narrower,
    /// and a frame with nobody in it has none.
    #[test]
    fn skin_is_protected_as_measured() {
        let typical = Skin::default();
        let old = |hue: f32, chroma: f32| {
            let mut d = (hue - typical.hue).abs();
            while d > std::f32::consts::PI {
                d = (2.0 * std::f32::consts::PI - d).abs();
            }
            (1.0 - kit::smoothstep(0.25, 0.60, d)) * (1.0 - kit::smoothstep(0.10, 0.20, chroma))
        };
        for (hue, chroma) in [(0.9, 0.05), (1.3, 0.12), (-2.0, 0.08), (0.5, 0.18)] {
            assert_eq!(typical.likeness(hue, chroma), old(hue, chroma));
        }
        let measured = Skin::from_json(Some(&json!({"hue": 0.8, "chroma": 0.07})));
        assert_eq!(measured.source, SkinSource::Measured);
        assert!(measured.likeness(0.8, 0.07) > 0.99);
        assert!(measured.likeness(1.3, 0.07) < 0.05, "a yellow taken for skin");
        assert!(measured.likeness(0.8, 0.005) < 0.05, "a grey taken for skin");
        // Not looked for yet reads as the typical skin; looked for and not
        // found protects nothing, however skin-like the colour.
        assert_eq!(Skin::from_json(None), typical);
        assert_eq!(Skin::from_json(Some(&json!(false))), typical);
        let nobody = Skin::from_json(Some(&json!({"faces": 0})));
        assert_eq!(nobody.source, SkinSource::NoFaces);
        assert_eq!(nobody.likeness(typical.hue, 0.05), 0.0);
    }

    /// The interface draws the white balance and exposure boxes on the framed
    /// picture.
    #[test]
    fn a_box_is_read_inside_the_kept_frame() {
        let mut img = Image::new(8, 8);
        for (i, px) in img.px_mut().iter_mut().enumerate() {
            *px = [(i % 8) as f32 / 10.0, (i / 8) as f32 / 10.0, 0.5];
        }
        // The frame is the middle half; its top-left quarter is canvas 2..4.
        let got = sample_rect(&img, (0.0, 0.0, 0.5, 0.5), Some((0.25, 0.25, 0.5, 0.5))).unwrap();
        let mut want = Vec::new();
        for y in 2..4 {
            for x in 2..4 {
                want.push(img.px()[y * 8 + x]);
            }
        }
        assert_eq!(got, want);
        // With no frame the box is in canvas fractions.
        let whole = sample_rect(&img, (0.0, 0.0, 0.25, 0.25), None).unwrap();
        assert_eq!(whole, vec![img.px()[0], img.px()[1], img.px()[8], img.px()[9]]);
    }

    /// The shadows are lifted by what they need: never by more because the
    /// sum came out a hair short, which jumped the pivot to the highlights.
    #[test]
    fn the_shadows_are_lifted_by_what_they_need() {
        for i in 0..40 {
            for j in 0..40 {
                let (low, high) = (-9.0 + i as f32 * 0.07, -0.5 + j as f32 * 0.011);
                for factor in [0.55f32, 0.62, 0.7, 0.803, 0.9] {
                    let need = (analyze::DISPLAY_FLOOR.log2() - low).clamp(0.0, analyze::MAX_RESCUE_EV);
                    let (anchor, f) = lift_shadows(low, low + 0.3, high, factor, need);
                    let lift = (anchor - low) * (1.0 - f);
                    assert!(lift <= need + 1e-3 || f <= TONE_FLOOR + 1e-6,
                            "low {low} high {high} factor {factor}: lifted {lift} for {need}");
                    assert!(lift >= need - 1e-3 || f <= TONE_FLOOR + 1e-6,
                            "low {low} high {high} factor {factor}: lifted {lift} short of {need}");
                }
            }
        }
    }

    /// A low pivot stretches the shadows out under the curve; a deep shadow
    /// must still keep most of its light, not lose a stop and a half to it.
    #[test]
    fn the_curve_does_not_bury_a_deep_shadow() {
        let out = s_curve(0.08, 0.65, 0.3);
        let stops = (out / 0.08).powi(3).log2();
        assert!(stops > -0.4, "a shadow at lightness 0.08 went to {out}, {stops} stops down");
    }

    /// The S-curve is pivoted on the image's own midtone, so it must hold the
    /// pivot in place while it steepens either side of it.
    #[test]
    fn s_curve_matches_reference() {
        for (x, want) in [(0.1f32, 0.095255f32), (0.25, 0.223126), (0.45, 0.45),
                          (0.75, 0.779422), (0.9, 0.90955)] {
            let got = s_curve(x, 0.4, 0.45);
            assert!((got - want).abs() < 1e-4, "x={} got {} want {}", x, got, want);
        }
        assert_eq!(s_curve(0.3, 0.0, 0.5), 0.3);
    }

    /// Grey goes exactly where the gains send it, because the gains are what
    /// the eyedropper and the automatic balance decided.
    #[test]
    fn adaptation_agrees_with_the_gains_on_grey() {
        let gains = [0.62f32, 1.0, 1.55];
        let mut img = Image::new(2, 1);
        img.d.copy_from_slice(&[0.3 / 0.62 * 0.5, 0.3 * 0.5, 0.3 / 1.55 * 0.5, 0.6, 0.1, 0.05]);
        let mut by_gains = img.clone();
        by_gains.scale_channels(gains);
        adapt(&mut img, gains);
        for c in 0..3 {
            assert!((img.d[c] - by_gains.d[c]).abs() < 1e-4, "grey went elsewhere: {:?}", &img.d[..3]);
        }
        let apart = (0..3).map(|c| (img.d[3 + c] - by_gains.d[3 + c]).abs()).fold(0.0f32, f32::max);
        assert!(apart > 0.005, "a saturated colour was treated like three volume knobs");
        // A pixel blown in every channel stays white.
        let mut blown = Image::filled(1, 1, [1.0; 3]);
        adapt(&mut blown, gains);
        let spread = blown.d.iter().cloned().fold(f32::MIN, f32::max)
            - blown.d.iter().cloned().fold(f32::MAX, f32::min);
        assert!(spread < 1e-5, "a blown pixel was tinted: {:?}", blown.d);
        let mut same = by_gains.clone();
        adapt(&mut same, [1.0, 1.0, 1.0]);
        assert_eq!(same.d, by_gains.d, "no correction must mean no change");
    }

    /// The shoulder bleaches bright colours toward white without turning them.
    #[test]
    fn the_shoulder_keeps_hue() {
        let hue_and_chroma = |px: &[f32]| {
            let (_, a, b) = kit::rgb_to_oklab_px(px[0], px[1], px[2]);
            (b.atan2(a).to_degrees(), a.hypot(b))
        };
        for c in [[1.0f32, 0.45, 0.08], [0.25, 0.5, 1.0], [1.0, 0.62, 0.45], [0.35, 0.8, 0.15]] {
            let mut img = Image::new(1, 1);
            img.d.copy_from_slice(&[c[0] * 4.0, c[1] * 4.0, c[2] * 4.0]);
            let (h0, c0) = hue_and_chroma(&img.d);
            filmic(&mut img);
            let (h1, c1) = hue_and_chroma(&img.d);
            let mut shift = (h1 - h0).abs();
            if shift > 180.0 { shift = 360.0 - shift; }
            assert!(shift < 1.0, "{c:?} turned by {shift} degrees");
            assert!(c1 < c0, "{c:?} was not bleached toward white: {c0} -> {c1}");
        }
    }

    #[test]
    fn tone_zones_stay_monotonic() {
        let steps = [-1.0f32, -0.5, 0.0, 0.5, 1.0];
        for &sh in &steps {
            for &mid in &steps {
                for &hi in &steps {
                    let mut previous = f32::NEG_INFINITY;
                    for i in 0..=1000 {
                        let l = i as f32 / 1000.0;
                        let out = apply_zones(l, sh, mid, hi);
                        assert!(out >= previous - 1e-6,
                            "curve folded back at l={} for ({}, {}, {}): {} after {}",
                            l, sh, mid, hi, out, previous);
                        previous = out;
                    }
                }
            }
        }
    }

    /// The weights are a partition of unity, so three equal sliders are a plain
    /// uniform lift. If this drifts, the zones have started double counting.
    #[test]
    fn equal_zones_are_a_uniform_lift() {
        for &amount in &[-1.0f32, -0.4, 0.4, 1.0] {
            for i in 1..10 {
                let l = i as f32 / 10.0;
                let expected = (l + ZONE_RANGE * amount).clamp(0.0, 1.0);
                let got = apply_zones(l, amount, amount, amount);
                assert!((got - expected).abs() < 1e-5,
                    "l={} amount={}: got {} want {}", l, amount, got, expected);
            }
        }
    }

    /// Zero must be exactly untouched: every frame goes through this path.
    #[test]
    fn zero_zones_are_the_identity() {
        for i in 0..=100 {
            let l = i as f32 / 100.0;
            assert_eq!(apply_zones(l, 0.0, 0.0, 0.0), l);
        }
    }

    /// Each slider owns its end of the range and leaves the other alone.
    #[test]
    fn zones_isolate_their_own_tones() {
        let (dark, mid, bright) = (0.08f32, 0.5, 0.92);
        let moved = |a: f32, b: f32| (a - b).abs();

        let sh = |l: f32| apply_zones(l, 1.0, 0.0, 0.0);
        assert!(moved(sh(dark), dark) > 0.10, "shadows slider did not lift the shadows");
        assert!(moved(sh(bright), bright) < 0.01, "shadows slider disturbed the highlights");

        let hi = |l: f32| apply_zones(l, 0.0, 0.0, -1.0);
        assert!(moved(hi(bright), bright) > 0.10, "highlights slider did not pull the highlights");
        assert!(moved(hi(dark), dark) < 0.01, "highlights slider disturbed the shadows");

        let md = |l: f32| apply_zones(l, 0.0, 1.0, 0.0);
        assert!(moved(md(mid), mid) > 0.10, "midtones slider did not move the midtones");
        assert!(moved(md(dark), dark) < 0.02 && moved(md(bright), bright) < 0.02,
                "midtones slider reached the ends of the range");
    }

    /// A textured frame, a few stops of light across it and fine structure
    /// on top: what clarity has to find and scale.
    fn textured() -> Image {
        let (w, h) = (256usize, 128usize);
        let mut img = Image::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let broad = 0.02 * 2f32.powf(7.0 * x as f32 / w as f32);
                let fine = if (x / 3 + y / 3) % 2 == 0 { 1.15 } else { 0.87 };
                for c in 0..3 {
                    img.d[(y * w + x) * 3 + c] = broad * fine;
                }
            }
        }
        img
    }

    /// How much fine structure a frame carries: the spread of each pixel
    /// against the average of its row neighbours, in stops.
    fn fine_structure(img: &Image) -> f32 {
        let y = kit::luminance(img);
        let mut sum = 0.0f32;
        let mut n = 0.0f32;
        for row in 0..y.h {
            for x in 3..y.w - 3 {
                let i = row * y.w + x;
                let around = (y.d[i - 3] + y.d[i + 3]) * 0.5;
                sum += (y.d[i].max(1e-6) / around.max(1e-6)).log2().abs();
                n += 1.0;
            }
        }
        sum / n
    }

    #[test]
    fn clarity_scales_the_fine_structure() {
        let src = textured();
        let run = |clarity: f32| {
            let mut s = Settings::default();
            s.clarity = clarity;
            let mut img = src.clone();
            let mut report = Report::new();
            apply_local_tone_map(&mut img, &src.clone(), &s, &Preset::default(), src.w.max(src.h),
                                 &mut Decisions::default(), false, None, Range::Sdr, &mut report);
            fine_structure(&img)
        };
        let (soft, plain, crisp) = (run(-1.0), run(0.0), run(1.0));
        assert!(soft < plain * 0.8 && crisp > plain * 1.2,
                "clarity did not move the fine structure: {soft} {plain} {crisp}");
    }

    /// Minus one is off, even on a frame the automation would have cleaned
    /// hard; plus one reaches a frame it would have left alone.
    #[test]
    fn noise_reduction_follows_the_photographer() {
        let src = textured();
        let run = |denoise: f32, noise: f32| -> Value {
            let mut s = Settings::default();
            s.denoise = denoise;
            let mut report = Report::new();
            apply_perceptual(&src, &s, &Preset::default(), noise, 1.0, 0.0, 1.0,
                             src.w.max(src.h), &mut Decisions::default(), false, &mut report, None, Range::Sdr);
            report.to_json()
        };
        let applied = |r: &Value, stage: &str| r[stage]["applied"].as_bool().unwrap_or(false);
        let noisy_off = run(-1.0, 0.9);
        assert!(!applied(&noisy_off, "colour noise") && !applied(&noisy_off, "luminance noise"),
                "-1 did not turn noise reduction off: {noisy_off}");
        let clean_on = run(1.0, 0.05);
        assert!(applied(&clean_on, "colour noise") && applied(&clean_on, "luminance noise"),
                "+1 did not reach a clean frame: {clean_on}");
        let untouched = run(0.0, 0.05);
        assert!(!applied(&untouched, "colour noise"), "a clean frame was denoised at zero");
    }

    #[test]
    fn settings_parse_from_the_wire() {
        let v = serde_json::json!({
            "framing": {"angle": 2.5, "auto_fit": false, "crop": [0.1, 0.1, 0.5, 0.5]},
            "vibrance": 0.4, "shadows": 0.6, "midtones": -0.2, "highlights": 4.0,
            "clarity": 0.5, "denoise": -3.0,
            "preset": "punchy", "enabled": {"sharpen": false}});
        let s = Settings::from_json(&v);
        assert_eq!(s.shadows, 0.6);
        assert_eq!(s.midtones, -0.2);
        assert_eq!(s.highlights, 1.0, "out-of-range slider was not clamped");
        assert_eq!(s.clarity, 0.5);
        assert_eq!(s.denoise, -1.0, "out-of-range noise reduction was not clamped");
        assert_eq!(s.framing.angle, 2.5);
        assert_eq!(s.framing.auto_fit, false);
        assert_eq!(s.framing.crop, Some((0.1, 0.1, 0.5, 0.5)));
        assert!(!s.on("sharpen"));
        assert!(s.on("contrast"));
        assert_eq!(s.preset_obj().name, "punchy");
    }
}
