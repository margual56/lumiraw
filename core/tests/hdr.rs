//! Developing for an HDR screen: the ordinary picture up to about white, and
//! past it the light the ordinary one has to squeeze.

mod common;
use common::*;
use lumiraw_core::decode::Meta;
use lumiraw_core::grade::Settings;
use serde_json::json;

const EDGE: Option<usize> = Some(600);

fn both(img: kit::Image, s: &Settings) -> (kit::Image, kit::Image) {
    let mut dev = development(img, Meta::default());
    let sdr = dev.render(s, EDGE, true, None).0;
    (sdr, dev.render_hdr(s, EDGE, true, None).unwrap())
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

#[test]
fn below_white_the_two_are_one_picture() {
    let (sdr, hdr) = both(bright(), &Settings::default());
    for (s, h) in sdr.px().iter().zip(hdr.px()).filter(|(s, _)| brightest(s) < 0.5) {
        for c in 0..3 {
            assert!((s[c] - h[c]).abs() < 0.01, "{s:?} became {h:?}");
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
fn grain_stays_in_range() {
    let s = Settings::from_json(&json!({"grain": 1.0}));
    let (_, hdr) = both(bright(), &s);
    assert!(hdr.px().iter().all(|p| p.iter().all(|v| (-0.5..=kit::HDR_PEAK).contains(v))));
}

#[test]
fn the_export_matches_the_preview() {
    let mut dev = development(scene(2000, 600, |x, y, i| {
        if y < 0.3 { [grey() * 2f32.powf(x * 5.0); 3] } else { [grey() * grain(i, 0.2); 3] }
    }), Meta::default());
    let s = Settings::default();
    let preview = dev.render_hdr(&s, Some(1300), true, None).unwrap();
    let full = kit::thumbnail(&dev.render_hdr(&s, None, true, None).unwrap(), 1300);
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
    dev.render_hdr(&s, EDGE, true, None).unwrap();
    assert_eq!(before.d, dev.render(&s, EDGE, true, None).0.d);
}

/// A merged bracket is held under white on purpose, for now.
#[test]
fn a_merged_bracket_is_not_offered() {
    let meta = Meta { bracket_stops: 4.0, ..Meta::default() };
    let mut merged = development(bright(), meta);
    assert!(!merged.can_hdr());
    assert!(merged.render_hdr(&Settings::default(), EDGE, true, None).is_err());
    assert!(development(bright(), Meta::default()).can_hdr());
}
