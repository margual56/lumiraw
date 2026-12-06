//! Raw decoding: file bytes -> linear sRGB, plus the EXIF the pipeline reasons about.

use rayon::prelude::*;
use kit::{smoothstep, Image, Mat3, Matrix3, Plane};
use crate::raw::{self, CFA};
pub use crate::raw::DecodeError;
use rawler::decoders::Orientation;

#[derive(Default, Clone, Debug)]
pub struct Meta {
    pub make: String,
    pub model: String,
    pub lens_model: String,
    pub iso: f32,
    pub aperture: f32,
    pub focal_mm: f32,
    pub focal35_mm: f32,
    pub shutter_s: f32,
    pub exposure_comp: f32,
    pub flash: bool,
    /// Whether the camera chose the white balance itself (EXIF says auto) or
    /// was set to a fixed one; `None` when the file does not say.
    pub camera_auto_wb: Option<bool>,
    pub orientation: u16,
    /// When the shutter opened, in seconds, or zero when the file does not say.
    pub captured_s: i64,
    /// The lens corrections the camera wrote into the file, if it did.
    pub embedded_lens: Option<crate::lensdb::Embedded>,
    /// The lens the file's lens number stands for, as maker and model, when
    /// rawler knows the number: "Sigma", "18-50mm F2.8 DC DN | C".
    pub lens_identified: Option<(String, String)>,
    /// How far away the lens was focused, in metres; zero when the file does
    /// not say, infinite at infinity.
    pub focus_m: f32,
    /// The noise the sensor's values had before deep noise reduction, when it ran.
    pub denoised: Option<crate::denoise::Noise>,
    /// Whether the file's own gain maps have evened the lens's shading already.
    pub shading_evened: bool,
    /// How many stops of exposure a merged frame was put together from; zero
    /// for a frame straight from the camera.
    pub bracket_stops: f32,
    /// How many stops of highlights a merged frame holds above what its
    /// reference frame could: that frame's ceiling is at 2 to the minus this.
    pub kept_above_stops: f32,
    /// The part of a merged frame that every one of its frames covers, where that
    /// is not all of it.
    pub covered: Option<crate::geometry::Rect>,
    /// Whether the frame is several stitched, each with its own lens corrected.
    pub stitched: bool,
}

pub struct Decoded {
    pub img: Image,
    pub meta: Meta,
    /// How near each pixel came to clipping on the sensor, in 255ths of the
    /// ceiling of its fullest channel, in the same orientation as `img`. Empty
    /// unless asked for: only a merge needs it, because after the colour
    /// matrix and highlight reconstruction the values no longer say.
    pub saturation: Vec<u8>,
}

/// The network and a progress callback for `decode`'s deep noise reduction.
pub struct Denoiser<'a> {
    pub net: &'a critic::graph::Graph,
    pub progress: &'a mut dyn FnMut(f32),
}

/// Read a raw, its mosaic cleaned by `denoiser` first when there is one (Bayer
/// sensors only; see `denoise`).
pub fn decode(bytes: &[u8], denoiser: Option<Denoiser>) -> Result<Decoded, DecodeError> {
    let raw = raw::load(bytes)?;

    let mut meta = read_exif(bytes);
    if meta.make.is_empty() {
        meta.make = raw.make.clone();
    }
    if meta.model.is_empty() {
        meta.model = raw.model.clone();
    }
    if let Some(kept) = raw.merged {
        let mut img = Image { w: raw.width, h: raw.height, d: raw.data };
        kept.restore(&mut img, &mut meta);
        return Ok(Decoded { img, meta, saturation: Vec::new() });
    }
    meta.embedded_lens = embedded_lens(bytes, &meta.make);
    // rawler's lens numbers are sometimes wrong ("Viltrox 40mm F2.5" for a
    // lens the file calls "E 35mm F1.8"); the file's own name wins.
    meta.lens_identified = identified_lens(bytes)
        .filter(|(_, lens)| !crate::lensdb::specs_differ(lens, &meta.lens_model));
    meta.focus_m = sony_focus_distance(bytes, &meta);
    meta.shading_evened = raw.evens_shading();
    Ok(develop_raw(&raw, meta, denoiser))
}

/// The lens rawler finds from the maker's lens number.
fn identified_lens(bytes: &[u8]) -> Option<(String, String)> {
    let source = rawler::rawsource::RawSource::new_from_slice(bytes);
    let decoder = rawler::get_decoder(&source).ok()?;
    let lens = decoder.raw_metadata(&source, &rawler::decoders::RawDecodeParams::default()).ok()?.lens?;
    Some((lens.lens_make, lens.lens_model))
}

/// Sony's focus position (byte 0x2d of the enciphered tag 0x9402 on NEX and
/// ILCE bodies, 0x20 on SLT and ILCA), as distance the way exiftool reads it:
/// `(2^(v/16 - 5) + 1)` times the 35 mm focal length, 255 for infinity. Rough,
/// but enough to pick between vignetting calibrations made near and far.
fn sony_focus_distance(bytes: &[u8], meta: &Meta) -> f32 {
    use rawler::formats::tiff::{ifd::OffsetMode, reader::TiffReader, GenericTiffReader, Value};
    use rawler::tags::ExifTag;
    let model = meta.model.trim();
    let at = if model.starts_with("NEX-") || model.starts_with("ILCE-") {
        0x2d
    } else if model.starts_with("SLT-") || model.starts_with("ILCA-") {
        0x20
    } else {
        return 0.0;
    };
    let read = || -> Option<u8> {
        let tiff = GenericTiffReader::new_with_buffer(bytes, 0, 0, None).ok()?;
        let exif = tiff.find_first_ifd_with_tag(ExifTag::MakerNotes)?;
        let notes = exif.parse_makernote(&mut std::io::Cursor::new(bytes), OffsetMode::Absolute, &[])
            .ok()??;
        let Value::Undefined(data) = &notes.get_entry(0x9402u16)?.value else { return None };
        // Later bodies keep something else under the same tag.
        if matches!(data.first(), Some(0x05 | 0xff)) {
            return None;
        }
        data.get(at).map(|&b| sony_decipher(b))
    };
    match read() {
        None | Some(0) => 0.0,
        Some(255) => f32::INFINITY,
        Some(v) if meta.focal35_mm > 0.0 => {
            (2f32.powf(v as f32 / 16.0 - 5.0) + 1.0) * meta.focal35_mm / 1000.0
        }
        Some(_) => 0.0,
    }
}

/// Sony's substitution cipher: a byte `b` below 249 is stored as `b³ mod 249`.
fn sony_decipher(c: u8) -> u8 {
    if c >= 249 {
        return c;
    }
    (0..249u32).find(|b| b * b * b % 249 == c as u32).unwrap_or(c as u32) as u8
}

/// Sony's own distortion, CA and vignetting tables, from the raw's sub-IFD.
fn embedded_lens(bytes: &[u8], make: &str) -> Option<crate::lensdb::Embedded> {
    use rawler::formats::tiff::{reader::TiffReader, GenericTiffReader};
    use rawler::tags::ExifTag;
    if !make.trim().eq_ignore_ascii_case("sony") {
        return None;
    }
    let tiff = GenericTiffReader::new_with_buffer(bytes, 0, 0, None).ok()?;
    let ifd = tiff.find_first_ifd_with_tag(ExifTag::DistortionCorrParams)?;
    let read = |tag: ExifTag| -> Option<Vec<i32>> {
        let value = &ifd.get_entry(tag)?.value;
        (0..value.count()).map(|i| value.get_i32(i).ok().flatten()).collect()
    };
    crate::lensdb::Embedded::from_sony(&read(ExifTag::DistortionCorrParams)?,
                                       &read(ExifTag::ChromaticAberrationCorrParams)?,
                                       &read(ExifTag::VignettingCorrParams)?)
}

