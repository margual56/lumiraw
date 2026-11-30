//! A merged frame as a DNG: linear and in 16-bit floats, so that merging need not
//! be done again, and other developers can open it.

use crate::decode::Meta;
use crate::exif::{Entry, Ifd, Value};
use kit::Image;
use serde::{Deserialize, Serialize};

/// What DNGPrivateData starts with where what follows is `Kept`.
const OURS: &[u8] = b"LumiRaw merge\0";
const PRIVATE_DATA: u16 = 0xC634;

/// What a merge knows of its frame that a DNG's own tags do not say.
#[derive(Serialize, Deserialize)]
pub struct Kept {
    /// What the values were multiplied by to end at one.
    scale: f32,
    bracket_stops: f32,
    kept_above_stops: f32,
    covered: Option<crate::geometry::Rect>,
    focus_m: Option<f32>,
    lens_identified: Option<(String, String)>,
    embedded_lens: Option<crate::lensdb::Embedded>,
    denoised: Option<crate::denoise::Noise>,
    shading_evened: bool,
}

impl Kept {
    /// What was kept in a file `write` wrote; none in any other.
    pub fn read(private: &[u8]) -> Option<Kept> {
        serde_json::from_slice(private.strip_prefix(OURS)?).ok()
    }

    /// Put it back: the values as they were merged, and what was known of them.
    pub fn restore(self, img: &mut Image, meta: &mut Meta) {
        img.scale(1.0 / self.scale);
        meta.bracket_stops = self.bracket_stops;
        meta.kept_above_stops = self.kept_above_stops;
        meta.covered = self.covered;
        // JSON has no infinity.
        meta.focus_m = self.focus_m.unwrap_or(f32::INFINITY);
        meta.lens_identified = self.lens_identified;
        meta.embedded_lens = self.embedded_lens;
        meta.denoised = self.denoised;
        meta.shading_evened = self.shading_evened;
    }
}

/// Write a merged frame: linear sRGB, upright, its white balance in it.
pub fn write(img: &Image, meta: &Meta, exif: &[Entry], modified: Option<&str>) -> Vec<u8> {
    let most = img.d.iter().copied().fold(1.0f32, f32::max);
    let kept = Kept {
        scale: 1.0 / most, bracket_stops: meta.bracket_stops,
        kept_above_stops: meta.kept_above_stops, covered: meta.covered,
        focus_m: meta.focus_m.is_finite().then_some(meta.focus_m),
        lens_identified: meta.lens_identified.clone(), embedded_lens: meta.embedded_lens.clone(),
        denoised: meta.denoised, shading_evened: meta.shading_evened,
    };
    let private = [OURS, &serde_json::to_vec(&kept).unwrap_or_default()].concat();
    let (w, h) = (img.w as u32, img.h as u32);
    let parts = |v: f32| ((v * 1e6).round() as i32, 1_000_000);
    // From XYZ, with the rows of the light the frame is already balanced to.
    let matrix = kit::SRGB_TO_XYZ.inverse(1e-12).unwrap_or(kit::Mat3::IDENTITY);
    let entries = |start: u32| {
        let own = [
            (0x00FE, Value::Long(vec![0])),                            // the picture itself
            (0x0100, Value::Long(vec![w])),
            (0x0101, Value::Long(vec![h])),
            (0x0102, Value::Short(vec![16; 3])),
            (0x0103, Value::Short(vec![1])),                           // not compressed
            (0x0106, Value::Short(vec![34892])),                       // LinearRaw
            (0x0111, Value::Long(vec![start])),
            (0x0115, Value::Short(vec![3])),
            (0x0116, Value::Long(vec![h])),
            (0x0117, Value::Long(vec![w * h * 6])),
            (0x011C, Value::Short(vec![1])),
            (0x0153, Value::Short(vec![3; 3])),                        // floating point
            (0xC612, Value::Byte(vec![1, 4, 0, 0])),                   // DNGVersion
            (0xC613, Value::Byte(vec![1, 4, 0, 0])),
            (0xC614, Value::Ascii(format!("{} {} merge", meta.make, meta.model))),
            (0xC61D, Value::Long(vec![1; 3])),                         // WhiteLevel
            (0xC621, Value::SRational(matrix.0.iter().flatten().map(|v| parts(*v)).collect())),
            (0xC628, Value::Rational(vec![(1, 1); 3])),                // AsShotNeutral
            // As bright as the reference frame.
            (0xC62A, Value::SRational(vec![parts(most.log2() + meta.kept_above_stops)])),
            (0xC65A, Value::Short(vec![21])),                          // D65
            (PRIVATE_DATA, Value::Byte(private.clone())),
        ];
        let others = exif.iter().filter(|e| e.ifd != Ifd::Primary
                                        || !own.iter().any(|(tag, _)| *tag == e.tag));
        own.iter().map(|(tag, v)| Entry::new(Ifd::Primary, *tag, v.clone()))
            .chain(others.cloned()).collect::<Vec<_>>()
    };
    let block = |start: u32| crate::exif::build(&entries(start), w, h, crate::SOFTWARE, modified);
    // Where the values start does not change how long what is before them is.
    let mut out = block(block(0).len() as u32);
    out.reserve_exact(img.d.len() * 2);
    for v in &img.d {
        out.extend(half(v / most).to_le_bytes());
    }
    out
}

