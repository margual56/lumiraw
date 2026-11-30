//! HDR files: a JPEG with a gain map, a PQ PNG, a floating point TIFF.
//!
//! All three are given a picture developed for `kit::Range::Hdr`: linear, in
//! sRGB's primaries, with 1 the white of an ordinary screen.

use crate::exif::Entry;
use crate::icc;
use crate::output;
use kit::{Image, HDR_PEAK};

/// Whether a file of this format can hold an HDR picture.
pub fn check(fmt: &str) -> Result<(), String> {
    let spec = output::format_spec(fmt);
    if spec.hdr { Ok(()) } else { Err(format!("{} cannot hold an HDR picture", spec.label)) }
}

/// An ordinary picture as a gain map JPEG's base: 8 bits a channel, Display P3,
/// so that the gain can take its colours outside sRGB.
pub fn base8(mut img: Image) -> Vec<u8> {
    kit::SRGB_TO_P3.apply_to(&mut img.d);
    output::encode8(&img, true)
}

/// Encode an HDR picture. `base` is the ordinary picture of the same size, as
/// `base8` gives it, which JPEG needs and the others have no use for.
pub fn save(hdr: Image, base: Option<&[u8]>, fmt: &str, quality: u8, meta: &[Entry],
            modified: Option<&str>) -> Result<Vec<u8>, String> {
    check(fmt)?;
    match (fmt, base) {
        ("jpeg", Some(base)) => gain_map_jpeg(hdr, base, quality, meta, modified),
        ("jpeg", None) => Err("an HDR JPEG needs the ordinary picture as well".into()),
        ("png16", _) => output::pq_png(&hdr, meta, modified),
        _ => output::float_tiff(hdr, meta, modified),
    }
}

/// Added to both pictures before their ratio is taken, so that it stays finite
/// in black.
const OFFSET: f32 = 1.0 / 64.0;
/// The most a gain map moves a channel down or up, in stops.
const GAIN_LIMITS: (f32, f32) = (-2.0, 4.0);

/// What a gain map's values mean, in stops.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Gain {
    min: f32,
    max: f32,
    /// How far above SDR white the HDR picture goes: a screen with this much
    /// room is given all of the gain.
    headroom: f32,
}

/// The map from the base picture to the HDR one, 8 bits a channel: how many
/// stops each channel is raised, between the map's least and most. The HDR
/// picture is used up, its channels becoming their stops on the way.
fn gain_map(mut hdr: Image, base: &[u8]) -> (Vec<u8>, Gain) {
    // The base as a reader will decode it, not as it was before it was rounded.
    let decoded: Vec<f32> = (0..256)
        .map(|v| (kit::srgb_decode_exact(v as f32 / 255.0) + OFFSET).log2()).collect();
    let (mut min, mut max, mut top) = (f32::MAX, f32::MIN, 1.0f32);
    for (px, b) in hdr.px_mut().iter_mut().zip(base.chunks_exact(3)) {
        let p3 = kit::SRGB_TO_P3.apply(*px);
        for c in 0..3 {
            top = top.max(p3[c]);
            let stops = (kit::fast_log2(p3[c].max(0.0) + OFFSET) - decoded[b[c] as usize])
                .clamp(GAIN_LIMITS.0, GAIN_LIMITS.1);
            min = min.min(stops);
            max = max.max(stops);
            px[c] = stops;
        }
    }
    // A map of one value would divide by nothing, and so would a picture that
    // goes nowhere past white.
    if !(max - min > 0.01) {
        (min, max) = (min.min(0.0), min.min(0.0) + 0.01);
    }
    let gain = Gain { min, max, headroom: top.min(HDR_PEAK).log2().max(0.01) };
    let map = hdr.d.iter()
        .map(|s| ((s - min) / (max - min) * 255.0).round().clamp(0.0, 255.0) as u8)
        .collect();
    (map, gain)
}

const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const ISO_GAIN_MAP: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";