/// Sensor values to linear sRGB: levels, (noise reduction,) white balance,
/// demosaic, highlight reconstruction, colour matrix, orientation.
fn develop_raw(raw: &raw::Raw, mut meta: Meta, denoiser: Option<Denoiser>) -> Decoded {
    // Black/white levels + camera white balance.
    // dcraw normalises the multipliers by the largest one, so no channel can
    // clip further than the raw already did.
    let mut wb = raw.wb;
    let wmax = wb[0].max(wb[1]).max(wb[2]);
    for g in wb.iter_mut() {
        *g /= wmax;
    }

    let (x0, y0, w, h) = raw.area;
    let mut cam = match &raw.layout {
        raw::Layout::Mosaic(cfa) => {
            let mut cfa_plane = raw.normalised_mosaic(cfa);
            mend_hot(&mut cfa_plane, cfa);
            // Before white balance: the network was trained on the sensor's
            // own noise, with no channel scaled yet.
            if let Some(d) = denoiser {
                meta.denoised = crate::denoise::denoise(&mut cfa_plane, cfa, raw.area, d.net, d.progress);
            }
            raw.even_out(&mut cfa_plane);
            cfa_plane.d.par_chunks_exact_mut(raw.width).enumerate().for_each(|(y, row)| {
                let gains: Vec<f32> = (0..cfa.width).map(|x| wb[cfa.color_at(y, x).min(2)]).collect();
                // Only the top is clamped. Noise around black is as much
                // below zero as above; cutting it off before the gains (two to
                // three times larger on red and blue than on green) lifts the
                // shadows' red and blue and turns them magenta.
                for (v, g) in row.iter_mut().zip(gains.iter().cycle()) {
                    *v = v.min(1.0) * g;
                }
            });
            // The pattern is looked up at absolute sensor positions, so the
            // usable area may start anywhere without swapping red and blue.
            demosaic_any(&cfa_plane, cfa, x0, y0, w, h)
        }
        raw::Layout::Linear => {
            // Three values a pixel, but still camera colours, unbalanced.
            let mut img = Image::new(w, h);
            for y in 0..h {
                for x in 0..w {
                    for c in 0..3 {
                        img.d[(y * w + x) * 3 + c] =
                            (raw.normalised(x0 + x, y0 + y, c)
                                * raw.gain_at(x0 + x, y0 + y, c)).min(1.0) * wb[c];
                    }
                }
            }
            img
        }
    };
    // Each channel's ceiling is where the white balance put it, and is only
    // known here, before reconstruction fills it in and the matrix mixes it.
    let saturation = cam.px().par_iter().map(|p| {
        let full = (0..3).map(|c| p[c] / wb[c].max(1e-6)).fold(0.0f32, f32::max);
        (full.clamp(0.0, 1.0) * 255.0).round() as u8
    }).collect();
    reconstruct_highlights(&mut cam, &wb);

    // Camera RGB to linear sRGB, unclamped except that a pixel with no light
    // in it goes to black.
    let m = cam_to_srgb(&scene_matrix(&raw.matrices, &raw.wb));
    cam.px_mut().par_iter_mut().for_each(|px| {
        let out = m.apply(*px);
        *px = if kit::luminance_px(&out) > 0.0 { out } else { [0.0; 3] };
    });

    // Not every decoder reads the orientation (rawler's ARW one does not).
    let orientation = match raw.orientation {
        Orientation::Normal | Orientation::Unknown => Orientation::from_u16(meta.orientation),
        o => o,
    };
    let saturation = orient_plane(saturation, cam.w, cam.h, orientation);
    Decoded { img: orient(cam, orientation), meta, saturation }
}

/// A small picture of the file for a filmstrip, from the JPEG the camera
/// embedded rather than from the raw data. The small thumbnail is used when
/// its long edge is at least `smallest`; otherwise the larger preview, which
/// takes longer to decode.
pub fn thumbnail(bytes: &[u8], long_edge: usize, smallest: usize) -> Result<Image, DecodeError> {
    use rawler::decoders::RawDecodeParams;
    let source = rawler::rawsource::RawSource::new_from_slice(bytes);
    let decoder = rawler::get_decoder(&source)
        .map_err(|e| DecodeError::undecodable(e.to_string()))?;
    let params = RawDecodeParams::default();
    let small = decoder.thumbnail_image(&source, &params).ok().flatten();
    let enough = small.as_ref()
        .is_some_and(|p| p.width().max(p.height()) as usize >= smallest);
    let picture = if enough { small } else {
        decoder.preview_image(&source, &params).ok().flatten().or(small)
    };
    let picture = picture
        .ok_or_else(|| DecodeError { code: "no_preview", message: "no embedded preview".into(),
                                     make: String::new(), model: String::new() })?
        .to_rgb8();
    let (w, h) = (picture.width() as usize, picture.height() as usize);
    let mut img = Image::new(w, h);
    for (i, v) in picture.as_raw().iter().enumerate() {
        img.d[i] = kit::srgb_decode_scalar(*v as f32 / 255.0);
    }
    let small = kit::thumbnail(&img, long_edge);
    let meta = read_exif(bytes);
    Ok(orient(small, Orientation::from_u16(meta.orientation)))
}

/// What a file says about how it was taken, without decoding it. Works on any
/// container the EXIF reader knows: raws, and JPEG, PNG and WebP too.
pub fn metadata(bytes: &[u8]) -> Meta {
    read_exif(bytes)
}

/// The camera's XYZ matrix for the light this frame was taken in.
pub fn scene_matrix(matrices: &[(f32, Mat3)], wb: &[f32; 3]) -> Mat3 {
    match scene_temperature(matrices, wb) {
        Some(kelvin) => matrix_at(matrices, kelvin),
        None => matrices.first().map(|m| m.1).unwrap_or(SRGB_AS_CAMERA),
    }
}

/// The blend of the calibration matrices for a light of this temperature.
fn matrix_at(matrices: &[(f32, Mat3)], kelvin: f32) -> Mat3 {
    let (lo, hi) = (&matrices[0], &matrices[matrices.len() - 1]);
    let k = kelvin.clamp(lo.0, hi.0);
    let t = if (hi.0 - lo.0).abs() < 1.0 { 0.0 }
            else { (1.0 / k - 1.0 / lo.0) / (1.0 / hi.0 - 1.0 / lo.0) };
    lo.1.lerp(&hi.1, t)
}

/// The colour temperature the camera's white balance was set for, as far as the
/// calibration matrices can tell, or `None` when there are fewer than two of
/// them to tell between.
pub fn scene_temperature(matrices: &[(f32, Mat3)], wb: &[f32; 3]) -> Option<f32> {
    if matrices.len() < 2 {
        return None;
    }
    let (lo, hi) = (matrices[0].0, matrices[matrices.len() - 1].0);
    // What the camera recorded for a neutral surface: the reciprocal of the
    // multipliers that made it neutral.
    let neutral = [1.0 / wb[0].max(1e-6), 1.0 / wb[1].max(1e-6), 1.0 / wb[2].max(1e-6)];
    let mut kelvin = 5000.0f32;
    for _ in 0..8 {
        let Some(inv) = matrix_at(matrices, kelvin).inverse(1e-12) else { break };
        let xyz = inv.apply(neutral);
        let sum = xyz[0] + xyz[1] + xyz[2];
        if !(sum > 1e-9) {
            break;
        }
        let next = mccamy(xyz[0] / sum, xyz[1] / sum).clamp(lo, hi);
        if !next.is_finite() {
            break;
        }
        let settled = (next - kelvin).abs() < 1.0;
        kelvin = next;
        if settled {
            break;
        }
    }
    Some(kelvin)
}

/// Correlated colour temperature from a chromaticity.
fn mccamy(x: f32, y: f32) -> f32 {
    let n = (x - 0.3320) / (0.1858 - y);
    449.0 * n * n * n + 3525.0 * n * n + 6823.3 * n + 5520.33
}

/// A camera that describes no matrix at all: treat its channels as sRGB's,
/// which is wrong, but wrong in the same way as having no profile anywhere.
const SRGB_AS_CAMERA: Mat3 = Matrix3([
    [3.2404542, -1.5371385, -0.4985314],
    [-0.9692660, 1.8760108, 0.0415560],
    [0.0556434, -0.2040259, 1.0572252],
]);

/// One cell of the hue field per this many pixels each way.
const HUE_SCALE: usize = 4;

/// What colour the neighbourhood is, everywhere, including where the sensor
/// stopped recording it.
struct HueField {
    /// Three proportions per cell, summing to one.
    d: Vec<f32>,
    /// How much of each cell is a real measurement rather than filled in.
    wt: Vec<f32>,
    w: usize,
    h: usize,
}

impl HueField {
    fn at(&self, x: usize, y: usize) -> [f32; 3] {
        let u = (x as f32 + 0.5) / HUE_SCALE as f32 - 0.5;
        let v = (y as f32 + 0.5) / HUE_SCALE as f32 - 0.5;
        sample_field(&self.d, &self.wt, self.w, self.h, u, v).0
    }
}

/// A bilinear read of a field, weighted so that a cell nothing is known about
/// contributes nothing rather than contributing black.
fn sample_field(d: &[f32], wt: &[f32], w: usize, h: usize, u: f32, v: f32) -> ([f32; 3], f32) {
    let (x0, y0) = (u.floor(), v.floor());
    let (fx, fy) = (u - x0, v - y0);
    let mut acc = [0f32; 3];
    let mut acc_w = 0.0f32;
    for (dy, wy) in [(0i32, 1.0 - fy), (1, fy)] {
        for (dx, wx) in [(0i32, 1.0 - fx), (1, fx)] {
            let xi = (x0 as i32 + dx).clamp(0, w as i32 - 1) as usize;
            let yi = (y0 as i32 + dy).clamp(0, h as i32 - 1) as usize;
            let j = yi * w + xi;
            let k = wx * wy * wt[j];
            if k <= 0.0 {
                continue;
            }
            for c in 0..3 {
                acc[c] += d[j * 3 + c] * k;
            }
            acc_w += k;
        }
    }
    if acc_w > 0.0 {
        for c in 0..3 {
            acc[c] /= acc_w;
        }
    }
    (acc, acc_w)
}

