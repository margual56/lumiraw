//! What the camera already told us about the shot.

use crate::decode::Meta;
use crate::grade::Preset;
use kit::round_to;
use serde_json::{json, Value};

pub const LAMBDA_UM: f32 = 0.55;
pub const FULL_FRAME_DIAGONAL_MM: f32 = 43.27;

#[derive(Clone, Debug)]
pub struct CaptureProfile {
    pub camera: String,
    pub lens: String,
    pub iso: f32,
    pub aperture: f32,
    pub focal_mm: f32,
    pub focal35_mm: f32,
    pub shutter_s: f32,
    pub exposure_comp: f32,
    pub flash: bool,
    /// The camera chose the white balance itself; see `decode::Meta`.
    pub camera_auto_wb: Option<bool>,
    /// The stops a merged frame was put together from; zero straight from
    /// the camera.
    pub bracket_stops: f32,
    /// Where, in stops below 1, a merged frame's reference frame clipped.
    pub kept_above_stops: f32,
    pub crop_factor: f32,
    pub pixel_pitch_um: f32,
    pub megapixels: f32,
    // derived
    pub airy_um: f32,
    pub diffraction_ratio: f32,
    pub sharpen_sigma: f32,
    pub noise_prior: f32,
    pub usable_stops: f32,
    pub shake_risk: f32,
    pub tele_bias: f32,
    /// How bright the scene was, as EV at ISO 100, when the file says enough
    /// to tell: daylight is 13 to 16, a lit room 5 to 7, a city at night 0 to 3.
    pub scene_ev: Option<f32>,
    /// `{code, params}`, not prose: the wording is the interface's business.
    pub notes: Vec<Value>,
}

impl CaptureProfile {
    /// Raw numbers for a client to format in whatever locale it is in.
    pub fn values(&self) -> Value {
        json!({
            "camera": self.camera,
            "lens": self.lens,
            "iso": self.iso as i64,
            "aperture": round_to(self.aperture, 2),
            "focal_mm": round_to(self.focal_mm, 1),
            "focal35_mm": round_to(self.focal35_mm, 1),
            "shutter_s": round_to(self.shutter_s, 6),
            "megapixels": round_to(self.megapixels, 1),
            "pixel_pitch_um": round_to(self.pixel_pitch_um, 2),
            "crop_factor": round_to(self.crop_factor, 2),
            "airy_um": round_to(self.airy_um, 1),
            "diffraction_ratio": round_to(self.diffraction_ratio, 1),
            "sharpen_sigma": round_to(self.sharpen_sigma, 2),
            "noise_prior": round_to(self.noise_prior, 3),
            "usable_stops": round_to(self.usable_stops, 1),
            "exposure_comp": round_to(self.exposure_comp, 1),
            "scene_ev": self.scene_ev.map(|v| round_to(v, 1)),
        })
    }
}