/// The least a gain map is written at, whatever its base is. An error in the
/// map is multiplied into the picture where one in the base is only added: at
/// 95 the highlights of real frames come back up to a fifth closer than at the
/// base's 92, for an eighth more bytes; past it the bytes grow faster.
const MAP_QUALITY: u8 = 95;

fn map_quality(base: u8) -> u8 {
    base.max(MAP_QUALITY)
}

/// A JPEG any reader shows as the ordinary picture, with a gain map after it
/// that takes it to the HDR one: Ultra HDR v1, with the same map described
/// again as ISO 21496-1 has it, which is what Apple's readers look for.
fn gain_map_jpeg(hdr: Image, base: &[u8], quality: u8, meta: &[Entry], modified: Option<&str>)
                 -> Result<Vec<u8>, String> {
    let (w, h) = (hdr.w, hdr.h);
    if base.len() != w * h * 3 {
        return Err("the ordinary picture is another size".into());
    }
    let jpeg = |rgb: &[u8], quality, segments: &[output::Segment], profile| {
        output::write_jpeg(rgb, (w, h), jpeg_encoder::ColorType::Rgb, quality, false, segments,
                           profile)
    };
    let (map, gain) = gain_map(hdr, base);
    let map = jpeg(&map, map_quality(quality), &[
        (1, [XMP, gain_xmp(gain).as_bytes()].concat()),
        (2, [ISO_GAIN_MAP, &iso_gain(gain)].concat()),
    ], None)?;
    let mut out = jpeg(base, quality, &[
        output::exif_segment(&output::exif_block(w, h, meta, modified)),
        (1, [XMP, container_xmp(map.len()).as_bytes()].concat()),
        // In the base picture, the version alone: a map follows.
        (2, [ISO_GAIN_MAP, &[0; 4]].concat()),
        (2, multi_picture(0, 0, 0)),
    ], Some(icc::display_p3_bytes()))?;

    // The index of the two pictures counts from its own header, and is the same
    // size whatever it says, so it is filled in where it already is.
    let at = segment(&out, 2, b"MPF\0").ok_or("the picture index was not written")?;
    let size = out.len();
    let index = multi_picture(size as u32, map.len() as u32, (size - at - 4) as u32);
    out[at..at + index.len()].copy_from_slice(&index);
    out.extend_from_slice(&map);
    Ok(out)
}

/// Where the payload of an application segment starts, among those before the
/// scan.
fn segment(jpeg: &[u8], nr: u8, starts: &[u8]) -> Option<usize> {
    let mut i = 2;
    while i + 4 <= jpeg.len() && jpeg[i] == 0xFF && jpeg[i + 1] != 0xDA {
        if jpeg[i + 1] == 0xE0 + nr && jpeg[i + 4..].starts_with(starts) {
            return Some(i + 4);
        }
        i += 2 + u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
    }
    None
}

/// A CIPA DC-007 index of two pictures: the base, and the map `offset` bytes
/// after the index's own header.
fn multi_picture(base: u32, map: u32, offset: u32) -> Vec<u8> {
    let mut b = b"MPF\0MM\0\x2A\0\0\0\x08\0\x03".to_vec();
    // Version, number of pictures, and where the entries are.
    b.extend_from_slice(b"\xB0\x00\0\x07\0\0\0\x040100");
    b.extend_from_slice(b"\xB0\x01\0\x04\0\0\0\x01\0\0\0\x02");
    b.extend_from_slice(b"\xB0\x02\0\x07\0\0\0\x20\0\0\0\x32");
    b.extend_from_slice(&[0; 4]);
    // The primary picture, which by definition is at zero, then the other.
    for word in [0x0003_0000, base, 0, 0, 0, map, offset, 0] {
        b.extend_from_slice(&u32::to_be_bytes(word));
    }
    b
}