/// The colour around every point, with the holes the highlights punched in it
/// filled in from their edges.
fn surrounding_hue(img: &Image, onset: &[f32; 3], limit: &[f32; 3]) -> Option<HueField> {
    let (w, h) = (img.w.div_ceil(HUE_SCALE), img.h.div_ceil(HUE_SCALE));
    let mut d = vec![0f32; w * h * 3];
    let mut wt = vec![0f32; w * h];

    // Every other pixel each way.
    for y in (0..img.h).step_by(2) {
        for x in (0..img.w).step_by(2) {
            let i = (y * img.w + x) * 3;
            let px = &img.d[i..i + 3];
            // Most pixels are nowhere near a ceiling; skip the smoothsteps.
            let clear = px[0] < onset[0] && px[1] < onset[1] && px[2] < onset[2];
            // Only a pixel with every channel in range describes a colour.
            let known = if clear {
                1.0
            } else {
                let blown = blown_at(px, onset, limit);
                1.0 - blown[0].max(blown[1]).max(blown[2])
            };
            let sum = px[0] + px[1] + px[2];
            if known <= 0.0 || sum <= 1e-6 {
                continue;
            }
            let j = (y / HUE_SCALE) * w + x / HUE_SCALE;
            for c in 0..3 {
                d[j * 3 + c] += known * px[c] / sum;
            }
            wt[j] += known;
        }
    }
    for j in 0..w * h {
        if wt[j] > 0.0 {
            for c in 0..3 {
                d[j * 3 + c] /= wt[j];
            }
            wt[j] = 1.0;
        }
    }
    if wt.iter().all(|v| *v <= 0.0) {
        return None;
    }

    // Coarsen until the largest hole has closed over.
    let mut levels = vec![(d, wt, w, h)];
    while levels.last().is_some_and(|(_, _, lw, lh)| *lw > 1 || *lh > 1) {
        let (pd, pwt, lw, lh) = levels.last().unwrap();
        let (nw, nh) = (lw.div_ceil(2), lh.div_ceil(2));
        let mut nd = vec![0f32; nw * nh * 3];
        let mut nwt = vec![0f32; nw * nh];
        for y in 0..*lh {
            for x in 0..*lw {
                let i = y * lw + x;
                if pwt[i] <= 0.0 {
                    continue;
                }
                let j = (y / 2) * nw + x / 2;
                for c in 0..3 {
                    nd[j * 3 + c] += pd[i * 3 + c] * pwt[i];
                }
                nwt[j] += pwt[i];
            }
        }
        for j in 0..nw * nh {
            if nwt[j] > 0.0 {
                for c in 0..3 {
                    nd[j * 3 + c] /= nwt[j];
                }
                nwt[j] = nwt[j].min(1.0);
            }
        }
        levels.push((nd, nwt, nw, nh));
    }

    // Refine back down, keeping what was measured and taking the rest from the
    // level above.
    for k in (0..levels.len() - 1).rev() {
        let (cd, cwt, cw, ch) = levels[k + 1].clone();
        let (fd, fwt, fw, fh) = &mut levels[k];
        for y in 0..*fh {
            for x in 0..*fw {
                let i = y * *fw + x;
                let here = fwt[i];
                if here >= 1.0 {
                    continue;
                }
                let u = (x as f32 - 0.5) * 0.5;
                let v = (y as f32 - 0.5) * 0.5;
                let (above, above_w) = sample_field(&cd, &cwt, cw, ch, u, v);
                if above_w <= 0.0 {
                    continue;
                }
                for c in 0..3 {
                    fd[i * 3 + c] = fd[i * 3 + c] * here + above[c] * (1.0 - here);
                }
                fwt[i] = here + above_w * (1.0 - here);
            }
        }
    }

    let (d, wt, w, h) = levels.swap_remove(0);
    Some(HueField { d, wt, w, h })
}

/// How far each channel has run out of range.
fn blown_at(px: &[f32], onset: &[f32; 3], limit: &[f32; 3]) -> [f32; 3] {
    [
        smoothstep(onset[0], limit[0], px[0]),
        smoothstep(onset[1], limit[1], px[1]),
        smoothstep(onset[2], limit[2], px[2]),
    ]
}

/// Recover blown highlights from what surrounds them.
fn reconstruct_highlights(img: &mut Image, wb: &[f32; 3]) {
    // Where recovery starts, as a fraction of each channel's own ceiling.
    const ONSET: f32 = 0.96;

    // Each channel clips where the white balance put its saturation point.
    let limit = [wb[0].max(1e-6), wb[1].max(1e-6), wb[2].max(1e-6)];
    let onset = [ONSET * limit[0], ONSET * limit[1], ONSET * limit[2]];

    let Some(hues) = surrounding_hue(img, &onset, &limit) else {
        // No pixel kept all three channels, so there is no colour to carry in.
        for px in img.d.chunks_exact_mut(3) {
            let blown = blown_at(px, &onset, &limit);
            if blown[0] + blown[1] + blown[2] <= 0.0 {
                continue;
            }
            let hi = px[0].max(px[1]).max(px[2]);
            for c in 0..3 {
                px[c] += blown[c] * (hi - px[c]);
            }
        }
        return;
    };

    let w = img.w;
    img.d.par_chunks_exact_mut(w * 3).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let i = x * 3;
            let px = [row[i], row[i + 1], row[i + 2]];
            if px[0] < onset[0] && px[1] < onset[1] && px[2] < onset[2] {
                continue;
            }
            let blown = blown_at(&px, &onset, &limit);
            if blown[0] + blown[1] + blown[2] <= 0.0 {
                continue;
            }

            let mut v = px;

            // One channel gone leaves two that still describe the colour, and
            // green is the one worth rebuilding because it sits between the
            // others in wavelength.
            let mid = 0.5 * (v[0] + v[2]);
            v[1] += blown[1] * (mid - v[1]).max(0.0);

            // How far gone the pixel is overall: its second most blown channel.
            let mut order = blown;
            order.sort_by(|a, b| b.partial_cmp(a).unwrap());
            let core = order[1];
            if core <= 0.0 {
                row[i..i + 3].copy_from_slice(&v);
                continue;
            }

            let hue = hues.at(x, y);
            let (mut scale, mut anchor) = (0.0f32, 0.0f32);
            for c in 0..3 {
                let known = 1.0 - blown[c];
                if known > 0.0 && hue[c] > 1e-4 {
                    scale += known * v[c] / hue[c];
                    anchor += known;
                }
            }
            let hi = v[0].max(v[1]).max(v[2]);
            let scale = if anchor > 1e-4 { scale / anchor } else { 0.0 };
            // Brightness washes colour out, so the hue at the rim of a blown
            // sun is the most saturated it ever gets and the core really is
            // white.
            let trust = (0.5 * anchor).clamp(0.0, 1.0);
            for c in 0..3 {
                // Bounded at both ends: below by where it already is, which is
                // its ceiling, and above by the brightest channel the pixel
                // still has.
                let from_neighbours = (scale * hue[c]).clamp(v[c], hi);
                let want = from_neighbours * trust + hi * (1.0 - trust);
                // Only as far as the channel itself is gone: one the sensor
                // recorded is the best evidence there is, and pulling it
                // toward the blown ones bleaches the colour out.
                v[c] += core * blown[c] * (want - v[c]);
            }
            row[i..i + 3].copy_from_slice(&v);
        }
    });
}

/// dcraw's `cam_xyz_coeff`: compose with the sRGB primaries, normalise each
/// row to unit sum (so neutral camera values stay neutral), then invert.
fn cam_to_srgb(xyz_to_cam: &Mat3) -> Mat3 {
    let mut cam_rgb = xyz_to_cam.mul(&kit::SRGB_TO_XYZ).0;
    for row in cam_rgb.iter_mut() {
        let num: f32 = row.iter().sum();
        if num.abs() > 1e-9 {
            for v in row.iter_mut() {
                *v /= num;
            }
        }
    }
    Matrix3(cam_rgb).inverse(1e-12).unwrap_or(Mat3::IDENTITY)
}

// Demosaicing

/// The demosaic for whatever pattern the sensor has.
pub fn demosaic_any(cfa: &Plane, pattern: &CFA, x0: usize, y0: usize, w: usize, h: usize) -> Image {
    if pattern.width == 2 && pattern.height == 2 {
        demosaic(cfa, pattern, x0, y0, w, h)
    } else if pattern.width == 6 && pattern.height == 6 {
        xtrans(cfa, pattern, x0, y0, w, h)
    } else {
        demosaic_pattern(cfa, pattern, x0, y0, w, h)
    }
}

/// The border Markesteijn's algorithm does not fill, rounded up to whole X-Trans
/// patterns.
const XTRANS_EDGE: usize = 18;

