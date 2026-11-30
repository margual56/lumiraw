//! Developing for an HDR screen; see `Development::render_hdr`.

mod common;
use common::*;
use lumiraw_core::decode::Meta;
use lumiraw_core::develop::Development;
use lumiraw_core::grade::Settings;
use lumiraw_core::merge::{self, Frame, Options};
use serde_json::json;

const EDGE: Option<usize> = Some(600);

fn both(img: kit::Image, s: &Settings) -> (kit::Image, kit::Image) {
    let mut dev = development(img, Meta::default());
    let sdr = dev.render(s, EDGE, true, None).0;
    (sdr, dev.render_hdr(s, EDGE, true, None))
}

/// A grey scene with a ramp across its top, from grey to the sensor's ceiling.
fn bright() -> kit::Image {
    scene(600, 200, |x, y, i| {
        if y < 0.2 { [grey() * 2f32.powf(x * 5.3); 3] } else { [grey() * grain(i, 0.2); 3] }
    })
}

fn brightest(px: &[f32; 3]) -> f32 {
    px[0].max(px[1]).max(px[2])
}

/// The same picture in the shadows; from the middle up, where the HDR one lets
/// go of the tone map's compression, it is never the dimmer of the two.
#[test]
fn below_the_middle_the_two_are_one_picture() {
    let (sdr, hdr) = both(bright(), &Settings::default());
    for (s, h) in sdr.px().iter().zip(hdr.px()) {
        for c in 0..3 {
            if brightest(s) < 0.1 {
                assert!((s[c] - h[c]).abs() < 0.01, "{s:?} became {h:?}");
            }
            assert!(h[c] > s[c] - 0.01, "dimmer: {s:?} became {h:?}");
        }
    }
}

#[test]
fn past_white_the_light_goes_on_in_order_and_stays_grey() {
    let (sdr, hdr) = both(bright(), &Settings::default());
    let row = &hdr.px()[hdr.w * 20..][..hdr.w];
    keeps_order(row, 0.01).unwrap();
    let top = row.iter().map(brightest).fold(0.0, f32::max);
    assert!(top > 1.2, "the highlights got no further than {top}");
    assert!(top <= kit::HDR_PEAK * 1.001, "past the peak: {top}");
    assert!(sdr.px().iter().all(|p| brightest(p) <= 1.0), "the ordinary picture went past white");
    for px in row {
        let (_, chroma, _) = lch(*px);
        assert!(chroma < 0.006, "a grey highlight was coloured: {px:?}");
    }
}

#[test]
fn a_bright_colour_keeps_its_hue() {
    let img = scene(300, 200, |x, _, i| {
        if x > 0.8 { ORANGE.map(|v| v * 0.9) } else { [grey() * grain(i, 0.2); 3] }
    });
    let (sdr, hdr) = both(img, &Settings::default());
    let (s, h) = (mean(&sdr, 0.88, 0.2, 0.98, 0.8), mean(&hdr, 0.88, 0.2, 0.98, 0.8));
    assert!(brightest(&h) > 1.0, "{h:?}");
    let ((_, cs, hs), (_, ch, hh)) = (lch(s), lch(h));
    assert!(hue_gap(hh, hs).abs() < 8.0, "{hs} became {hh}");
    assert!(ch > cs, "bleached as the ordinary picture is: {ch} against {cs}");
}

/// The grade follows the light past white: nothing turns back, nothing breaks
/// at white, and a black and white picture has no colour.
#[test]
fn a_grade_goes_on_past_white() {
    for (name, v) in [
        ("curves", json!({"curves": {"strength": 1, "rgb": [[0, 0.02], [0.5, 0.6], [1, 0.95]]}})),
        ("wheels", json!({"wheels": {"highlights": {"hue": 60, "amount": 0.4, "lum": 0.3}}})),
        ("mixer", json!({"mixer": {"orange": {"h": 0, "s": 0.4, "l": 0.2}}})),
        ("zones", json!({"highlights": -0.6})),
        ("vignette", json!({"vignette": 0.3})),
        ("mono", json!({"monochrome": 1.0})),
    ] {
        let (_, hdr) = both(bright(), &Settings::from_json(&v));
        let row = &hdr.px()[hdr.w * 20..][..hdr.w * 3 / 4];
        keeps_order(row, 0.015).unwrap_or_else(|e| panic!("{name}: {e}"));
        let y: Vec<f32> = row.iter().map(|p| kit::luminance_px(p)).collect();
        for w in y.windows(2).filter(|w| w[0] > 0.5) {
            assert!(w[1] / w[0] < 1.1, "{name}: a step from {} to {}", w[0], w[1]);
        }
        if name == "mono" {
            assert!(hdr.px().iter().all(|p| lch(*p).1 < 0.006), "colour in a black and white");
        }
    }
}

#[test]
fn grain_stops_at_white() {
    let (_, plain) = both(bright(), &Settings::default());
    let (_, hdr) = both(bright(), &Settings::from_json(&json!({"grain": 1.0})));
    let pairs = || plain.px().iter().zip(hdr.px());
    assert!(pairs().filter(|(p, _)| kit::luminance_px(*p) > 1.05)
                .all(|(p, g)| (0..3).all(|c| (p[c] - g[c]).abs() < 1e-3)), "grain past white");
    assert!(pairs().any(|(p, g)| (p[0] - g[0]).abs() > 0.01), "no grain at all");
}