/// ISO 21496-1's description of the map: every value a fraction, one set for
/// the three channels, the base's own primaries.
fn iso_gain(g: Gain) -> Vec<u8> {
    const ONE: u32 = 1_000_000;
    let mut b = vec![0, 0, 0, 0, 0x40];
    let mut fraction = |v: f32| {
        b.extend_from_slice(&((v as f64 * ONE as f64).round() as i32).to_be_bytes());
        b.extend_from_slice(&ONE.to_be_bytes());
    };
    // The base's headroom, the HDR picture's, then the map's least, most,
    // gamma, and the two offsets.
    for v in [0.0, g.headroom, g.min, g.max, 1.0, OFFSET, OFFSET] {
        fraction(v);
    }
    b
}

fn gain_xmp(g: Gain) -> String {
    format!(concat!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="LumiRaw">"#,
        r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">"#,
        r#"<rdf:Description rdf:about="" xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/""#,
        r#" hdrgm:Version="1.0" hdrgm:GainMapMin="{:.6}" hdrgm:GainMapMax="{:.6}""#,
        r#" hdrgm:Gamma="1.0" hdrgm:OffsetSDR="{o:.6}" hdrgm:OffsetHDR="{o:.6}""#,
        r#" hdrgm:HDRCapacityMin="0.0" hdrgm:HDRCapacityMax="{:.6}""#,
        r#" hdrgm:BaseRenditionIsHDR="False"/></rdf:RDF></x:xmpmeta>"#),
        g.min, g.max, g.headroom, o = OFFSET)
}