/// Demosaic an X-Trans mosaic, with Markesteijn's algorithm, in square roots for
/// the reasons `demosaic` gives.
fn xtrans(cfa: &Plane, pattern: &CFA, x0: usize, y0: usize, w: usize, h: usize) -> Image {
    use rawler::imgop::sensor::{xtrans::markesteijn::XTransMarkesteijnDemosaic, Demosaic};
    use rawler::imgop::{Dim2, Point, Rect};
    // Past the sensor's edge, the photosite whole patterns back inside.
    let inside = |i: usize, from: usize, n: usize| {
        let at = (from + i) as isize - XTRANS_EDGE as isize;
        let over = (-at).max(at - (n as isize - 1)).max(0);
        let back = (over + 5) / 6 * 6;
        if at < 0 { (at + back) as usize } else { (at - back) as usize }
    };
    let (pw, ph) = (w + 2 * XTRANS_EDGE, h + 2 * XTRANS_EDGE);
    let columns: Vec<usize> = (0..pw).map(|x| inside(x, x0, cfa.w)).collect();
    let mut roots = Vec::with_capacity(pw * ph);
    for y in 0..ph {
        let row = &cfa.d[inside(y, y0, cfa.h) * cfa.w..][..cfa.w];
        roots.extend(columns.iter().map(|x| root(row[*x] + ROOT_FROM)));
    }
    let roots = rawler::pixarray::PixF32::new_with(roots, pw, ph);
    let whole = Rect::new(Point::new(0, 0), Dim2::new(pw, ph));
    let mut colour = XTransMarkesteijnDemosaic::new_pass_1()
        .demosaic(&roots, &pattern.shift(x0, y0), &Default::default(), whole);
    drop(roots);
    // Moved up over the border, in place: a large sensor leaves no room for two.
    for y in 0..h {
        let from = (y + XTRANS_EDGE) * pw + XTRANS_EDGE;
        for x in 0..w {
            colour.data[y * w + x] = colour.data[from + x].map(light);
        }
    }
    colour.data.truncate(w * h);
    Image { w, h, d: colour.data.into_flattened() }
}

/// Demosaic any RGB pattern, by colour difference.
pub fn demosaic_pattern(cfa: &Plane, pattern: &CFA, x0: usize, y0: usize, w: usize, h: usize) -> Image {
    let colour = |x: i64, y: i64| -> usize {
        pattern.color_at((y0 as i64 + y).max(0) as usize, (x0 as i64 + x).max(0) as usize).min(2)
    };
    let inside = |x: i64, y: i64| -> bool {
        let (xx, yy) = (x0 as i64 + x, y0 as i64 + y);
        xx >= 0 && yy >= 0 && (xx as usize) < cfa.w && (yy as usize) < cfa.h
    };
    let at = |x: i64, y: i64| -> f32 {
        cfa.d[(y0 as i64 + y) as usize * cfa.w + (x0 as i64 + x) as usize]
    };

    // Green everywhere.
    let mut green = Plane::new(w, h);
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let i = y as usize * w + x as usize;
            if colour(x, y) == 1 {
                green.d[i] = at(x, y);
                continue;
            }
            let pair = |dx: i64, dy: i64| -> Option<(f32, f32)> {
                let (ax, ay, bx, by) = (x - dx, y - dy, x + dx, y + dy);
                if inside(ax, ay) && inside(bx, by) && colour(ax, ay) == 1 && colour(bx, by) == 1 {
                    Some((at(ax, ay), at(bx, by)))
                } else {
                    None
                }
            };
            let lines = [pair(1, 0), pair(0, 1)];
            let best = lines.iter().flatten().min_by(|a, b| (a.0 - a.1).abs().total_cmp(&(b.0 - b.1).abs()));
            green.d[i] = match best {
                Some((a, b)) => 0.5 * (a + b),
                None => {
                    let (mut sum, mut n) = (0.0f32, 0.0f32);
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            if (dx, dy) != (0, 0) && inside(x + dx, y + dy) && colour(x + dx, y + dy) == 1 {
                                let wt = if dx == 0 || dy == 0 { 1.0 } else { 0.5 };
                                sum += wt * at(x + dx, y + dy);
                                n += wt;
                            }
                        }
                    }
                    if n > 0.0 { sum / n } else { at(x, y) }
                }
            };
        }
    }

    // Red and blue as a difference from green.
    let mut out = Image::new(w, h);
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let i = y as usize * w + x as usize;
            let g = green.d[i];
            let here = colour(x, y);
            let mut px = [0f32; 3];
            px[1] = g;
            for c in [0usize, 2] {
                if here == c {
                    px[c] = at(x, y);
                    continue;
                }
                let (mut sum, mut n) = (0.0f32, 0.0f32);
                for dy in -2..=2i64 {
                    for dx in -2..=2i64 {
                        let (sx, sy) = (x + dx, y + dy);
                        if sx < 0 || sy < 0 || sx >= w as i64 || sy >= h as i64 || colour(sx, sy) != c {
                            continue;
                        }
                        let wt = 1.0 / (1.0 + (dx * dx + dy * dy) as f32);
                        sum += wt * (at(sx, sy) - green.d[sy as usize * w + sx as usize]);
                        n += wt;
                    }
                }
                px[c] = if n > 0.0 { g + sum / n } else { g };
            }
            out.px_mut()[i] = px;
        }
    }
    out
}

/// A hot photosite reads this many times its surroundings, plus this much.
const HOT_TIMES: f32 = 3.0;
const HOT_OVER: f32 = 0.004;

/// Put the middle of its own colour's neighbours in place of every hot photosite
/// of a Bayer mosaic: one that stands out alone from those of its colour and from
/// the other colours beside it, which a star's light reaches too. How many.
fn mend_hot(cfa: &mut Plane, pattern: &CFA) -> usize {
    let (w, h) = (cfa.w, cfa.h);
    if pattern.width != 2 || pattern.height != 2 || w < 5 {
        return 0;
    }
    let mut found = Vec::new();
    // Whether each place of a row stands out from the four beside it: a cheap test
    // that rules nearly all of them out.
    let n = w - 4;
    let mut alone = vec![0u32; n];
    for y in 2..h.saturating_sub(2) {
        let i = y * w + 2;
        let at = |i: usize| &cfa.d[i..][..n];
        let (here, left, right, up, down) = (at(i), at(i - 1), at(i + 1), at(i - w), at(i + w));
        for x in 0..n {
            let most = (here[x] - HOT_OVER) / HOT_TIMES;
            alone[x] = u32::from((here[x] > HOT_OVER) & (left[x] < most) & (right[x] < most)
                                 & (up[x] < most) & (down[x] < most));
        }
        for (k, some) in alone.chunks(64).enumerate() {
            if some.iter().fold(0, |a, b| a | b) == 0 {
                continue;
            }
            for (x, _) in some.iter().enumerate().filter(|(_, s)| **s != 0) {
                let i = i + 64 * k + x;
                let most = (cfa.d[i] - HOT_OVER) / HOT_TIMES;
                let corners = [i - w - 1, i - w + 1, i + w - 1, i + w + 1];
                let own = [i - 2, i + 2, i - 2 * w, i + 2 * w,
                           i - 2 * w - 2, i - 2 * w + 2, i + 2 * w - 2, i + 2 * w + 2];
                if corners.iter().chain(&own).all(|k| cfa.d[*k] < most) {
                    found.push((i, kit::median(&own.map(|k| cfa.d[k]))));
                }
            }
        }
    }
    for (i, v) in &found {
        cfa.d[*i] = *v;
    }
    found.len()
}

/// Added to the sensor's values before their square root, which a Bayer mosaic is
/// demosaiced in: noise around black stays clear of where it is steep.
const ROOT_FROM: f32 = 0.02;
/// How many rows are demosaiced at a time, and how far around them is read.
const STRIP: usize = 64;
const REACH: usize = 6;

/// The square root of a value lifted by `ROOT_FROM`, its sign kept.
#[inline]
fn root(v: f32) -> f32 {
    v.abs().sqrt().copysign(v)
}

/// The value whose lifted square root this is.
#[inline]
fn light(root: f32) -> f32 {
    root * root.abs() - ROOT_FROM
}

