//! Colour: the sRGB transfer curve, luminance, and Oklab (Björn Ottosson),
//! whose conversions take and give *linear* sRGB.

use crate::image::{Image, Plane};
use rayon::prelude::*;
use crate::math::cbrt;
use crate::matrix::Mat3;

/// sRGB (D65) primaries to XYZ, the same constant dcraw uses.
pub const SRGB_TO_XYZ: Mat3 = crate::matrix::Matrix3([
    [0.412453, 0.357580, 0.180423],
    [0.212671, 0.715160, 0.072169],
    [0.019334, 0.119193, 0.950227],
]);

/// Linear sRGB to Bradford's sharpened cone responses: `SRGB_TO_XYZ`, then the
/// Bradford matrix, multiplied out (a test holds it to the product).
pub const SRGB_TO_BRADFORD: Mat3 = crate::matrix::Matrix3([
    [0.422722, 0.491351, 0.027356],
    [0.055699, 0.961545, 0.023182],
    [0.021383, 0.087643, 0.980429],
]);

/// The change of light that takes `white` to neutral, as a von Kries scaling of
/// Bradford cone responses.
pub fn bradford_adaptation(white: [f32; 3]) -> Mat3 {
    let m = &SRGB_TO_BRADFORD.0;
    let lms_white: Vec<f32> = (0..3).map(|i| (0..3).map(|j| m[i][j] * white[j]).sum()).collect();
    let lms_grey: Vec<f32> = (0..3).map(|i| m[i].iter().sum()).collect();
    let mut scale = [[0f32; 3]; 3];
    for i in 0..3 {
        scale[i][i] = lms_grey[i] / lms_white[i].max(1e-6);
    }
    SRGB_TO_BRADFORD.inverse(0.0).expect("the Bradford matrix is invertible")
        .mul(&crate::matrix::Matrix3(scale).mul(&SRGB_TO_BRADFORD))
}

// Transfer functions
/// The sRGB curves, exactly, for building the tables below and for checking
/// them against.
pub fn srgb_encode_exact(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.0031308 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

pub fn srgb_decode_exact(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

/// Entries in each transfer table.
const TRANSFER_STEPS: usize = 4096;

/// The encode curve sampled at the square root of its input.
fn encode_table() -> &'static [f32] {
    static TABLE: std::sync::OnceLock<Vec<f32>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| (0..=TRANSFER_STEPS + 1).map(|i| {
        let s = (i as f32 / TRANSFER_STEPS as f32).min(1.0);
        srgb_encode_exact(s * s)
    }).collect())
}

fn decode_table() -> &'static [f32] {
    static TABLE: std::sync::OnceLock<Vec<f32>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| (0..=TRANSFER_STEPS + 1).map(|i| {
        srgb_decode_exact((i as f32 / TRANSFER_STEPS as f32).min(1.0))
    }).collect())
}

#[inline]
fn lerp_table(table: &[f32], t: f32) -> f32 {
    let f = t * TRANSFER_STEPS as f32;
    let i = f as usize;
    let k = f - i as f32;
    table[i] + (table[i + 1] - table[i]) * k
}

#[inline]
pub fn srgb_encode_scalar(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.0031308 {
        x * 12.92
    } else {
        lerp_table(encode_table(), x.sqrt())
    }
}

#[inline]
pub fn srgb_decode_scalar(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.04045 {
        x / 12.92
    } else {
        lerp_table(decode_table(), x)
    }
}

/// A frame in Oklab, one plane per coordinate.
pub struct Lab {
    pub l: Plane,
    pub a: Plane,
    pub b: Plane,
}

impl Lab {
    pub fn new(w: usize, h: usize) -> Lab {
        Lab { l: Plane::new(w, h), a: Plane::new(w, h), b: Plane::new(w, h) }
    }

    /// Linear sRGB to Oklab, pixel by pixel.
    pub fn from_rgb(img: &Image) -> Lab {
        let mut lab = Lab::new(img.w, img.h);
        lab.l.d.par_iter_mut().zip(&mut lab.a.d).zip(&mut lab.b.d).zip(img.px())
            .for_each(|(((l, a), b), px)| (*l, *a, *b) = rgb_to_oklab_px(px[0], px[1], px[2]));
        lab
    }
}

/// Rec.709 luminance of linear RGB.
pub fn luminance(img: &Image) -> Plane {
    let mut p = Plane::new(img.w, img.h);
    p.d.par_iter_mut().zip(img.px()).for_each(|(y, px)| *y = luminance_px(px));
    p
}

#[inline]
pub fn luminance_px(px: &[f32]) -> f32 {
    0.2126 * px[0] + 0.7152 * px[1] + 0.0722 * px[2]
}

// Oklab (Björn Ottosson).  Input/output is *linear* sRGB.
#[inline]
pub fn rgb_to_oklab_px(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b;
    let m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b;
    let s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b;
    let l_ = cbrt(l);
    let m_ = cbrt(m);
    let s_ = cbrt(s);
    (
        0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_,
        1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_,
        0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_,
    )
}