/// A number as a 16-bit float, rounded to the nearest.
fn half(v: f32) -> u16 {
    let sign = ((v.to_bits() >> 16) & 0x8000) as u16;
    let v = v.abs();
    sign | if v < 2f32.powi(-14) {
        // Subnormal: steps of 2^-24.
        (v * 2f32.powi(24)).round_ties_even() as u16
    } else if v < 65520.0 {
        // Rebias the exponent; what is lost of the mantissa rounds, into the
        // exponent when it has to.
        let bits = v.to_bits() - ((127 - 15) << 23);
        let up = (bits & 0x1FFF) + u32::from(bits & 0x2000 != 0) > 0x1000;
        ((bits >> 13) + u32::from(up)) as u16
    } else {
        0x7BFF
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_are_what_they_should_be() {
        for (v, want) in [(0.0, 0), (1.0, 0x3C00), (0.5, 0x3800), (-2.0, 0xC000), (65504.0, 0x7BFF),
                          (2f32.powi(-14), 0x0400), (2f32.powi(-24), 1), (0.1, 0x2E66),
                          (1.0 - 1e-7, 0x3C00), (f32::NAN, 0x7BFF), (6.1e-5, 0x03FF)] {
            assert_eq!(half(v), want, "{v}");
        }
    }

    /// A merged frame comes back from its DNG as it was.
    #[test]
    fn a_merge_is_read_back() {
        let mut img = Image::new(64, 48);
        for (i, v) in img.d.iter_mut().enumerate() {
            *v = 3.0 * 2f32.powf(-((i % 160) as f32) / 10.0) - 1e-4;
        }
        let meta = Meta { make: "SONY".into(), model: "ILCE-6500".into(), bracket_stops: 8.0,
                          kept_above_stops: 4.0, covered: Some((0.01, 0.0, 0.98, 0.98)),
                          focus_m: f32::INFINITY,
                          lens_identified: Some(("Sigma".into(), "18-50mm".into())),
                          ..Meta::default() };
        let exif = vec![Entry::new(Ifd::Primary, 0x010F, Value::Ascii("SONY".into())),
                        Entry::new(Ifd::Primary, 0x0110, Value::Ascii("ILCE-6500".into())),
                        Entry::new(Ifd::Exif, 0x8827, Value::Short(vec![800]))];
        let bytes = write(&img, &meta, &exif, None);
        let back = crate::decode::decode(&bytes, None).unwrap();
        assert_eq!((back.img.w, back.img.h), (64, 48));
        for (a, b) in img.d.iter().zip(&back.img.d) {
            assert!((a - b).abs() <= 1e-3 * a.abs() + 1e-6, "{a} came back as {b}");
        }
        assert_eq!((back.meta.bracket_stops, back.meta.kept_above_stops, back.meta.iso),
                   (8.0, 4.0, 800.0));
        assert_eq!(back.meta.covered, meta.covered);
        assert!(back.meta.focus_m.is_infinite());
        assert_eq!(back.meta.lens_identified, meta.lens_identified);
        assert_eq!(back.meta.model, "ILCE-6500");
    }
}