/// A Bayer mosaic to a picture. Green goes where it is missing along the rows or
/// along the columns, whichever its difference from the other colour changes
/// less along, and red and blue by their differences from it; in square roots,
/// where an edge is as far from the bright side as from the dark one.
pub fn demosaic(cfa: &Plane, pattern: &CFA, x0: usize, y0: usize, w: usize, h: usize) -> Image {
    // Past the sensor's edge it is mirrored, which keeps the colours in step.
    let (bw, reach) = (w + 2 * REACH, REACH as isize);
    let columns: Vec<usize> = (0..bw).map(|x| kit::reflect((x0 + x) as isize - reach, cfa.w)).collect();
    let mut out = Image::new(w, h);
    // Strips in parallel, each job with buffers of its own: the strip, and the
    // colour the row has beside green and the one it has not.
    let buffers = || (Strip::new(bw, STRIP + 2 * REACH), vec![0f32; w], vec![0f32; w]);
    out.d.par_chunks_mut(STRIP * w * 3).enumerate()
        .for_each_init(buffers, |(strip_of, beside, other), (strip, rows)| {
        let top = strip * STRIP;
        let bh = rows.len() / (w * 3) + 2 * REACH;
        // Which colour each place of the strip is: two by two, as `REACH` is even.
        let phase: [[usize; 2]; 2] = std::array::from_fn(|y| std::array::from_fn(|x| {
            pattern.color_at(y0 + top + y, x0 + x)
        }));
        // Where green is in each of two rows.
        let greens = phase.map(|row| usize::from(row[0] != 1));
        for (y, row) in strip_of.root[..bw * bh].chunks_exact_mut(bw).enumerate() {
            let from = &cfa.d[kit::reflect((y0 + top + y) as isize - reach, cfa.h) * cfa.w..][..cfa.w];
            for (v, x) in row.iter_mut().zip(&columns) {
                *v = from[*x] + ROOT_FROM;
            }
            for v in row.iter_mut() {
                *v = root(*v);
            }
        }
        strip_of.find_green(greens, bh);
        let Strip { root, green, less, .. } = &*strip_of;
        for (y, line) in rows.chunks_exact_mut(w * 3).enumerate() {
            let y = y + REACH;
            let at = |dy: usize, dx: usize| &less[(y + dy - 1) * bw + REACH + dx - 1..][..w];
            let (nw, n, ne) = (at(0, 0), at(0, 1), at(0, 2));
            let (west, east) = (at(1, 0), at(1, 2));
            let (sw, s, se) = (at(2, 0), at(2, 1), at(2, 2));
            let green = &green[y * bw + REACH..][..w];
            let root = &root[y * bw + REACH..][..w];
            for x in 0..w {
                let diagonal = green[x] - 0.25 * (nw[x] + ne[x] + sw[x] + se[x]);
                let across = green[x] - 0.5 * (west[x] + east[x]);
                let down = green[x] - 0.5 * (n[x] + s[x]);
                let is_green = x & 1 == greens[y & 1];
                beside[x] = if is_green { across } else { root[x] };
                other[x] = if is_green { down } else { diagonal };
            }
            let (red, blue) = if phase[y & 1][1 - greens[y & 1]] == 0 { (&*beside, &*other) }
                              else { (&*other, &*beside) };
            for (((px, r), g), b) in line.as_chunks_mut::<3>().0.iter_mut().zip(red).zip(green).zip(blue) {
                *px = [light(*r), light(*g), light(*b)];
            }
        }
    });
    out
}

/// What a strip is demosaiced in, kept from one strip to the next. The outer
/// `REACH` is only there to be read.
struct Strip {
    w: usize,
    root: Vec<f32>,
    /// Green less the other colour, along the rows and along the columns, and how
    /// much that changes along its own way.
    across: Vec<f32>,
    down: Vec<f32>,
    by_row: Vec<f32>,
    by_column: Vec<f32>,
    /// Green everywhere, and it less what the sensor read.
    green: Vec<f32>,
    less: Vec<f32>,
    room: [Vec<f32>; 2],
}

impl Strip {
    fn new(w: usize, h: usize) -> Strip {
        let plane = || vec![0f32; w * h];
        Strip { w, root: plane(), across: plane(), down: plane(), by_row: plane(),
                by_column: plane(), green: plane(), less: plane(), room: [plane(), plane()] }
    }

    /// The green of the strip's first `h` rows, from their square roots.
    fn find_green(&mut self, greens: [usize; 2], h: usize) {
        let (w, n) = (self.w, self.w * h);
        let Strip { root, across, down, by_row, by_column, green, less, room, .. } = self;
        let root = &root[..n];
        less_other(across, root, greens, w, 1);
        less_other(down, root, greens, w, w);
        change(by_row, room, &across[..n], w, 1);
        change(by_column, room, &down[..n], w, w);
        green[..n].copy_from_slice(root);
        let m = w - 2 * (REACH - 1);
        for y in REACH - 1..h - REACH + 1 {
            let i = y * w + REACH - 1;
            let [a0, a1, a2, a3, a4] = five(across, i, 1, m);
            let [d0, d1, d2, d3, d4] = five(down, i, w, m);
            let (by_row, by_column, root) = (&by_row[i..][..m], &by_column[i..][..m], &root[i..][..m]);
            let out = &mut green[i..][..m];
            for x in 0..m {
                let weight = |c: f32| 1.0 / ((c + 1e-4) * (c + 1e-4));
                let (r, c) = (weight(by_row[x]), weight(by_column[x]));
                let along_row = 0.125 * (a0[x] + 2.0 * (a1[x] + a2[x] + a3[x]) + a4[x]);
                let along_column = 0.125 * (d0[x] + 2.0 * (d1[x] + d2[x] + d3[x]) + d4[x]);
                let found = root[x] + (r * along_row + c * along_column) / (r + c);
                out[x] = if (x + REACH - 1) & 1 == greens[y & 1] { root[x] } else { found };
            }
        }
        for ((l, g), r) in less.iter_mut().zip(&green[..n]).zip(root) {
            *l = g - r;
        }
    }
}

/// Five runs of `m` values, `step` apart, the middle one from `i`.
fn five(d: &[f32], i: usize, step: usize, m: usize) -> [&[f32]; 5] {
    std::array::from_fn(|k| &d[i + k * step - 2 * step..][..m])
}

/// Green less the other colour, along a `step`.
fn less_other(out: &mut [f32], root: &[f32], greens: [usize; 2], w: usize, step: usize) {
    let m = w - 4;
    for y in 2..root.len() / w - 2 {
        let i = y * w + 2;
        let [a, b, c, d, e] = five(root, i, step, m);
        let out = &mut out[i..][..m];
        for x in 0..m {
            let guess = 0.5 * (b[x] + c[x] + d[x]) - 0.25 * (a[x] + e[x]);
            out[x] = if x & 1 == greens[y & 1] { c[x] - guess } else { guess - c[x] };
        }
    }
}

/// How much `d` changes along a `step`, over five by five.
fn change(out: &mut [f32], [g, rows]: &mut [Vec<f32>; 2], d: &[f32], w: usize, step: usize) {
    let n = d.len();
    let (from, to) = (&d[..n - 2 * step], &d[2 * step..]);
    for ((g, a), b) in g[step..].iter_mut().zip(from).zip(to) {
        *g = (a - b).abs();
    }
    g[..step].fill(0.0);
    g[n - step..n].fill(0.0);
    let m = w - 4;
    for i in (2..n).step_by(w) {
        let [a, b, c, d, e] = five(g, i, 1, m);
        for (x, v) in rows[i..][..m].iter_mut().enumerate() {
            *v = a[x] + b[x] + c[x] + d[x] + e[x];
        }
    }
    let m = n - 4 * w;
    let [a, b, c, d, e] = five(rows, 2 * w, w, m);
    for (x, v) in out[2 * w..][..m].iter_mut().enumerate() {
        *v = a[x] + b[x] + c[x] + d[x] + e[x];
    }
}

// Orientation
/// Maps a destination pixel to a source pixel, given the *source* size.
type Source = fn(usize, usize, usize, usize) -> (usize, usize);

/// Whether an orientation swaps width and height, and where each pixel of the
/// turned picture comes from; `None` when nothing moves.
fn turning(o: Orientation) -> Option<(bool, Source)> {
    use Orientation::*;
    Some(match o {
        Normal | Unknown => return None,
        HorizontalFlip => (false, |x, y, w, _| (w - 1 - x, y)),
        Rotate180 => (false, |x, y, w, h| (w - 1 - x, h - 1 - y)),
        VerticalFlip => (false, |x, y, _, h| (x, h - 1 - y)),
        Transpose => (true, |x, y, _, _| (y, x)),
        Rotate90 => (true, |x, y, _, h| (y, h - 1 - x)),
        Transverse => (true, |x, y, w, h| (w - 1 - y, h - 1 - x)),
        Rotate270 => (true, |x, y, w, _| (w - 1 - y, x)),
    })
}

fn orient(img: Image, o: Orientation) -> Image {
    let Some((swap, f)) = turning(o) else { return img };
    let (ow, oh) = if swap { (img.h, img.w) } else { (img.w, img.h) };
    let mut out = Image::new(ow, oh);
    for y in 0..oh {
        for x in 0..ow {
            let (sx, sy) = f(x, y, img.w, img.h);
            let si = (sy.min(img.h - 1) * img.w + sx.min(img.w - 1)) * 3;
            let di = (y * ow + x) * 3;
            out.d[di..di + 3].copy_from_slice(&img.d[si..si + 3]);
        }
    }
    out
}

/// `orient` for one byte a pixel, `w` by `h` before turning. An empty plane
/// stays empty.
fn orient_plane(plane: Vec<u8>, w: usize, h: usize, o: Orientation) -> Vec<u8> {
    let Some((swap, f)) = turning(o).filter(|_| !plane.is_empty()) else { return plane };
    let ow = if swap { h } else { w };
    (0..plane.len()).map(|i| {
        let (sx, sy) = f(i % ow, i / ow, w, h);
        plane[sy.min(h - 1) * w + sx.min(w - 1)]
    }).collect()
}