#[inline]
pub fn oklab_to_rgb_px(lightness: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let l_ = lightness + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = lightness - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = lightness - 0.0894841775 * a - 1.2914855480 * b;
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    (
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    )
}

/// Linear sRGB to linear Display P3, and back (both D65).
pub const SRGB_TO_P3: Mat3 = crate::matrix::Matrix3([
    [0.822_462, 0.177_538, 0.0],
    [0.033_194, 0.966_806, 0.0],
    [0.017_083, 0.072_397, 0.910_520],
]);
pub const P3_TO_SRGB: Mat3 = crate::matrix::Matrix3([
    [1.224_940, -0.224_940, 0.0],
    [-0.042_057, 1.042_057, 0.0],
    [-0.019_638, -0.078_636, 1.098_274],
]);
/// Linear sRGB to linear BT.2020 (both D65).
pub const SRGB_TO_BT2020: Mat3 = crate::matrix::Matrix3([
    [0.627_404, 0.329_283, 0.043_313],
    [0.069_097, 0.919_540, 0.011_362],
    [0.016_391, 0.088_013, 0.895_595],
]);

/// What a picture is developed for. Any way it is display-linear in sRGB's
/// primaries with 1 the white of an ordinary screen; an HDR picture goes past
/// it, and a colour outside sRGB has a channel below zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Range {
    /// An ordinary screen: 0 to 1, in sRGB.
    #[default]
    Sdr,
    /// An ordinary screen of more colours: 0 to 1, in Display P3.
    Wide,
    /// An HDR screen: 0 to `HDR_PEAK`, in Display P3.
    Hdr,
}

/// The nits of SDR white in an HDR picture (BT.2408's reference white), and the
/// brightest an HDR picture goes, 1000 nits, as a multiple of it.
pub const HDR_WHITE_NITS: f32 = 203.0;
pub const HDR_PEAK: f32 = 1000.0 / HDR_WHITE_NITS;

impl Range {
    /// The brightest a channel may be.
    pub fn peak(self) -> f32 {
        match self {
            Range::Sdr | Range::Wide => 1.0,
            Range::Hdr => HDR_PEAK,
        }
    }

    /// The Oklab lightness of that.
    pub fn top_lightness(self) -> f32 {
        match self {
            Range::Sdr | Range::Wide => 1.0,
            Range::Hdr => HDR_PEAK.cbrt(),
        }
    }

    /// A linear sRGB colour in the primaries the range is bounded in.
    #[inline]
    pub fn primaries(self, px: [f32; 3]) -> [f32; 3] {
        match self {
            Range::Sdr => px,
            Range::Wide | Range::Hdr => SRGB_TO_P3.apply(px),
        }
    }

    /// Back from `primaries`.
    #[inline]
    pub fn to_srgb(self, px: [f32; 3]) -> [f32; 3] {
        match self {
            Range::Sdr => px,
            Range::Wide | Range::Hdr => P3_TO_SRGB.apply(px),
        }
    }

    /// A grade that is only defined from black to white, `f`, on a colour of
    /// the range, which in HDR may be past white, or outside sRGB (a channel
    /// below zero). Past white the colour is graded as it would be at white,
    /// brightest channel there, and given its light back, so a highlight keeps
    /// the grade's colour and its own gradation; what is below zero is put back
    /// as it was.
    #[inline]
    pub fn graded(self, px: [f32; 3], f: impl Fn([f32; 3]) -> [f32; 3]) -> [f32; 3] {
        if self == Range::Sdr {
            return f(px);
        }
        let s = px[0].max(px[1]).max(px[2]).max(1.0);
        let graded = f(px.map(|v| v.max(0.0) / s));
        [0, 1, 2].map(|c| graded[c] * s + px[c].min(0.0))
    }

    /// Whether a linear sRGB colour is inside the range, within `slack`.
    #[inline]
    pub fn holds(self, px: [f32; 3], slack: f32) -> bool {
        let top = self.peak() * (1.0 + slack);
        self.primaries(px).iter().all(|v| *v >= -slack && *v <= top)
    }
}

/// A channel of light, 1 being SDR white, as SMPTE ST 2084 (PQ) encodes it,
/// exactly: for building the table below and for checking it against.
pub fn pq_encode_exact(v: f32) -> f32 {
    pq_of_share((v.max(0.0) * HDR_WHITE_NITS / 10_000.0).min(1.0))
}

/// PQ of a share of its 10,000 nits.
fn pq_of_share(share: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let p = share.powf(M1);
    ((C1 + C2 * p) / (1.0 + C3 * p)).powf(M2)
}