fn container_xmp(map_len: usize) -> String {
    format!(concat!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="LumiRaw">"#,
        r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">"#,
        r#"<rdf:Description rdf:about="""#,
        r#" xmlns:Container="http://ns.google.com/photos/1.0/container/""#,
        r#" xmlns:Item="http://ns.google.com/photos/1.0/container/item/""#,
        r#" xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:Version="1.0">"#,
        r#"<Container:Directory><rdf:Seq>"#,
        r#"<rdf:li rdf:parseType="Resource">"#,
        r#"<Container:Item Item:Semantic="Primary" Item:Mime="image/jpeg"/></rdf:li>"#,
        r#"<rdf:li rdf:parseType="Resource">"#,
        r#"<Container:Item Item:Semantic="GainMap" Item:Mime="image/jpeg" Item:Length="{}"/>"#,
        r#"</rdf:li></rdf:Seq></Container:Directory></rdf:Description></rdf:RDF></x:xmpmeta>"#),
        map_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ramp from black to well past white, with a colour across it.
    fn ramp() -> (Image, Image) {
        let (mut sdr, mut hdr) = (Image::new(64, 8), Image::new(64, 8));
        for (i, (s, h)) in sdr.px_mut().iter_mut().zip(hdr.px_mut()).enumerate() {
            let v = (i % 64) as f32 / 63.0 * 3.0;
            *h = [v, v * 0.8, v * 0.5];
            *s = h.map(|v| if v < 0.5 { v } else { (0.5 + (v - 0.5) * 0.2).min(1.0) });
        }
        (sdr, hdr)
    }

    /// What a screen with all the room the picture asks for is shown.
    fn rebuilt(base: &[u8], map: &[u8], g: Gain) -> Vec<f32> {
        base.iter().zip(map).map(|(b, m)| {
            let stops = g.min + *m as f32 / 255.0 * (g.max - g.min);
            (kit::srgb_decode_exact(*b as f32 / 255.0) + OFFSET) * stops.exp2() - OFFSET
        }).collect()
    }

    #[test]
    fn the_map_rebuilds_the_hdr_picture_from_the_base() {
        let (sdr, hdr) = ramp();
        let base = base8(sdr.clone());
        let (map, gain) = gain_map(hdr.clone(), &base);
        let top = kit::SRGB_TO_P3.apply([3.0, 2.4, 1.5])[0];
        assert!((gain.headroom - top.log2()).abs() < 1e-3, "{gain:?}");
        let out = rebuilt(&base, &map, gain);
        for (got, px) in out.chunks_exact(3).zip(hdr.px()) {
            let want = kit::SRGB_TO_P3.apply(*px);
            for c in 0..3 {
                assert!((got[c] - want[c]).abs() < 0.01 + 0.01 * want[c], "{got:?} for {want:?}");
            }
        }
    }

    #[test]
    fn the_map_is_never_rougher_than_the_base() {
        for q in [1, 60, 92, 98, 100] {
            assert!(map_quality(q) >= q && map_quality(q) >= MAP_QUALITY, "{q}");
        }
    }

    #[test]
    fn a_picture_that_goes_nowhere_still_has_a_map() {
        let img = Image::filled(8, 8, [0.2; 3]);
        let bytes = save(img.clone(), Some(&base8(img.clone())), "jpeg", 92, &[], None).unwrap();
        assert!(bytes.len() > 100);
        let (_, g) = gain_map(img.clone(), &base8(img.clone()));
        assert!(g.max > g.min && g.headroom > 0.0, "{g:?}");
    }

    #[test]
    fn the_index_the_container_and_the_map_agree() {
        let (sdr, hdr) = ramp();
        let bytes = save(hdr, Some(&base8(sdr.clone())), "jpeg", 92, &[], None).unwrap();
        let at = segment(&bytes, 2, b"MPF\0").unwrap();
        let word = |i: usize| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        let entries = at + 4 + 50;
        let (primary, size, offset) = (word(entries + 4), word(entries + 20), word(entries + 24));
        let start = at + 4 + offset;
        assert_eq!(start, primary, "the map follows the picture");
        assert_eq!(start + size, bytes.len());
        assert_eq!(&bytes[start..start + 2], b"\xFF\xD8", "and starts a JPEG");
        assert_eq!(&bytes[start - 2..start], b"\xFF\xD9", "after the end of one");
        assert!(String::from_utf8_lossy(&bytes[..primary])
            .contains(&format!("Item:Length=\"{size}\"")));
        let map = &bytes[start..];
        assert!(segment(map, 1, XMP).is_some() && segment(map, 2, ISO_GAIN_MAP).is_some());
        assert!(segment(&bytes, 1, b"Exif\0\0").is_some());
        assert!(segment(&bytes, 2, ISO_GAIN_MAP).is_some());
        assert!(segment(&bytes, 2, b"ICC_PROFILE\0").is_some());
    }

    #[test]
    fn a_pq_png_says_so_and_holds_it() {
        let img = Image::filled(4, 4, [2.0; 3]);
        let bytes = save(img, None, "png16", 92, &[], None).unwrap();
        let find = |name: &[u8]| bytes.windows(4).position(|w| w == name);
        let at = find(b"cICP").expect("no cICP chunk");
        assert_eq!(&bytes[at + 4..at + 8], &[9, 16, 0, 1]);
        assert!(at < find(b"IDAT").unwrap() && find(b"sRGB").is_none());
        let mut r = png::Decoder::new(std::io::Cursor::new(&bytes)).read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size()];
        r.next_frame(&mut buf).unwrap();
        let v = u16::from_be_bytes([buf[0], buf[1]]) as f32 / 65535.0;
        assert!((v - kit::pq_encode_exact(2.0)).abs() < 1e-3, "{v}");
    }

    #[test]
    fn a_float_tiff_holds_light_past_white() {
        use tiff::decoder::{Decoder, DecodingResult};
        let img = Image::filled(4, 4, [3.0; 3]);
        let bytes = save(img, None, "tiff", 92, &[], None).unwrap();
        let mut dec = Decoder::new(std::io::Cursor::new(&bytes)).unwrap();
        match dec.read_image().unwrap() {
            DecodingResult::F32(v) => assert!((v[0] - 3.0).abs() < 1e-3, "{}", v[0]),
            _ => panic!("not floating point"),
        }
    }

    #[test]
    fn what_cannot_hold_hdr_is_refused() {
        let img = Image::new(2, 2);
        for f in ["png8", "webp"] {
            assert!(save(img.clone(), None, f, 92, &[], None).is_err(), "{f}");
            assert!(check(f).is_err());
        }
    }
}