/// Build the capture profile from EXIF plus the decoded image dimensions.
pub fn derive(meta: &Meta, w: usize, h: usize, crop_factor: Option<f32>) -> CaptureProfile {
    let mut p = CaptureProfile {
        camera: if meta.model.is_empty() { "unknown".into() } else { meta.model.clone() },
        lens: meta.lens_model.clone(),
        iso: if meta.iso > 0.0 { meta.iso } else { 100.0 },
        aperture: if meta.aperture > 0.0 { meta.aperture } else { 8.0 },
        focal_mm: if meta.focal_mm > 0.0 { meta.focal_mm } else { 50.0 },
        focal35_mm: 50.0,
        shutter_s: if meta.shutter_s > 0.0 { meta.shutter_s } else { 1.0 / 125.0 },
        exposure_comp: meta.exposure_comp,
        flash: meta.flash,
        camera_auto_wb: meta.camera_auto_wb,
        bracket_stops: meta.bracket_stops.max(0.0),
        kept_above_stops: meta.kept_above_stops.max(0.0),
        crop_factor: 1.5,
        pixel_pitch_um: 4.0,
        megapixels: (w * h) as f32 / 1e6,
        airy_um: 0.0,
        diffraction_ratio: 1.0,
        sharpen_sigma: 1.0,
        noise_prior: 0.0,
        usable_stops: 12.0,
        shake_risk: 0.0,
        tele_bias: 0.0,
        scene_ev: None,
        notes: Vec::new(),
    };
    // A lens with no electronic contacts (manual, adapted) leaves no f-number;
    // the shutter and the ISO alone still tell a thirty-second dusk from
    // daylight, at the aperture assumed above.
    if meta.shutter_s > 0.0 && meta.iso > 0.0 {
        p.scene_ev = Some((p.aperture * p.aperture / meta.shutter_s).log2()
                          - (meta.iso / 100.0).log2());
    }

    // Crop factor: the lens database's body entry first, then the ratio EXIF
    // gives between real and 35mm-equivalent focal length.
    if let Some(cf) = crop_factor {
        if cf > 0.2 {
            p.crop_factor = cf;
        }
    } else if meta.focal35_mm > 0.0 && p.focal_mm > 0.0 {
        p.crop_factor = meta.focal35_mm / p.focal_mm;
    }
    p.focal35_mm = p.focal_mm * p.crop_factor;

    // Sensor geometry -> pixel pitch.
    let diag_mm = FULL_FRAME_DIAGONAL_MM / p.crop_factor.max(0.2);
    let sensor_w_mm = diag_mm * w as f32 / ((w * w + h * h) as f32).sqrt();
    p.pixel_pitch_um = sensor_w_mm * 1000.0 / (w.max(1) as f32);

    // Diffraction.
    p.airy_um = 2.44 * LAMBDA_UM * p.aperture;
    p.diffraction_ratio = p.airy_um / p.pixel_pitch_um.max(0.1);
    // An Airy disc is well approximated by a Gaussian of sigma ~ 0.42*lambda*N;
    // the pixel aperture and demosaic add in quadrature, hence the 0.7 px floor.
    let diffraction_sigma = 0.42 * LAMBDA_UM * p.aperture / p.pixel_pitch_um.max(0.1);
    p.sharpen_sigma = diffraction_sigma.hypot(0.70).clamp(0.7, 2.6);
    if p.diffraction_ratio > 2.0 {
        p.notes.push(json!({"code": "diffraction", "params": {
            "aperture": p.aperture, "pitch": round_to(p.pixel_pitch_um, 2),
            "ratio": round_to(p.diffraction_ratio, 1), "sigma": round_to(p.sharpen_sigma, 2)}}));
    }

    // Noise.
    // Doubling ISO costs a stop; doubling pixel area buys one back.
    let penalty = (p.iso.max(25.0) / 100.0).log2() - 2.0 * (p.pixel_pitch_um.max(0.5) / 4.0).log2();
    p.noise_prior = (penalty / 7.0).clamp(0.0, 1.0);
    p.usable_stops = (12.6 - penalty.max(0.0) * 0.85).clamp(5.5, 13.5);
    // A bracket holds its range at the top as well as the sensor's at the bottom.
    p.usable_stops += p.bracket_stops;
    if p.noise_prior > 0.25 {
        p.notes.push(json!({"code": "noise",
            "params": {"iso": p.iso as i64, "stops": round_to(p.usable_stops, 1)}}));
    }
    // After deep noise reduction the ISO no longer says how noisy the frame is.
    // Only the noise measured on the cleaned frame decides, or the usual noise
    // reduction would smear what the network already cleaned.
    if meta.denoised.is_some() {
        p.noise_prior = 0.0;
    }

    // Camera shake.
    // The hand-holding rule only describes a hand.
    if p.shutter_s > 0.0 && p.focal35_mm > 0.0 {
        let handheld = 1.0 - kit::smoothstep(0.5, 2.0, p.shutter_s);
        p.shake_risk =
            ((p.shutter_s * p.focal35_mm).log2() / 2.0).clamp(0.0, 1.0) * handheld;
        if p.shake_risk > 0.3 {
            p.notes.push(json!({"code": "shake", "params": {
                "shutter_s": p.shutter_s, "focal35": p.focal35_mm.round() as i64}}));
        }
    }

    // What kind of picture is this.
    p.tele_bias = ((p.focal35_mm.max(8.0) / 45.0).log2() / 2.0).clamp(-1.0, 1.0);

    if p.exposure_comp.abs() > 0.15 {
        p.notes.push(json!({"code": "exposure_comp", "params": {"ev": round_to(p.exposure_comp, 1)}}));
    }
    p
}

