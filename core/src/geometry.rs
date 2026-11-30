//! Framing: straightening, perspective and crop.

use kit::{sample_lanczos, Image, Mat3d, Matrix3, Plane};
use std::borrow::Cow;

pub const MAX_CANVAS_GROWTH: f64 = 2.4;

pub type Rect = (f32, f32, f32, f32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Framing {
    pub angle: f64,
    pub perspective_v: f64,
    pub perspective_h: f64,
    pub crop: Option<Rect>,
    pub auto_fit: bool,
    /// The part of the source frame there is a picture in, which auto-fit stays
    /// in; all of it when none is given. See `merge::Notes::covered`.
    pub within: Option<Rect>,
}

impl Default for Framing {
    fn default() -> Self {
        Framing { angle: 0.0, perspective_v: 0.0, perspective_h: 0.0, crop: None, auto_fit: true, within: None }
    }
}

impl Framing {
    pub fn transforms(&self) -> bool {
        self.angle.abs() >= 1e-3
            || self.perspective_v.abs() >= 1e-4
            || self.perspective_h.abs() >= 1e-4
    }
    /// Whether auto-fit has something to leave out.
    fn fits(&self) -> bool {
        self.auto_fit && (self.transforms() || self.within.is_some())
    }
    pub fn is_identity(&self) -> bool {
        !self.transforms() && self.crop.is_none() && !self.fits()
    }
    pub fn key(&self) -> String {
        let rect = |r: Option<Rect>| match r {
            None => "none".to_string(),
            Some(c) => format!("{:.5},{:.5},{:.5},{:.5}", c.0, c.1, c.2, c.3),
        };
        format!(
            "{:.3}|{:.4}|{:.4}|{}|{}|{}",
            self.angle,
            self.perspective_v,
            self.perspective_h,
            self.auto_fit,
            rect(self.crop),
            rect(self.within),
        )
    }
}


/// Source-centred pixels -> canvas-centred pixels.
fn homography(w: usize, h: usize, f: &Framing) -> Mat3d {
    let half_diag = ((w * w + h * h) as f64).sqrt() / 2.0;
    let mut persp = Mat3d::IDENTITY;
    persp.0[2][0] = f.perspective_h / half_diag;
    persp.0[2][1] = f.perspective_v / half_diag;

    let theta = f.angle.to_radians();
    let rot = Matrix3([
        [theta.cos(), -theta.sin(), 0.0],
        [theta.sin(), theta.cos(), 0.0],
        [0.0, 0.0, 1.0],
    ]);
    rot.mul(&persp)
}


/// How big the transformed frame is, before cropping.  Returns (h, w).
pub fn canvas_size(w: usize, h: usize, f: &Framing) -> (usize, usize) {
    if f.is_identity() {
        return (h, w);
    }
    let m = homography(w, h, f);
    let corners = [
        [-(w as f64) / 2.0, -(h as f64) / 2.0],
        [w as f64 / 2.0, -(h as f64) / 2.0],
        [w as f64 / 2.0, h as f64 / 2.0],
        [-(w as f64) / 2.0, h as f64 / 2.0],
    ];
    let (mut xmin, mut xmax, mut ymin, mut ymax) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for c in corners.iter() {
        let z = m[2][0] * c[0] + m[2][1] * c[1] + m[2][2];
        let denom = z.abs().max(1e-9) * z.signum();
        let x = (m[0][0] * c[0] + m[0][1] * c[1] + m[0][2]) / denom;
        let y = (m[1][0] * c[0] + m[1][1] * c[1] + m[1][2]) / denom;
        xmin = xmin.min(x);
        xmax = xmax.max(x);
        ymin = ymin.min(y);
        ymax = ymax.max(y);
    }
    let cw = xmax - xmin;
    let ch = ymax - ymin;
    (
        (ch.min(h as f64 * MAX_CANVAS_GROWTH).round() as usize).max(8),
        (cw.min(w as f64 * MAX_CANVAS_GROWTH).round() as usize).max(8),
    )
}

/// The crop actually used: yours if you drew one, otherwise the largest
/// empty-corner-free rectangle when auto-fit is on.
pub fn effective_crop(w: usize, h: usize, f: &Framing) -> Option<Rect> {
    if f.crop.is_some() {
        return f.crop;
    }
    if f.fits() {
        return Some(cover_crop(w, h, f));
    }
    None
}

/// The size of a rectangle of a canvas, in pixels.
fn size_of(rect: Rect, cw: usize, ch: usize) -> (usize, usize) {
    (((rect.2 as f64 * cw as f64).round() as usize).max(8),
     ((rect.3 as f64 * ch as f64).round() as usize).max(8))
}

/// The long edge of what the framing keeps of a `w` by `h` frame.
pub fn kept_edge(w: usize, h: usize, f: &Framing) -> usize {
    let (ch, cw) = canvas_size(w, h, f);
    let (w, h) = effective_crop(w, h, f).map_or((cw, ch), |rect| size_of(rect, cw, ch));
    w.max(h)
}

pub fn apply(img: &Image, f: &Framing, crop: bool) -> Image {
    if f.is_identity() {
        return img.clone();
    }
    let (w, h) = (img.w, img.h);
    let box_ = if crop { effective_crop(w, h, f) } else { None };
    if crop && box_.is_none() && !f.transforms() {
        return img.clone();
    }
    let (ch, cw) = canvas_size(w, h, f);
    let inv = homography(w, h, f).inverse(1e-15).unwrap_or(Mat3d::ZERO);

    let (mut x0, mut y0) = (0.0f64, 0.0f64);
    let (mut out_w, mut out_h) = (cw, ch);
    if let Some(rect) = box_ {
        x0 = rect.0 as f64 * cw as f64;
        y0 = rect.1 as f64 * ch as f64;
        (out_w, out_h) = size_of(rect, cw, ch);
    }

    let mut out = Image::new(out_w, out_h);
    let dst = out.px_mut();
    // From each output pixel's centre, which is half a pixel in: `to_source`
    // answers in pixel indices, so without the half every pixel of a plain
    // crop would land between four source pixels and come out their average.
    for oy in 0..out_h {
        let gy = (oy as f64 + 0.5 + y0) - ch as f64 / 2.0;
        for ox in 0..out_w {
            let gx = (ox as f64 + 0.5 + x0) - cw as f64 / 2.0;
            let (sx, sy) = to_source(&inv, gx, gy, w, h);
            if inside(sx, sy, w, h) {
                dst[oy * out_w + ox] = sample_lanczos(img, [0, 1, 2], sx as f32, sy as f32);
            }
        }
    }
    out
}

/// Where a point of the output canvas, measured from its centre, comes from
/// in the source frame, in the source's pixel coordinates.
#[inline]
fn to_source(inv: &Mat3d, gx: f64, gy: f64, w: usize, h: usize) -> (f64, f64) {
    let mut den = inv[2][0] * gx + inv[2][1] * gy + inv[2][2];
    if den.abs() < 1e-9 {
        den = 1e-9;
    }
    let sx = (inv[0][0] * gx + inv[0][1] * gy + inv[0][2]) / den + (w as f64 - 1.0) / 2.0;
    let sy = (inv[1][0] * gx + inv[1][1] * gy + inv[1][2]) / den + (h as f64 - 1.0) / 2.0;
    (sx, sy)
}

#[inline]
fn inside(sx: f64, sy: f64, w: usize, h: usize) -> bool {
    sx >= 0.0 && sx <= w as f64 - 1.0 && sy >= 0.0 && sy <= h as f64 - 1.0
}

/// The largest crop with no empty corners, centred on what it may keep (`within`).
/// Closed form for the rotation, then bisection-free shrinking for the perspective.
pub fn cover_crop(w: usize, h: usize, f: &Framing) -> Rect {
    let keep = f.within.unwrap_or((0.0, 0.0, 1.0, 1.0));
    if !f.transforms() {
        return keep;
    }
    let (ch, cw) = canvas_size(w, h, f);
    let mut theta = f.angle.to_radians().abs() % std::f64::consts::PI;
    if theta > std::f64::consts::FRAC_PI_2 {
        theta = std::f64::consts::PI - theta;
    }
    let (wf, hf) = (w as f64 * keep.2 as f64, h as f64 * keep.3 as f64);
    let (rect_w, rect_h);
    if theta < 1e-4 {
        rect_w = wf;
        rect_h = hf;
    } else {
        let (sin_a, cos_a) = (theta.sin(), theta.cos());
        let long_side = wf.max(hf);
        let short_side = wf.min(hf);
        if short_side <= 2.0 * sin_a * cos_a * long_side || (sin_a - cos_a).abs() < 1e-9 {
            let half = 0.5 * short_side;
            if wf >= hf {
                rect_w = half / sin_a;
                rect_h = half / cos_a;
            } else {
                rect_w = half / cos_a;
                rect_h = half / sin_a;
            }
        } else {
            let cos_2a = cos_a * cos_a - sin_a * sin_a;
            rect_w = (wf * cos_a - hf * sin_a) / cos_2a;
            rect_h = (hf * cos_a - wf * sin_a) / cos_2a;
        }
    }

    // A pixel of margin: bilinear sampling on the very edge picks up the void.
    let mut fw = (((rect_w - 2.0) / cw as f64) as f32).clamp(0.05, 1.0);
    let mut fh = (((rect_h - 2.0) / ch as f64) as f32).clamp(0.05, 1.0);

    // Where the middle of what may be kept goes, from the middle of the canvas.
    let m = homography(w, h, f);
    let (sx, sy) = ((keep.0 as f64 + keep.2 as f64 / 2.0 - 0.5) * w as f64,
                    (keep.1 as f64 + keep.3 as f64 / 2.0 - 0.5) * h as f64);
    let z = m[2][0] * sx + m[2][1] * sy + m[2][2];
    let (mx, my) = ((m[0][0] * sx + m[0][1] * sy + m[0][2]) / z / cw as f64,
                    (m[1][0] * sx + m[1][1] * sy + m[1][2]) / z / ch as f64);

    if f.perspective_v.abs() > 1e-4 || f.perspective_h.abs() > 1e-4 {
        let inv = homography(w, h, f).inverse(1e-15).unwrap_or(Mat3d::ZERO);
        for _ in 0..24 {
            if corners_inside(&inv, keep, (w, h), (cw, ch), (mx, my), (fw, fh)) {
                break;
            }
            fw *= 0.96;
            fh *= 0.96;
        }
    }
    ((1.0 - fw) / 2.0 + mx as f32, (1.0 - fh) / 2.0 + my as f32, fw, fh)
}

/// Whether the corners of a rectangle of the canvas, its middle and its size in
/// fractions of it, come from the part of the source to keep.
fn corners_inside(inv: &Mat3d, keep: Rect, (w, h): (usize, usize), (cw, ch): (usize, usize),
                  (mx, my): (f64, f64), (fw, fh): (f32, f32)) -> bool {
    let (left, top) = (keep.0 as f64 * w as f64, keep.1 as f64 * h as f64);
    let (right, bottom) = (left + keep.2 as f64 * w as f64 - 1.0, top + keep.3 as f64 * h as f64 - 1.0);
    [(-fw, -fh), (fw, -fh), (fw, fh), (-fw, fh)].iter().all(|(x, y)| {
        let (sx, sy) = to_source(inv, (*x as f64 / 2.0 + mx) * cw as f64,
                                 (*y as f64 / 2.0 + my) * ch as f64, w, h);
        sx >= left && sx <= right && sy >= top && sy <= bottom
    })
}

/// The sub-rectangle every estimator should measure (see `grade::stats_view`).
pub fn view_bounds(w: usize, h: usize, rect: Option<Rect>) -> Option<(usize, usize, usize, usize)> {
    let (rx, ry, rw, rh) = rect?;
    let x0 = (rx.clamp(0.0, 1.0) * w as f32) as usize;
    let y0 = (ry.clamp(0.0, 1.0) * h as f32) as usize;
    let x1 = ((rx + rw).clamp(0.0, 1.0) * w as f32) as usize;
    let y1 = ((ry + rh).clamp(0.0, 1.0) * h as f32) as usize;
    if x1.saturating_sub(x0) < 16 || y1.saturating_sub(y0) < 16 {
        return None;
    }
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// A rectangle drawn in fractions of the kept frame, in fractions of the whole
/// canvas instead.
pub fn in_frame(rect: Rect, frame: Option<Rect>) -> Rect {
    match frame {
        None => rect,
        Some((fx, fy, fw, fh)) => (fx + rect.0 * fw, fy + rect.1 * fh, rect.2 * fw, rect.3 * fh),
    }
}

/// The estimators measure only the rectangle being kept.
pub fn stats_view_img(img: &Image, rect: Option<Rect>) -> Cow<'_, Image> {
    match view_bounds(img.w, img.h, rect) {
        Some((x, y, w, h)) => Cow::Owned(img.crop(x, y, w, h)),
        None => Cow::Borrowed(img),
    }
}

pub fn stats_view_plane(p: &Plane, rect: Option<Rect>) -> Cow<'_, Plane> {
    match view_bounds(p.w, p.h, rect) {
        Some((x, y, w, h)) => Cow::Owned(p.crop(x, y, w, h)),
        None => Cow::Borrowed(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crop with no rotation is a crop: every pixel comes through as it was,
    /// not blurred with its neighbours.
    #[test]
    fn a_plain_crop_keeps_every_pixel() {
        let (w, h) = (40usize, 30usize);
        let mut img = Image::new(w, h);
        for (i, px) in img.px_mut().iter_mut().enumerate() {
            *px = [((i % w + i / w) % 2) as f32; 3];
        }
        let f = Framing { crop: Some((0.25, 0.2, 0.5, 0.6)), ..Framing::default() };
        let out = apply(&img, &f, true);
        let (x0, y0) = (10usize, 6usize);
        for y in 0..out.h {
            for x in 0..out.w {
                let want = img.px()[(y + y0) * w + x + x0];
                assert_eq!(out.px()[y * out.w + x], want, "pixel {x},{y} was resampled");
            }
        }
    }

    /// The closed form for the largest rectangle with no empty corners,
    /// against known answers.
    #[test]
    fn cover_crop_matches_reference() {
        let f = Framing { angle: 8.0, ..Framing::default() };
        let (x, y, w, h) = cover_crop(450, 300, &f);
        for (got, want) in [(x, 0.070694), (y, 0.164027), (w, 0.858613), (h, 0.671947)] {
            assert!((got - want).abs() < 1e-4, "got {} want {}", got, want);
        }
        assert_eq!(canvas_size(450, 300, &f), (360, 487));
    }

    /// Auto-fit must actually remove the void: no sampled pixel inside the
    /// kept rectangle may fall outside the source.
    #[test]
    fn auto_fit_leaves_no_empty_corner() {
        let mut img = Image::new(120, 80);
        for v in img.d.iter_mut() {
            *v = 0.5;
        }
        let f = Framing { angle: 8.0, ..Framing::default() };
        let out = apply(&img, &f, true);
        assert!(out.d.iter().all(|v| *v > 0.4), "black wedge left in the crop");
        // …and without auto-fit there is one, which is what the checkbox is for.
        let f = Framing { angle: 8.0, auto_fit: false, ..Framing::default() };
        let out = apply(&img, &f, true);
        assert!(out.d.iter().any(|v| *v < 0.01));
    }

    /// With only part of the frame to keep, auto-fit stays inside that part however
    /// the frame is turned, and the part itself is the crop when it is not.
    #[test]
    fn auto_fit_stays_within_what_there_is() {
        let within = Some((0.04, 0.01, 0.94, 0.94));
        let still = Framing { within, ..Framing::default() };
        assert!(!still.is_identity());
        assert_eq!(effective_crop(300, 200, &still), within);
        let img = {
            let mut img = Image::new(300, 200);
            for (i, px) in img.px_mut().iter_mut().enumerate() {
                let (x, y) = (i % 300, i / 300);
                let seen = (12..294).contains(&x) && (2..190).contains(&y);
                *px = [if seen { 0.5 } else { 0.0 }; 3];
            }
            img
        };
        for (angle, v, h) in [(0.0, 0.0, 0.0), (2.0, 0.0, 0.0), (-9.0, 0.0, 0.0),
                              (1.5, 0.1, 0.0), (0.0, -0.2, 0.1), (0.0, 0.0, -0.3)] {
            let f = Framing { angle, perspective_v: v, perspective_h: h, within, ..Framing::default() };
            let out = apply(&img, &f, true);
            assert!(out.d.iter().all(|v| *v > 0.2), "{f:?} kept what there is nothing in");
            assert!(out.w * out.h > 300 * 200 / 4, "{f:?} kept hardly anything");
        }
    }

    #[test]
    fn identity_framing_is_a_no_op() {
        let f = Framing::default();
        assert!(f.is_identity());
        assert_eq!(effective_crop(100, 100, &f), None);
    }
}