// EXIF
fn read_exif(bytes: &[u8]) -> Meta {
    let mut m = Meta {
        iso: 100.0,
        aperture: 8.0,
        focal_mm: 50.0,
        focal35_mm: 0.0,
        shutter_s: 1.0 / 125.0,
        ..Default::default()
    };
    let reader = exif::Reader::new();
    let mut cursor = std::io::Cursor::new(bytes);
    let exif = match reader.read_from_container(&mut cursor) {
        Ok(e) => e,
        Err(_) => return m,
    };
    use exif::{In, Tag};
    let text = |tag: Tag| -> String {
        exif.get_field(tag, In::PRIMARY)
            .map(|f| f.display_value().to_string().trim_matches('"').to_string())
            .unwrap_or_default()
    };
    let num = |tag: Tag| -> Option<f32> {
        exif.get_field(tag, In::PRIMARY).and_then(|f| match &f.value {
            exif::Value::Rational(v) if !v.is_empty() => Some(v[0].to_f32()),
            exif::Value::SRational(v) if !v.is_empty() => Some(v[0].to_f32()),
            exif::Value::Short(v) if !v.is_empty() => Some(v[0] as f32),
            exif::Value::Long(v) if !v.is_empty() => Some(v[0] as f32),
            exif::Value::Float(v) if !v.is_empty() => Some(v[0]),
            exif::Value::Double(v) if !v.is_empty() => Some(v[0] as f32),
            _ => None,
        })
    };
    m.make = text(Tag::Make);
    m.model = text(Tag::Model);
    m.lens_model = text(Tag::LensModel);
    if let Some(v) = num(Tag::PhotographicSensitivity) {
        m.iso = v;
    }
    if let Some(v) = num(Tag::FNumber) {
        m.aperture = v;
    }
    if let Some(v) = num(Tag::FocalLength) {
        m.focal_mm = v;
    }
    if let Some(v) = num(Tag::FocalLengthIn35mmFilm) {
        m.focal35_mm = v;
    }
    if let Some(v) = num(Tag::ExposureTime) {
        m.shutter_s = v;
    }
    if let Some(v) = num(Tag::ExposureBiasValue) {
        m.exposure_comp = v;
    }
    if let Some(v) = num(Tag::Flash) {
        m.flash = (v as i32) % 2 == 1;
    }
    if let Some(v) = num(Tag::WhiteBalance) {
        m.camera_auto_wb = Some(v == 0.0);
    }
    if let Some(v) = num(Tag::Orientation) {
        m.orientation = v as u16;
    }
    // DateTimeOriginal is when the photograph was taken.
    for tag in [Tag::DateTimeOriginal, Tag::DateTime] {
        if let Some(field) = exif.get_field(tag, In::PRIMARY) {
            if let exif::Value::Ascii(ref v) = field.value {
                if let Some(when) = v.first().and_then(|a| exif::DateTime::from_ascii(a).ok()) {
                    m.captured_s = epoch_seconds(&when);
                    break;
                }
            }
        }
    }
    m
}