/// Return a copy of `preset` adjusted by the capture profile.
pub fn tune(preset: &Preset, p: &CaptureProfile) -> Preset {
    let mut out = preset.clone();

    // Deliberate under/over-exposure is intent; keep half of it.
    let mut target_key = preset.target_key * (p.exposure_comp * 0.5).exp2();
    // A high-ISO frame is usually a dark scene: pushing it to a daylight
    // midtone both lies about the light and drags up the noise floor.
    target_key *= (1.0 - 0.30 * p.noise_prior).clamp(0.6, 1.0);
    // A dark scene is dark: a dusk or a lit room is not brought up to a sunny
    // day's middle grey, though it is not left buried either (the rescue and
    // the tone map see to that).
    if let (Some(ev), false) = (p.scene_ev, p.flash) {
        target_key *= 0.6 + 0.4 * kit::smoothstep(2.0, 10.0, ev);
    }
    out.target_key = target_key.clamp(0.04, 0.30);

    // Never ask for more shadow lift than the sensor can deliver cleanly.
    out.comfortable_stops = preset.comfortable_stops.min(p.usable_stops - 1.5).clamp(4.5, 9.0);

    // Long lens: a subject, so protect colour and go easy on local contrast.
    let detail = preset.detail_boost * (1.0 - 0.18 * p.tele_bias) * (1.0 - 0.35 * p.noise_prior);
    out.detail_boost = detail.clamp(1.0, 1.35);
    out.target_chroma = (preset.target_chroma * (1.0 - 0.10 * p.tele_bias)).clamp(0.05, 0.12);

    let mut sharpen = preset.sharpen;
    sharpen *= 1.0 + 0.25 * (p.diffraction_ratio - 2.0).clamp(0.0, 2.0); // deterministic blur
    sharpen *= 1.0 - 0.55 * p.shake_risk; // blur we cannot fix
    sharpen *= 1.0 - 0.45 * p.noise_prior;
    out.sharpen = sharpen.clamp(0.0, 1.2);

    // The automatic white balance assumes the scene averages out to grey, which
    // daylight mostly does and a city at night does not.
    let daylight = |ev: f32| kit::smoothstep(2.0, 7.0, ev);
    if let (Some(ev), false) = (p.scene_ev, p.flash) {
        out.wb_strength = preset.wb_strength * (0.3 + 0.7 * daylight(ev));
        // A night is dark on purpose: what the highlight guard held back for
        // the street lights stays held back, and the night stays a night.
        out.give_back = preset.give_back * daylight(ev);
    }
    // A camera that balanced the shot itself looked at the scene with far more
    // than a thumbnail: refining its choice only adds our estimate's error to
    // it. A fixed balance (daylight under a lamp, say) is what refining is for.
    if p.camera_auto_wb == Some(true) {
        out.wb_strength = 0.0;
    }

    // The frames of a bracket were shot to keep the shadows and the
    // highlights both: the exposure is set for the shadows as for any frame,
    // and the tone map rolls the highlights off under it (`grade::Shoulder`).
    out.keep_highlights = p.bracket_stops > 0.0;
    // Its shadows are opened too, less so at night, as with `give_back`; and the
    // contrast curve that would close them again is eased by as much as half.
    if out.keep_highlights {
        out.open_shadows = p.scene_ev.map_or(1.0, daylight);
        out.contrast_amount = preset.contrast_amount * (1.0 - 0.5 * out.open_shadows);
        // The brightest frame's noise floor, in the merged frame's values, which
        // are the darkest frame's: that frame was given `bracket_stops` more light.
        out.bracket_floor = crate::merge::TRUSTED_LOW * (-p.bracket_stops).exp2();
    }
    // And its colour is judged on what its reference frame saw, as it would
    // have been alone: the white balance reads a frame's brightest pixels for
    // its light, and the highlights a merge brings back, a whole blue sky,
    // are coloured things rather than the light.
    out.wb_ceiling = (-p.kept_above_stops).exp2();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Meta;

    fn shot(shutter_s: f32, focal_mm: f32) -> Meta {
        Meta { shutter_s, focal_mm, iso: 200.0, aperture: 5.6, ..Default::default() }
    }

    /// Nobody hand-holds a thirty second exposure, so it must not be treated
    /// as a shaky one and stripped of its sharpening.
    #[test]
    fn a_long_exposure_is_a_supported_one() {
        let handheld = derive(&shot(1.0 / 8.0, 200.0), 6000, 4000, Some(1.5));
        let tripod = derive(&shot(30.0, 50.0), 6000, 4000, Some(1.5));
        assert!(handheld.shake_risk > 0.5,
                "an eighth of a second at 200mm is a shaky frame: {}", handheld.shake_risk);
        assert_eq!(tripod.shake_risk, 0.0,
                   "a thirty second frame is on a tripod, not a hand");
    }

    /// The taper has to be gradual: a second and a half is genuinely ambiguous.
    #[test]
    fn the_handheld_assumption_fades_rather_than_switches() {
        let quick = derive(&shot(0.4, 50.0), 6000, 4000, Some(1.5)).shake_risk;
        let middling = derive(&shot(1.2, 50.0), 6000, 4000, Some(1.5)).shake_risk;
        let long = derive(&shot(3.0, 50.0), 6000, 4000, Some(1.5)).shake_risk;
        assert!(quick > middling && middling > long, "{quick} {middling} {long}");
        assert_eq!(long, 0.0);
    }

    /// A lens with no contacts records no f-number; the scene's brightness is
    /// still worked out from the shutter and the ISO.
    #[test]
    fn a_manual_lens_still_tells_night_from_day() {
        let thirty_seconds = Meta { shutter_s: 30.0, iso: 100.0, ..Default::default() };
        let ev = derive(&thirty_seconds, 6000, 4000, Some(1.5)).scene_ev.expect("a scene EV");
        assert!(ev < 2.0, "thirty seconds at ISO 100 read as EV {ev}");
    }

    /// A dark scene is not exposed for a sunny day's middle grey.
    #[test]
    fn a_dark_scene_keeps_a_darker_target() {
        let preset = Preset::default();
        let at = |shutter_s: f32| {
            let meta = Meta { shutter_s, iso: 100.0, aperture: 4.0, ..Default::default() };
            tune(&preset, &derive(&meta, 6000, 4000, Some(1.5))).target_key
        };
        assert!(at(1.0 / 2.0) < 0.8 * at(1.0 / 1000.0), "dusk {} against day {}",
                at(1.0 / 2.0), at(1.0 / 1000.0));
    }

    /// A camera that balanced the shot itself is trusted with it; a fixed
    /// balance, or a file that does not say, is refined.
    #[test]
    fn the_cameras_own_balance_is_kept() {
        let preset = Preset::default();
        let strength = |auto: Option<bool>| {
            let meta = Meta { camera_auto_wb: auto, ..Default::default() };
            tune(&preset, &derive(&meta, 6000, 4000, Some(1.5))).wb_strength
        };
        assert_eq!(strength(Some(true)), 0.0);
        assert_eq!(strength(Some(false)), preset.wb_strength);
        assert_eq!(strength(None), preset.wb_strength);
    }

    /// Daylight keeps the whole automatic balance.
    #[test]
    fn the_automatic_balance_fades_with_the_light() {
        let preset = Preset::default();
        let at = |iso: f32, aperture: f32, shutter_s: f32, flash: bool| {
            let meta = Meta { iso, aperture, shutter_s, flash, focal_mm: 35.0, ..Default::default() };
            tune(&preset, &derive(&meta, 6000, 4000, Some(1.5))).wb_strength
        };
        let noon = at(100.0, 4.0, 1.0 / 800.0, false);
        let night = at(6400.0, 2.8, 0.1, false);
        let flash = at(6400.0, 2.8, 0.1, true);
        assert_eq!(noon, preset.wb_strength);
        assert!(night < 0.35 * preset.wb_strength, "night kept {night}");
        assert_eq!(flash, preset.wb_strength);
        let unknown = tune(&preset, &derive(&Meta::default(), 6000, 4000, None)).wb_strength;
        assert_eq!(unknown, preset.wb_strength, "a file that does not say was held back");
    }
}
