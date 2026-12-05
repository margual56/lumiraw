//! Developing in Display P3; see `Development::render_wide`.

mod common;
use common::*;
use lumiraw_core::decode::Meta;
use lumiraw_core::grade::Settings;
use lumiraw_core::icc;
use lumiraw_core::output::{self, Space};

const EDGE: Option<usize> = Some(400);

/// Grey, with a patch of what sRGB holds and one of a green it does not.
fn picture() -> kit::Image {
    scene(400, 200, |x, _, i| {
        let grey = [grey() * grain(i, 0.2); 3];
        if x > 0.8 { [-0.035, 0.2, -0.005] } else if x > 0.6 { FOLIAGE.map(|v| v * 0.6) } else { grey }
    })
}

#[test]
fn what_both_hold_is_the_same_and_what_only_p3_does_is_kept() {
    let mut dev = development(picture(), Meta::default());
    let s = Settings::default();
    let narrow = dev.render(&s, EDGE, true, None).0;
    let wide = dev.render_wide(&s, EDGE, true, None);
    for (a, b) in [(0.05, 0.5), (0.65, 0.75)] {
        let (n, w) = (mean(&narrow, a, 0.2, b, 0.8), mean(&wide, a, 0.2, b, 0.8));
        for c in 0..3 {
            assert!((n[c] - w[c]).abs() < 0.012, "{n:?} became {w:?}");
        }
    }
    let (n, w) = (mean(&narrow, 0.85, 0.2, 0.95, 0.8), mean(&wide, 0.85, 0.2, 0.95, 0.8));
    assert!(lch(w).1 > lch(n).1 * 1.05, "no more colour: {n:?} and {w:?}");
    assert!(hue_gap(lch(w).2, lch(n).2).abs() < 4.0);
    for px in wide.px() {
        assert!(kit::Range::Wide.holds(*px, 0.01), "out of P3: {px:?}");
        assert!(px.iter().all(|v| *v <= 1.35), "past white: {px:?}");
    }
}

#[test]
fn a_p3_file_carries_its_profile() {
    let img = kit::Image::filled(32, 32, [0.2, 0.4, 0.1]);
    for fmt in ["png8", "png16", "jpeg", "tiff"] {
        let has = |bytes: &[u8], part: &[u8]| bytes.windows(part.len()).any(|w| w == part);
        // A PNG's profile is compressed.
        let profile = if fmt.starts_with("png") { &b"iCCP"[..] } else { icc::display_p3_bytes() };
        for (space, carries) in [(Space::P3, true), (Space::Srgb, false)] {
            let bytes = output::save_in(&img, fmt, 92, &[], None, space).unwrap();
            assert_eq!(has(&bytes, profile), carries, "{fmt}");
        }
    }
}