/// A civil date and time as seconds from 1970, ignoring leap seconds and time
/// zones alike.
fn epoch_seconds(t: &exif::DateTime) -> i64 {
    let (y, m, d) = (t.year as i64, t.month as i64, t.day as i64);
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + t.hour as i64 * 3_600 + t.minute as i64 * 60 + t.second as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sonys_cipher_comes_undone() {
        for b in 0..249u32 {
            assert_eq!(sony_decipher((b * b * b % 249) as u8) as u32, b);
        }
        assert_eq!(sony_decipher(255), 255);
    }

    /// The capture time is the only thing that tells two frames of one burst
    /// apart from two photographs of different things, so the arithmetic that
    /// produces it is worth pinning to known answers.
    #[test]
    fn a_civil_date_becomes_the_right_instant() {
        let at = |y, mo, d, h, mi, s| epoch_seconds(&::exif::DateTime {
            year: y, month: mo, day: d, hour: h, minute: mi, second: s,
            nanosecond: None, offset: None,
        });
        assert_eq!(at(1970, 1, 1, 0, 0, 0), 0, "the epoch itself");
        assert_eq!(at(2000, 1, 1, 0, 0, 0), 946_684_800, "a century boundary that is a leap year");
        assert_eq!(at(2024, 2, 29, 12, 0, 0), 1_709_208_000, "a leap day");
        assert_eq!(at(2026, 9, 22, 9, 7, 40), 1_790_068_060, "the sample bracket");
        // What the grouping actually reads: the gap between two frames.
        assert_eq!(at(2026, 9, 22, 9, 7, 41) - at(2026, 9, 22, 9, 7, 40), 1);
        assert_eq!(at(2026, 9, 12, 19, 59, 16) - at(2026, 9, 12, 19, 50, 51), 505);
    }

    /// A highlight that clipped in every channel must come out neutral, not
    /// tinted by the inverse of the white balance.
    #[test]
    fn blown_highlights_go_white() {
        let wb = [1.0f32, 0.37, 0.52];
        let mut img = Image::new(3, 1);
        // fully clipped: each channel sitting on its own ceiling
        img.d[0..3].copy_from_slice(&[1.0, 0.37, 0.52]);
        // a genuinely red subject: only red is at its limit
        img.d[3..6].copy_from_slice(&[1.0, 0.05, 0.04]);
        // an ordinary midtone, nowhere near any ceiling
        img.d[6..9].copy_from_slice(&[0.30, 0.12, 0.18]);
        reconstruct_highlights(&mut img, &wb);

        let spread = |px: &[f32]| {
            px[0].max(px[1]).max(px[2]) / px[0].min(px[1]).min(px[2]).max(1e-6)
        };
        assert!(spread(&img.d[0..3]) < 1.02, "clipped pixel still tinted: {:?}", &img.d[0..3]);
        assert!(img.d[0] > 0.98, "clipped pixel should be white: {:?}", &img.d[0..3]);
        // the red subject keeps its colour
        assert!(img.d[4] < 0.1 && img.d[5] < 0.1, "red subject was neutralised: {:?}", &img.d[3..6]);
        // and an ordinary pixel is untouched
        assert_eq!(&img.d[6..9], &[0.30, 0.12, 0.18]);
    }

    /// A blown region has to keep the colour of what is around it rather than
    /// going grey in the middle.
    #[test]
    fn a_blown_region_keeps_the_colour_around_it() {
        let wb = [1.0f32, 0.36, 0.55];
        let (w, h) = (64usize, 64usize);
        let mut img = Image::new(w, h);
        // A warm sky, every channel comfortably inside its own ceiling.
        let sky = [0.30f32, 0.20, 0.12];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 3;
                img.d[i..i + 3].copy_from_slice(&sky);
                let (dx, dy) = (x as f32 - 32.0, y as f32 - 24.0);
                if dx * dx + dy * dy < 12.0 * 12.0 {
                    // Green and blue sitting on their ceilings, red still
                    // climbing: two channels gone and one measurement left.
                    img.d[i..i + 3].copy_from_slice(&[0.80, wb[1], wb[2]]);
                }
            }
        }
        reconstruct_highlights(&mut img, &wb);

        let middle = {
            let i = (24 * w + 32) * 3;
            [img.d[i], img.d[i + 1], img.d[i + 2]]
        };
        assert!(middle[1] > wb[1] && middle[2] > wb[2],
                "the lost channels should have been rebuilt, not left at their \
                 ceilings: {middle:?}");
        assert!(middle[0] > middle[1] && middle[0] > middle[2],
                "the warmth of the surrounding sky should have carried inward: {middle:?}");
        let spread = middle[0] / middle[1].min(middle[2]).max(1e-6);
        assert!(spread > 1.05, "the middle went neutral, which is the flat disc \
                 this exists to avoid: {middle:?}");
        // And the sky itself is none of this function's business.
        let corner = [img.d[0], img.d[1], img.d[2]];
        assert_eq!(corner, sky, "an unblown pixel was touched: {corner:?}");
        // Red was measured, not guessed: it is the best evidence of the colour
        // there is, and pulling it toward the blown channels bleaches it.
        assert!((middle[0] - 0.80).abs() < 1e-6, "the measured red moved to {}", middle[0]);
    }

    /// With nothing unblown anywhere there is no colour to carry and no
    /// brightness to anchor, and neutral is the only honest answer.
    #[test]
    fn a_frame_with_nothing_left_goes_neutral() {
        let wb = [1.0f32, 0.36, 0.55];
        let mut img = Image::new(8, 8);
        for px in img.d.chunks_exact_mut(3) {
            px.copy_from_slice(&[1.0, wb[1], wb[2]]);
        }
        reconstruct_highlights(&mut img, &wb);
        for px in img.d.chunks_exact(3) {
            let spread = px[0].max(px[1]).max(px[2]) / px[0].min(px[1]).min(px[2]).max(1e-6);
            assert!(spread < 1.02, "a wholly blown frame should be white: {px:?}");
        }
    }

    /// Anything that is really a file offset has to be left behind: it points
    /// into the raw, and the export is not the raw.
    #[test]
    fn offsets_into_the_original_are_not_copied() {
        // A Sony ARW header carrying DNGPrivateData and a MakerNote, both of
        // which are positions in the file rather than facts about the picture.
        let entries = collect_exif(include_bytes!("testdata/offsets.exif"));
        for tag in [0xC634u16, 0x927C] {
            assert!(!entries.iter().any(|e| e.tag == tag),
                    "tag 0x{tag:04X} is a file offset and must not be copied");
        }
        // and the ordinary description of the photograph is still there
        assert!(entries.iter().any(|e| e.tag == 0x010F), "the make was lost");
    }

    /// Mosaic a known image and demosaic it back.
    fn round_trip(method: fn(&Plane, &CFA, usize, usize, usize, usize) -> Image,
                  truth: &Image, cfa: &CFA) -> Image {
        let mut plane = Plane::new(truth.w, truth.h);
        for y in 0..truth.h {
            for x in 0..truth.w {
                let c = cfa.color_at(y, x).min(2);
                plane.d[y * truth.w + x] = truth.d[(y * truth.w + x) * 3 + c];
            }
        }
        method(&plane, cfa, 0, 0, truth.w, truth.h)
    }

    /// An X-Trans mosaic keeps its colours wherever the area starts, and has no
    /// colour along an edge that has none.
    #[test]
    fn an_xtrans_mosaic_is_demosaiced() {
        let cfa = CFA::new("GBGGRGRGRBGBGBGGRGGRGGBGBGBRGRGRGGBG");
        let (w, h) = (96usize, 90usize);
        let grey = |x: usize, y: usize| if y * 3 + x > 190 { 0.7 } else { 0.05 };
        for (x0, y0) in [(0, 0), (1, 0), (3, 4), (5, 5)] {
            let mut flat = Plane::new(w + x0, h + y0);
            let mut edge = flat.clone();
            for y in 0..flat.h {
                for x in 0..flat.w {
                    flat.d[y * flat.w + x] = [0.6, 0.4, 0.1][cfa.color_at(y, x)];
                    edge.d[y * flat.w + x] = grey(x, y);
                }
            }
            for px in demosaic_any(&flat, &cfa, x0, y0, w, h).px() {
                assert!((0..3).all(|c| (px[c] - [0.6, 0.4, 0.1][c]).abs() < 0.01), "{x0},{y0}: {px:?}");
            }
            let out = demosaic_any(&edge, &cfa, x0, y0, w, h);
            let mean = out.px().iter().map(|p| (p[0] - p[1]).abs() + (p[2] - p[1]).abs()).sum::<f32>()
                / (w * h) as f32;
            assert!(mean < 0.02, "{x0},{y0}: colour {mean}");
        }
    }

    /// A photosite alone in the dark is mended; a star, which lights those beside
    /// it, and noise are not.
    #[test]
    fn a_hot_photosite_is_mended_and_a_star_is_not() {
        let cfa = CFA::new("RGGB");
        let dark = || {
            let mut p = Plane::new(40, 40);
            for (i, v) in p.d.iter_mut().enumerate() {
                *v = 0.001 * (1.0 + 0.8 * ((i * 7919 % 101) as f32 / 101.0 - 0.5));
            }
            p
        };
        let mut noise = dark();
        assert_eq!(mend_hot(&mut noise, &cfa), 0);
        let mut hot = dark();
        hot.d[20 * 40 + 20] = 0.3;
        assert_eq!(mend_hot(&mut hot, &cfa), 1);
        assert!(hot.d[20 * 40 + 20] < 0.002);
        let mut star = dark();
        for (dx, dy, v) in [(0i32, 0i32, 0.3f32), (1, 0, 0.14), (-1, 0, 0.14), (0, 1, 0.14), (0, -1, 0.14)] {
            star.d[((20 + dy) * 40 + 20 + dx) as usize] = v;
        }
        assert_eq!(mend_hot(&mut star, &cfa), 0);
    }

    /// A sharp edge between two greys, at any angle, comes out with no ring
    /// around it and hardly any colour.
    #[test]
    fn a_sharp_edge_gets_no_ring_and_no_colour() {
        let cfa = CFA::new("RGGB");
        let (w, h) = (96usize, 96usize);
        for angle in [0.0f32, 0.3, 0.785, 1.2, 1.571] {
            let (s, c) = angle.sin_cos();
            let mut plane = Plane::new(w, h);
            for (i, v) in plane.d.iter_mut().enumerate() {
                let (x, y) = ((i % w) as f32 - 48.0, (i / w) as f32 - 48.0);
                *v = if x * c + y * s > 0.0 { 0.8 } else { 0.02 };
            }
            let out = demosaic(&plane, &cfa, 8, 8, 80, 80);
            let (lo, hi) = out.d.iter().fold((f32::MAX, f32::MIN), |(l, h), v| (l.min(*v), h.max(*v)));
            assert!(lo > -0.03 && hi < 1.1, "at {angle} it rang from {lo} to {hi}");
            let coloured = out.px().iter().map(|p| (p[0] - p[2]).abs()).sum::<f32>() / 6400.0;
            assert!(coloured < 0.006, "at {angle} it was coloured by {coloured}");
        }
    }

    /// A flat field has one right answer and every interpolator must find it.
    #[test]
    fn flat_field_survives_demosaic() {
        let cfa = CFA::new("RGGB");
        let (w, h) = (32usize, 24usize);
        let colour = [0.4f32, 0.55, 0.3];
        let mut truth = Image::new(w, h);
        for px in truth.d.chunks_exact_mut(3) {
            px.copy_from_slice(&colour);
        }
        let got = round_trip(demosaic, &truth, &cfa);
        // The border reads clamped neighbours, so judge the interior.
        for y in 2..h - 2 {
            for x in 2..w - 2 {
                for c in 0..3 {
                    let v = got.d[(y * w + x) * 3 + c];
                    assert!((v - colour[c]).abs() < 1e-4,
                            "shifted a flat field at {x},{y} channel {c}: {v} against {}",
                            colour[c]);
                }
            }
        }
    }

    /// The interpolated channels must actually track the sensor, not merely
    /// average it.
    #[test]
    fn horizontal_ramp_survives_demosaic() {
        let cfa = CFA::new("RGGB");
        let (w, h) = (48usize, 16usize);
        let mut truth = Image::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = 0.1 + 0.6 * (x as f32 / w as f32);
                for c in 0..3 {
                    truth.d[(y * w + x) * 3 + c] = v;
                }
            }
        }
        let got = round_trip(demosaic, &truth, &cfa);
        for y in 2..h - 2 {
            for x in 2..w - 2 {
                let i = (y * w + x) * 3;
                let want = truth.d[i];
                for c in 0..3 {
                    assert!((got.d[i + c] - want).abs() < 2e-3,
                            "lost a linear ramp at {x},{y} channel {c}");
                }
            }
        }
    }

    const XTRANS: &str = "GGRGGBGGBGGRBRGRBGGGBGGRGGRGGBRBGBRG";

    /// An X-Trans sensor looking at a flat colour and at a grey ramp.
    #[test]
    fn xtrans_stays_grey_and_flat() {
        let cfa = CFA::new(XTRANS);
        let (w, h) = (48usize, 36usize);
        let mut flat = Image::new(w, h);
        let colour = [0.4f32, 0.55, 0.3];
        for px in flat.d.chunks_exact_mut(3) {
            px.copy_from_slice(&colour);
        }
        let got = round_trip(demosaic_any, &flat, &cfa);
        for (i, px) in got.d.chunks_exact(3).enumerate() {
            for c in 0..3 {
                assert!((px[c] - colour[c]).abs() < 1e-4,
                        "flat field shifted at {} channel {c}: {}", i, px[c]);
            }
        }
        let bayer = round_trip(demosaic, &flat, &cfa);
        let wrong = bayer.d.chunks_exact(3).map(|px| (0..3).map(|c| (px[c] - colour[c]).abs())
            .fold(0.0f32, f32::max)).fold(0.0f32, f32::max);
        assert!(wrong > 0.05, "the Bayer kernels were expected to fail on X-Trans: {wrong}");

        let mut ramp = Image::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = 0.1 + 0.6 * ((x + y) as f32 / (w + h) as f32);
                for c in 0..3 {
                    ramp.d[(y * w + x) * 3 + c] = v;
                }
            }
        }
        let spread = |img: &Image| -> f32 {
            let mut worst = 0f32;
            for y in 3..h - 3 {
                for x in 3..w - 3 {
                    let px = &img.d[(y * w + x) * 3..(y * w + x) * 3 + 3];
                    worst = worst.max(px[0].max(px[1]).max(px[2]) - px[0].min(px[1]).min(px[2]));
                }
            }
            worst
        };
        let ours = spread(&round_trip(demosaic_any, &ramp, &cfa));
        assert!(ours < 0.01, "false colour on a grey X-Trans ramp: {ours}");
    }

    /// The same thing through the real Bayer path.
    #[test]
    fn blown_bayer_region_develops_to_white() {
        let wb = [1.0f32, 0.37, 0.52];
        let cfa = CFA::new("RGGB");
        let (w, h) = (96usize, 32usize);
        let grey = 0.2f32;

        // Three vertical bands: a blown neutral, a well-exposed neutral, and a
        // genuinely saturated red that happens to blow only its red channel.
        let mut plane = Plane::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let c = cfa.color_at(y, x).min(2);
                plane.d[y * w + x] = if x < 32 {
                    wb[c] // every photosite on its own ceiling
                } else if x < 64 {
                    grey // neutral: equal after the white balance, by definition
                } else {
                    [1.0, 0.05, 0.04][c] // red at its limit, the rest nowhere near
                };
            }
        }

        let mut img = demosaic(&plane, &cfa, 0, 0, w, h);
        let at = |img: &Image, x: usize| {
            let i = ((h / 2) * w + x) * 3;
            [img.d[i], img.d[i + 1], img.d[i + 2]]
        };
        let cast = |p: [f32; 3]| p[0].max(p[1]).max(p[2]) / p[0].min(p[1]).min(p[2]).max(1e-6);

        let blown_before = at(&img, 16);
        assert!(cast(blown_before) > 2.5,
                "the bug this fixes did not reproduce: {blown_before:?}");

        reconstruct_highlights(&mut img, &wb);
        let blown = at(&img, 16);
        let neutral = at(&img, 48);
        let red = at(&img, 80);

        assert!(cast(blown) < 1.02, "blown region still tinted: {blown:?}");
        assert!(blown.iter().all(|v| *v > 0.98), "blown region is not white: {blown:?}");
        assert!(neutral.iter().all(|v| (*v - grey).abs() < 1e-3),
                "a well-exposed neutral was altered: {neutral:?}");
        assert!(red[0] > 0.9 && red[1] < 0.1 && red[2] < 0.1,
                "a saturated red subject was neutralised: {red:?}");

        // White in the camera's own space is only white in the picture because
        // the matrix carries neutrals through unchanged.
        let sony = Matrix3([[0.6912, -0.1503, -0.0645], [-0.4472, 1.2370, 0.2313],
                            [-0.0819, 0.1706, 0.5785]]);
        let m = cam_to_srgb(&sony);
        let out = [m[0][0] + m[0][1] + m[0][2],
                   m[1][0] + m[1][1] + m[1][2],
                   m[2][0] + m[2][1] + m[2][2]];
        assert!(cast(out) < 1.01, "camera neutral drifted through the matrix: {out:?}");
    }

    /// A linear DNG is demosaiced but not developed.
    #[test]
    fn a_linear_raw_is_balanced_and_matrixed() {
        let d65 = Matrix3([[0.6972f32, -0.2408, -0.06], [-0.433, 1.2101, 0.2515], [-0.0388, 0.1277, 0.5847]]);
        let wb = [2.0f32, 1.0, 1.6];
        // A grey card as the sensor saw it: the reciprocal of the balance.
        let grey = [0.2 / wb[0], 0.2 / wb[1], 0.2 / wb[2]];
        let red = [0.3f32, 0.05, 0.02];
        let (w, h) = (8usize, 4usize);
        let mut data = Vec::new();
        for i in 0..w * h {
            let px = if i < w * h / 2 { grey } else { red };
            data.extend(px.iter().map(|v| 64.0 + v * (4095.0 - 64.0)));
        }
        let raw = raw::Raw::synthetic(w, h, data, raw::Layout::Linear, wb, vec![(6504.0, d65)],
                                      64.0, 4095.0);
        let out = develop_raw(&raw, Meta::default(), None).img;
        let g = &out.d[0..3];
        let cast = g.iter().cloned().fold(0.0f32, f32::max) / g.iter().cloned().fold(f32::MAX, f32::min).max(1e-6);
        assert!(cast < 1.02, "a grey card came out tinted: {g:?}");
        let r = &out.d[(w * h - 1) * 3..w * h * 3];
        let passthrough = [red[0] * wb[0], red[1] * wb[1], red[2] * wb[2]];
        let moved = (0..3).map(|c| (r[c] / r[1].max(1e-6) - passthrough[c] / passthrough[1]).abs())
            .fold(0.0f32, f32::max);
        assert!(moved > 0.1, "the matrix was skipped: {r:?} against {passthrough:?}");
    }

    /// Under daylight the daylight matrix, under a lamp the tungsten one.
    #[test]
    fn the_matrix_follows_the_light() {
        let d65 = Matrix3([[0.6972f32, -0.2408, -0.06], [-0.433, 1.2101, 0.2515], [-0.0388, 0.1277, 0.5847]]);
        let a = Matrix3([[0.793f32, -0.406, 0.0417], [-0.374, 1.1119, 0.3015], [-0.0202, 0.0741, 0.6896]]);
        let matrices = vec![(2856.0f32, a), (6504.0, d65)];
        let balance_under = |m: &Mat3, white: [f32; 3]| -> [f32; 3] {
            let n = m.apply(white);
            [n[1] / n[0], 1.0, n[1] / n[2]]
        };
        let worst = |got: Mat3, want: Mat3| -> f32 {
            (0..9).map(|k| (got[k / 3][k % 3] - want[k / 3][k % 3]).abs()).fold(0.0, f32::max)
        };
        let noon = scene_matrix(&matrices, &balance_under(&d65, [0.9505, 1.0, 1.0888]));
        assert!(worst(noon, d65) < 0.01, "daylight did not get the daylight matrix: {noon:?}");
        let lamp = scene_matrix(&matrices, &balance_under(&a, [1.0985, 1.0, 0.3558]));
        assert!(worst(lamp, a) < 0.01, "tungsten did not get the tungsten matrix: {lamp:?}");
        let one = scene_matrix(&matrices[1..], &[2.0, 1.0, 1.5]);
        assert_eq!(one, d65, "a single matrix must be used as it is");
    }
}