/// `pq_encode_exact`, from a table sampled at the fourth root of its input.
#[inline]
pub fn pq_encode_scalar(v: f32) -> f32 {
    static TABLE: std::sync::OnceLock<Vec<f32>> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| (0..=TRANSFER_STEPS + 1)
        .map(|i| pq_of_share((i as f32 / TRANSFER_STEPS as f32).min(1.0).powi(4))).collect());
    lerp_table(table, (v.max(0.0) * HDR_WHITE_NITS / 10_000.0).min(1.0).sqrt().sqrt())
}

/// The gamut knee, in the shape of ACES's reference gamut compression.
pub const GAMUT_KNEE: f32 = 0.9;
pub const GAMUT_LIMIT: f32 = 1.4;
pub const GAMUT_POWER: f32 = 1.2;

/// Where a chroma at `ratio` of the boundary lands, `GAMUT_LIMIT` landing on
/// it exactly.
pub(crate) fn gamut_fold(ratio: f32) -> f32 {
    if ratio <= GAMUT_KNEE {
        return ratio;
    }
    static SCALE: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    let (t, l, p) = (GAMUT_KNEE, GAMUT_LIMIT, GAMUT_POWER);
    let scale = *SCALE.get_or_init(|| (l - t) / (((1.0 - t) / (l - t)).powf(-p) - 1.0).powf(1.0 / p));
    let x = (ratio - t) / scale;
    t + scale * x / (1.0 + x.powf(p)).powf(1.0 / p)
}

/// Oklab -> linear sRGB, at constant lightness and hue, with the chroma brought
/// inside what sRGB can show.
pub fn to_gamut(lightness: &Plane, a: &Plane, b: &Plane) -> Image {
    to_gamut_in(Range::Sdr, lightness, a, b)
}

/// `to_gamut`, inside what `range` can show.
pub fn to_gamut_in(range: Range, lightness: &Plane, a: &Plane, b: &Plane) -> Image {
    match range {
        Range::Sdr => map_gamut(range, lightness, a, b, oklab_to_rgb_px, |px| px),
        Range::Wide | Range::Hdr => map_gamut(range, lightness, a, b, |l, a, b| {
            let (r, g, bl) = oklab_to_rgb_px(l, a, b);
            let [r, g, bl] = range.primaries([r, g, bl]);
            (r, g, bl)
        }, |px| range.to_srgb(px)),
    }
}

/// `to_bounded` gives the primaries the range is bounded in; `to_srgb` takes them
/// back to sRGB's.
#[inline(always)]
fn map_gamut(range: Range, lightness: &Plane, a: &Plane, b: &Plane,
             to_bounded: impl Fn(f32, f32, f32) -> (f32, f32, f32) + Sync,
             to_srgb: impl Fn([f32; 3]) -> [f32; 3] + Sync) -> Image {
    let mut out = Image::new(lightness.w, lightness.h);
    let (peak, top_lightness) = (range.peak(), range.top_lightness());
    let top = peak * 1.001;
    let fits = |r: f32, g: f32, bl: f32| r.min(g).min(bl) >= -0.001 && r.max(g).max(bl) <= top;
    out.px_mut().par_iter_mut().enumerate().for_each(|(i, px)| {
        let l = lightness.d[i].clamp(0.0, top_lightness);
        let (aa, bb) = (a.d[i], b.d[i]);
        let (mut r, mut g, mut bl) = to_bounded(l, aa, bb);
        // Chroma under 0.03 is inside the gamut at any lightness a picture has.
        let chroma = aa.hypot(bb);
        let inside = fits(r, g, bl);
        if chroma > 0.03 || !inside {
            // How far the chroma may be scaled along this hue before leaving
            // the gamut, found by bisection: 1 is where the pixel is now.
            let mut hi = if inside { 1.0f32 / GAMUT_KNEE } else { 1.0 };
            if inside {
                let (tr, tg, tb) = to_bounded(l, aa * hi, bb * hi);
                if fits(tr, tg, tb) {
                    // Nowhere near the edge.
                    hi = f32::INFINITY;
                }
            }
            if hi.is_finite() {
                let mut lo = if inside { 1.0f32 } else { 0.0 };
                for _ in 0..12 {
                    let mid = 0.5 * (lo + hi);
                    let (tr, tg, tb) = to_bounded(l, aa * mid, bb * mid);
                    if fits(tr, tg, tb) {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                // Where this pixel sits against the boundary, 1 being on it.
                let ratio = 1.0 / lo.max(1e-6);
                if ratio > GAMUT_KNEE {
                    let target = gamut_fold(ratio);
                    // `lo` is the last scale known to fit, so the knee can
                    // never land a pixel outside it.
                    let scale = (target * lo).min(lo);
                    let (fr, fg, fb) = to_bounded(l, aa * scale, bb * scale);
                    r = fr;
                    g = fg;
                    bl = fb;
                }
            }
        }
        *px = to_srgb([r.clamp(0.0, peak), g.clamp(0.0, peak), bl.clamp(0.0, peak)]);
    });
    out
}