#[test]
fn the_export_matches_the_preview() {
    let mut dev = development(scene(2000, 600, |x, y, i| {
        if y < 0.3 { [grey() * 2f32.powf(x * 5.0); 3] } else { [grey() * grain(i, 0.2); 3] }
    }), Meta::default());
    let s = Settings::default();
    let preview = dev.render_hdr(&s, Some(1300), true, None);
    let full = kit::thumbnail(&dev.render_hdr(&s, None, true, None), 1300);
    let apart = |x: f32, y: f32| {
        let (a, b) = (mean(&preview, x, y, x + 0.05, y + 0.1), mean(&full, x, y, x + 0.05, y + 0.1));
        (a[1] / b[1]).log2().abs()
    };
    for x in [0.3, 0.5, 0.7, 0.9] {
        assert!(apart(x, 0.1) < 0.12, "at {x}: {} stops apart", apart(x, 0.1));
    }
}

#[test]
fn developing_for_hdr_leaves_the_ordinary_picture_alone() {
    let mut dev = development(bright(), Meta::default());
    let s = Settings::default();
    let before = dev.render(&s, EDGE, true, None).0;
    dev.render_hdr(&s, EDGE, true, None);
    assert_eq!(before.d, dev.render(&s, EDGE, true, None).0.d);
}

/// A bracket four stops wide: a dark room, a window ramp only the darkest frame
/// held, and a corner only the brightest one saw.
fn merged() -> Development {
    let light = |x: f32, y: f32, i: usize| {
        if y < 0.06 { [grey() * 2f32.powf(1.0 + 6.0 * x); 3] }
        else if y > 0.9 { [grey() * 2f32.powf(-3.5); 3] }
        else { [grey() * grain(i, 0.2); 3] }
    };
    let frame = |stops: f32| Frame {
        name: format!("{stops}"),
        linear: scene(600, 200, |x, y, i| light(x, y, i).map(|v| (v * stops.exp2()).min(1.0))),
        saturation: Vec::new(),
        meta: Meta { iso: 100.0, aperture: 8.0, shutter_s: 0.01 * stops.exp2(),
                     exposure_comp: stops, ..Meta::default() },
        exif: Vec::new(),
    };
    let frames = [frame(-2.0), frame(0.0), frame(2.0)];
    let (image, notes) = merge::merge(&frames, Options::default()).unwrap();
    Development::from_frame("merged", image, merge::merged_meta(&frames, &notes), Vec::new(), None)
}

/// What the darkest frame held keeps its gradation past white and under the
/// peak, what the brightest saw is not black, and the middle is the ordinary
/// picture's.
#[test]
fn a_merged_bracket_keeps_its_light_past_white() {
    let mut dev = merged();
    let s = Settings::default();
    let sdr = dev.render(&s, EDGE, true, None).0;
    let hdr = dev.render_hdr(&s, EDGE, true, None);
    let row = &hdr.px()[hdr.w * 5..][..hdr.w];
    keeps_order(row, 0.01).unwrap();
    let (first, last) = (kit::luminance_px(&row[150]), kit::luminance_px(&row[590]));
    let spread = |r: &[[f32; 3]]| (kit::luminance_px(&r[590]) / kit::luminance_px(&r[150])).log2();
    let ordinary = spread(&sdr.px()[sdr.w * 5..][..sdr.w]);
    let before = kit::luminance_px(&sdr.px()[sdr.w * 5 + 590]);
    assert!(last > before * 1.2, "the ramp went from {first} to {last}, {before} in the ordinary one");
    assert!(spread(row) > ordinary + 0.2, "{} stops against {ordinary}", spread(row));
    assert!(row.iter().all(|p| brightest(p) < kit::HDR_PEAK * 0.99), "a held highlight clipped");
    let shadow = mean(&hdr, 0.2, 0.93, 0.8, 0.98);
    assert!(code(kit::luminance_px(&shadow)) >= 8.0, "the shadow went black: {shadow:?}");
    let (a, b) = (mean(&sdr, 0.2, 0.5, 0.8, 0.7), mean(&hdr, 0.2, 0.5, 0.8, 0.7));
    assert!((a[1] / b[1]).log2().abs() < 0.05, "{a:?} became {b:?}");
}

/// A bright colour goes on getting brighter through white as it did below it:
/// nothing the ordinary picture does to stay under its own white stalls it.
#[test]
fn a_bright_colour_does_not_stall_at_white() {
    let colours = [[1.0; 3], [1.0, 0.45, 0.08], [0.15, 0.3, 1.0], [1.0, 0.1, 0.08], [0.2, 1.0, 0.15]];
    let img = scene(600, 300, |x, y, i| match (y * 60.0) as usize {
        k if k < 5 => colours[k].map(|c| c * grey() * 2f32.powf(x * 5.3)),
        _ => [grey() * grain(i, 0.3); 3],
    });
    let (_, hdr) = both(img, &Settings::default());
    for (k, colour) in colours.iter().enumerate() {
        let row = &hdr.px()[(k * 5 + 2) * hdr.w..][..hdr.w];
        // Stops gained over each tenth of the ramp, from a half of white up.
        let y = |x: usize| kit::luminance_px(&row[x]).log2();
        let start = row.iter().position(|p| brightest(p) > 0.5).unwrap();
        let gains: Vec<f32> = (start..hdr.w - 60).step_by(30).map(|x| y(x + 60) - y(x)).collect();
        let most = gains.iter().cloned().fold(0.0, f32::max);
        let least = gains.iter().cloned().fold(9.0, f32::min);
        assert!(least > 0.35 * most, "{colour:?} stalls: {gains:?}");
    }
}