/// Everything in the original file worth carrying into the exported one.
pub fn collect_exif(bytes: &[u8]) -> Vec<crate::exif::Entry> {
    use crate::exif::{Entry, Ifd, Value};

    // Tags describing the raw's storage, or that we write ourselves.
    const SKIP_PRIMARY: &[u16] = &[
        // NewSubfileType and SubfileType.
        0x00FE, 0x00FF,
        0x0100, 0x0101, 0x0102, 0x0103, 0x0106, 0x0107, 0x0111, 0x0112, 0x0115, 0x0116,
        0x0117, 0x011C, 0x0118, 0x0119, 0x013D, 0x0142, 0x0143, 0x0144, 0x0145, 0x014A,
        0x0201, 0x0202, 0x828D, 0x828E, 0x8769, 0x8825, 0xC61A, 0xC61B, 0xC61C, 0xC61D,
        0xC61E, 0xC61F, 0xC620, 0xC621, 0xC622, 0xC623, 0xC624, 0xC625, 0xC626, 0xC627,
        // SampleFormat; DNGVersion to UniqueCameraModel; AsShotNeutral,
        // BaselineExposure and CalibrationIlluminant1.
        0x0153, 0xC612, 0xC613, 0xC614, 0xC628, 0xC62A, 0xC65A,
        // DNGPrivateData: four bytes that are an *offset* into the raw, where
        // the vendor's private block lives.
        0xC634,
    ];
    // MakerNote and the interoperability pointer: both position dependent.
    const SKIP_EXIF: &[u16] = &[0x927C, 0xA005, 0xA002, 0xA003];
    // A value larger than this is a thumbnail or a vendor blob, not metadata.
    const MAX_VALUE: usize = 64 * 1024;

    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(bytes);
    let parsed = match exif::Reader::new().read_from_container(&mut cursor) {
        Ok(e) => e,
        Err(_) => return out,
    };

    for field in parsed.fields() {
        // The thumbnail directory describes a picture we are not writing.
        if field.ifd_num != exif::In::PRIMARY {
            continue;
        }
        let ifd = match field.tag.0 {
            exif::Context::Tiff => Ifd::Primary,
            exif::Context::Exif => Ifd::Exif,
            exif::Context::Gps => Ifd::Gps,
            _ => continue,
        };
        let tag = field.tag.number();
        let skip = match ifd {
            Ifd::Primary => SKIP_PRIMARY,
            Ifd::Exif => SKIP_EXIF,
            Ifd::Gps => &[][..],
        };
        if skip.contains(&tag) {
            continue;
        }
        let value = match &field.value {
            exif::Value::Byte(v) => Value::Byte(v.clone()),
            exif::Value::Ascii(v) => {
                let text = v.first().map(|b| String::from_utf8_lossy(b).to_string())
                    .unwrap_or_default();
                let text = text.trim_end_matches('\0').trim().to_string();
                if text.is_empty() {
                    continue;
                }
                Value::Ascii(text)
            }
            exif::Value::Short(v) => Value::Short(v.clone()),
            exif::Value::Long(v) => Value::Long(v.clone()),
            exif::Value::Rational(v) => {
                Value::Rational(v.iter().map(|r| (r.num, r.denom)).collect())
            }
            exif::Value::SShort(v) => Value::SShort(v.clone()),
            exif::Value::SLong(v) => Value::SLong(v.clone()),
            exif::Value::SRational(v) => {
                Value::SRational(v.iter().map(|r| (r.num, r.denom)).collect())
            }
            exif::Value::Undefined(v, _) => Value::Undefined(v.clone()),
            // Float and Double are not EXIF types; anything else is unknown to
            // the reader and would be a guess to re-encode.
            _ => continue,
        };
        let size = match &value {
            Value::Byte(v) | Value::Undefined(v) => v.len(),
            Value::Ascii(s) => s.len(),
            Value::Short(v) => v.len() * 2,
            Value::SShort(v) => v.len() * 2,
            Value::Long(v) => v.len() * 4,
            Value::SLong(v) => v.len() * 4,
            Value::Rational(v) => v.len() * 8,
            Value::SRational(v) => v.len() * 8,
        };
        if size > MAX_VALUE {
            continue;
        }
        out.push(Entry::new(ifd, tag, value));
    }
    out
}
