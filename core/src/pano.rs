//! Frames taken turning the camera, stitched into one wide picture.
//!
//! The camera is taken to turn about its own lens and nothing else: what a frame
//! sees is then a rotation of what another does. Points the frames share are found
//! and matched, every frame's rotation, the focal length and what is left of the
//! lens's distortion are fitted to all of them at once, and the frames are laid on
//! a plane, a cylinder or a sphere (Brown and Lowe, "Automatic Panoramic Image
//! Stitching using Invariant Features", 2007).

use rayon::prelude::*;
use crate::geometry::Rect;
use crate::lensdb::Database;
use crate::merge::{Finding, Frame};
use crate::stack::{from_half, to_half, Added, Notes, HELD_MOST};
use kit::{Image, Mat3d, Plane};

type V3 = [f64; 3];

fn dot(a: &V3, b: &V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: &V3, b: &V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn unit(v: V3) -> V3 {
    let n = dot(&v, &v).sqrt().max(1e-12);
    v.map(|x| x / n)
}
/// The rotation by a vector: about it, by its length.
fn rotation(w: &V3) -> Mat3d {
    let a = dot(w, w).sqrt();
    if a < 1e-12 {
        return Mat3d::IDENTITY;
    }
    let ([x, y, z], (s, c)) = (w.map(|v| v / a), a.sin_cos());
    let t = 1.0 - c;
    kit::Matrix3([[t * x * x + c, t * x * y - s * z, t * x * z + s * y],
                  [t * x * y + s * z, t * y * y + c, t * y * z - s * x],
                  [t * x * z - s * y, t * y * z + s * x, t * z * z + c]])
}

/// What every frame was taken through: its focal length in pixels of the size the
/// points are found at, and how it bends what is far from the middle.
#[derive(Clone, Copy, Debug)]
struct Lens {
    f: f64,
    k: f64,
}

impl Lens {
    /// Where a direction falls, from the middle of the frame, if in front of it.
    fn project(&self, ray: &V3) -> Option<(f64, f64)> {
        if ray[2] < 0.05 {
            return None;
        }
        let (u, v) = (ray[0] / ray[2], ray[1] / ray[2]);
        let r2 = u * u + v * v;
        // Past where the bend turns back on itself there is no lens.
        if 1.0 + 3.0 * self.k * r2 <= 0.0 {
            return None;
        }
        let s = self.f * (1.0 + self.k * r2);
        Some((u * s, v * s))
    }

    fn ray(&self, x: f64, y: f64) -> V3 {
        let (u, v) = (x / self.f, y / self.f);
        let mut s = 1.0;
        for _ in 0..4 {
            s = 1.0 + self.k * (u * u + v * v) / (s * s);
        }
        unit([u / s, v / s, 1.0])
    }
}

// Points

/// The long edge the points are found at.
const FIND_EDGE: usize = 1000;
/// The long edge of the copy light is compared and evened at.
const SMALL_EDGE: usize = 240;
/// The frame is cut into this many cells, and this many points taken of each, so
/// that they are spread over it.
const CELLS: (usize, usize) = (24, 16);
const PER_CELL: usize = 3;
/// A point is described by this many samples a side, so many pixels apart.
const PATCH: usize = 8;
const PATCH_STEP: f32 = 4.0;
const SAMPLES: usize = PATCH * PATCH;

struct Point {
    /// From the middle of the frame.
    x: f64,
    y: f64,
    look: [f32; SAMPLES],
}

/// The corners of a frame, and what is around each, turned to its own direction.
fn points(img: &Image) -> Vec<Point> {
    let grey = crate::analyze::sqrt_luminance(&kit::thumbnail(img, FIND_EDGE));
    let (w, h) = (grey.w, grey.h);
    let soft = kit::box_blur(&grey, 1);
    let (mut xx, mut yy, mut xy) = (Plane::new(w, h), Plane::new(w, h), Plane::new(w, h));
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let i = y * w + x;
            let (dx, dy) = (soft.d[i + 1] - soft.d[i - 1], soft.d[i + w] - soft.d[i - w]);
            (xx.d[i], yy.d[i], xy.d[i]) = (dx * dx, dy * dy, dx * dy);
        }
    }
    let (xx, yy, xy) = (kit::box_blur(&xx, 2), kit::box_blur(&yy, 2), kit::box_blur(&xy, 2));
    let mut score = Plane::new(w, h);
    for (i, s) in score.d.iter_mut().enumerate() {
        *s = (xx.d[i] * yy.d[i] - xy.d[i] * xy.d[i]) / (xx.d[i] + yy.d[i] + 1e-9);
    }
    let edge = (PATCH as f32 * PATCH_STEP * 0.75) as usize + 2;
    let mut cells: Vec<Vec<(f32, usize, usize)>> = vec![Vec::new(); CELLS.0 * CELLS.1];
    for y in edge..h.saturating_sub(edge) {
        for x in edge..w.saturating_sub(edge) {
            let i = y * w + x;
            let s = score.d[i];
            if s > 1e-7 && [i - 1, i + 1, i - w - 1, i - w, i - w + 1, i + w - 1, i + w, i + w + 1]
                .iter().all(|j| score.d[*j] <= s) {
                cells[(y * CELLS.1 / h) * CELLS.0 + x * CELLS.0 / w].push((s, x, y));
            }
        }
    }
    let (broad, fine) = (kit::box_blur(&grey, 5), kit::box_blur(&grey, 2));
    let mut out = Vec::new();
    for cell in &mut cells {
        cell.sort_by(|a, b| b.0.total_cmp(&a.0));
        for &(_, x, y) in cell.iter().take(PER_CELL) {
            let i = y * w + x;
            let (dx, dy) = (broad.d[i + 2] - broad.d[i - 2], broad.d[i + 2 * w] - broad.d[i - 2 * w]);
            let n = dx.hypot(dy).max(1e-9);
            let (c, s) = (dx / n, dy / n);
            let mut look = [0f32; SAMPLES];
            for (k, v) in look.iter_mut().enumerate() {
                let (u, t) = (((k % PATCH) as f32 - 3.5) * PATCH_STEP,
                              ((k / PATCH) as f32 - 3.5) * PATCH_STEP);
                *v = kit::sample_bilinear(&fine, x as f32 + c * u - s * t, y as f32 + s * u + c * t);
            }
            let mean = look.iter().sum::<f32>() / SAMPLES as f32;
            look.iter_mut().for_each(|v| *v -= mean);
            let n = look.iter().map(|v| v * v).sum::<f32>().sqrt();
            if n > 0.02 {
                look.iter_mut().for_each(|v| *v /= n);
                out.push(Point { x: x as f64 - (w as f64 - 1.0) / 2.0,
                                 y: y as f64 - (h as f64 - 1.0) / 2.0, look });
            }
        }
    }
    out
}

/// A match counts when its distance is under this share of the next best one's.
const DISTINCT: f32 = 0.65;

/// How much two descriptions go together, in lanes the compiler can keep.
fn likeness(a: &[f32; SAMPLES], b: &[f32; SAMPLES]) -> f32 {
    let mut lanes = [0f32; 8];
    for (a, b) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        for k in 0..8 {
            lanes[k] += a[k] * b[k];
        }
    }
    lanes.iter().sum()
}

/// The points two frames share, each the other's best.
fn matches(a: &[Point], b: &[Point]) -> Vec<(usize, usize)> {
    let mut best_b = vec![(f32::MAX, usize::MAX); b.len()];
    let mut found = Vec::new();
    for (i, p) in a.iter().enumerate() {
        let (mut first, mut second, mut which) = (f32::MAX, f32::MAX, usize::MAX);
        for (j, q) in b.iter().enumerate() {
            // Unit vectors: how far apart is how little they go together.
            let d = 2.0 - 2.0 * likeness(&p.look, &q.look);
            if d < first {
                (second, first, which) = (first, d, j);
            } else if d < second {
                second = d;
            }
            if d < best_b[j].0 {
                best_b[j] = (d, i);
            }
        }
        if first < DISTINCT * second {
            found.push((i, which));
        }
    }
    found.retain(|(i, j)| best_b[*j].1 == *i);
    found
}

// Turning

/// How far a match may fall from where it should, in pixels of `FIND_EDGE`.
const NEAR: f64 = 4.0;
/// How many tries a pair's rotation is given.
const TRIES: usize = 600;

/// The rotation that takes two directions to two others.
fn turn(a: (&V3, &V3), b: (&V3, &V3)) -> Mat3d {
    let frame = |u: &V3, v: &V3| {
        let z = unit(cross(u, v));
        kit::Matrix3([*u, z, cross(u, &z)])
    };
    frame(b.0, b.1).transpose().mul(&frame(a.0, a.1))
}

/// The rotation from one frame's directions to another's most of their matches agree
/// on, and which those are.
fn agree(a: &[Point], b: &[Point], found: &[(usize, usize)], lens: &Lens) -> (Mat3d, Vec<usize>) {
    let rays: Vec<(V3, V3)> = found.iter()
        .map(|(i, j)| (lens.ray(a[*i].x, a[*i].y), lens.ray(b[*j].x, b[*j].y))).collect();
    let inside = |r: &Mat3d| -> Vec<usize> {
        (0..found.len()).filter(|k| {
            lens.project(&r.apply(rays[*k].0)).is_some_and(|(x, y)| {
                let q = &b[found[*k].1];
                (x - q.x).hypot(y - q.y) < NEAR
            })
        }).collect()
    };
    let (mut best, mut kept) = (Mat3d::IDENTITY, Vec::new());
    let mut seed = 0x9E37_79B9u32;
    let mut pick = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % found.len()
    };
    for _ in 0..TRIES {
        let (p, q) = (pick(), pick());
        // Too near each other, they say nothing of the turn about themselves.
        if dot(&rays[p].0, &rays[q].0) > 0.9998 {
            continue;
        }
        let r = turn((&rays[p].0, &rays[q].0), (&rays[p].1, &rays[q].1));
        let these = inside(&r);
        if these.len() > kept.len() {
            (best, kept) = (r, these);
        }
    }
    (best, kept)
}

/// Where one thing is in each of two frames, from their middles.
type Match = ((f64, f64), (f64, f64));

/// Two frames that overlap, and where the same things are in each.
struct Pair {
    i: usize,
    j: usize,
    /// From the one's directions to the other's.
    turn: Mat3d,
    same: Vec<Match>,
}

/// Whether so many matches agreeing is more than chance would have.
fn convincing(agreeing: usize, matches: usize) -> bool {
    agreeing as f64 > 10.0 + 0.25 * matches as f64
}

fn pairs(found: &[(usize, usize, Vec<(usize, usize)>)], points: &[&[Point]], lens: &Lens) -> Vec<Pair> {
    found.iter().filter_map(|(i, j, m)| {
        let (turn, kept) = agree(points[*i], points[*j], m, lens);
        convincing(kept.len(), m.len()).then(|| Pair {
            i: *i, j: *j, turn,
            same: kept.iter().map(|k| {
                let (p, q) = (&points[*i][m[*k].0], &points[*j][m[*k].1]);
                ((p.x, p.y), (q.x, q.y))
            }).collect(),
        })
    }).collect()
}

/// How many frames have a place.
fn placed(turns: &[Option<Mat3d>]) -> usize {
    turns.iter().flatten().count()
}

/// The largest group of frames that overlap, and a first rotation for each, from
/// the world's directions to its own: chained from the most surely placed.
fn chain(n: usize, pairs: &[Pair]) -> Vec<Option<Mat3d>> {
    let mut best: Vec<Option<Mat3d>> = vec![None; n];
    for start in 0..n {
        if best[start].is_some() {
            continue;
        }
        let mut turns: Vec<Option<Mat3d>> = vec![None; n];
        turns[start] = Some(Mat3d::IDENTITY);
        while let Some((_, to, r)) = pairs.iter().filter_map(|p| match (turns[p.i], turns[p.j]) {
            (Some(r), None) => Some((p.same.len(), p.j, p.turn.mul(&r))),
            (None, Some(r)) => Some((p.same.len(), p.i, p.turn.transpose().mul(&r))),
            _ => None,
        }).max_by_key(|(same, ..)| *same) {
            turns[to] = Some(r);
        }
                if placed(&turns) > placed(&best) {
            best = turns;
        }
    }
    best
}

/// How far off a match is worth counting in full, in pixels.
const FIRM: f64 = 1.5;

/// How far from its match in one frame a point of another falls.
fn miss(ri: &Mat3d, rj: &Mat3d, lens: &Lens, (p, q): &Match) -> Option<[f64; 2]> {
    let world = ri.transpose().apply(lens.ray(p.0, p.1));
    lens.project(&rj.apply(world)).map(|(x, y)| [x - q.0, y - q.1])
}

/// How far off all the matches are, one far off not by its square.
fn cost(turns: &[Mat3d], lens: &Lens, pairs: &[Pair]) -> f64 {
    pairs.iter().flat_map(|p| p.same.iter().map(move |s| (p, s)))
        .map(|(p, s)| miss(&turns[p.i], &turns[p.j], lens, s).map_or(100.0, |r| {
            let d = r[0].hypot(r[1]);
            if d > FIRM { FIRM * (2.0 * d - FIRM) } else { d * d }
        })).sum()
}

/// The normal equations of `cost`: three turns a frame, then the focal length and
/// the bend.
fn normal(turns: &[Mat3d], lens: &Lens, pairs: &[Pair]) -> (Vec<f64>, Vec<f64>) {
    const STEP: f64 = 1e-6;
    let (fa, ka) = (3 * turns.len(), 3 * turns.len() + 1);
    let size = ka + 1;
    let (mut a, mut b) = (vec![0f64; size * size], vec![0f64; size]);
    let longer = Lens { f: lens.f * (1.0 + STEP), ..*lens };
    let bent = Lens { k: lens.k + STEP, ..*lens };
    for p in pairs {
        let (ri, rj) = (turns[p.i], turns[p.j]);
        let nudged = |r: &Mat3d| -> [Mat3d; 3] {
            std::array::from_fn(|k| {
                let mut w = [0.0; 3];
                w[k] = STEP;
                rotation(&w).mul(r)
            })
        };
        let (ni, nj) = (nudged(&ri), nudged(&rj));
        let (i, j) = (3 * p.i, 3 * p.j);
        let to = [i, i + 1, i + 2, j, j + 1, j + 2, fa, ka];
        for s in &p.same {
            let Some(r) = miss(&ri, &rj, lens, s) else { continue };
            let far = r[0].hypot(r[1]);
            let w = if far > FIRM { FIRM / far } else { 1.0 };
            let d: [[f64; 2]; 8] = std::array::from_fn(|k| {
                let moved = match k {
                    0..=2 => miss(&ni[k], &rj, lens, s),
                    3..=5 => miss(&ri, &nj[k - 3], lens, s),
                    6 => miss(&ri, &rj, &longer, s),
                    _ => miss(&ri, &rj, &bent, s),
                }.unwrap_or(r);
                [(moved[0] - r[0]) / STEP, (moved[1] - r[1]) / STEP]
            });
            for k in 0..8 {
                b[to[k]] -= w * (d[k][0] * r[0] + d[k][1] * r[1]);
                for l in 0..8 {
                    a[to[k] * size + to[l]] += w * (d[k][0] * d[l][0] + d[k][1] * d[l][1]);
                }
            }
        }
    }
    // The lens is believed until the matches say otherwise.
    a[ka * size + ka] += 10.0 / (0.02f64 * 0.02);
    b[ka] -= lens.k * 10.0 / (0.02f64 * 0.02);
    a[fa * size + fa] += 1.0;
    (a, b)
}

/// Fit every frame's rotation and the lens to every match at once. How far off they
/// are left, in pixels.
fn refine(turns: &mut [Mat3d], lens: &mut Lens, pairs: &[Pair]) -> f64 {
    let (fa, ka) = (3 * turns.len(), 3 * turns.len() + 1);
    let size = ka + 1;
    let (mut now, mut damp) = (cost(turns, lens, pairs), 1e-3);
    for _ in 0..40 {
        let (a, b) = normal(turns, lens, pairs);
        let mut better = false;
        for _ in 0..6 {
            let mut damped = a.clone();
            for k in 0..size {
                damped[k * size + k] *= 1.0 + damp;
                damped[k * size + k] += 1e-6;
            }
            let Some(x) = solve(damped, b.clone()) else { break };
            let tried: Vec<Mat3d> = turns.iter().enumerate()
                .map(|(i, r)| rotation(&[x[3 * i], x[3 * i + 1], x[3 * i + 2]]).mul(r)).collect();
            let lens_tried = Lens { f: lens.f * (1.0 + x[fa].clamp(-0.2, 0.2)),
                                    k: (lens.k + x[ka]).clamp(-0.3, 0.3) };
            let then = cost(&tried, &lens_tried, pairs);
            if then < now {
                better = now - then > 1e-6 * now;
                turns.copy_from_slice(&tried);
                (*lens, now, damp) = (lens_tried, then, (damp * 0.3).max(1e-9));
                break;
            }
            damp *= 8.0;
        }
        if !better {
            break;
        }
    }
    let all: usize = pairs.iter().map(|p| p.same.len()).sum();
    (now / all.max(1) as f64).sqrt()
}

/// `refine` for the frames that have a place, and the pairs between them.
fn fit(turns: &mut [Option<Mat3d>], lens: &mut Lens, all: Vec<Pair>) -> f64 {
    let kept: Vec<usize> = (0..turns.len()).filter(|i| turns[*i].is_some()).collect();
    let mut own: Vec<Mat3d> = turns.iter().flatten().copied().collect();
    let of = |i: usize| kept.iter().position(|k| *k == i);
    let these: Vec<Pair> = all.into_iter()
        .filter_map(|p| Some(Pair { i: of(p.i)?, j: of(p.j)?, ..p })).collect();
    let off = refine(&mut own, lens, &these);
    for (i, r) in kept.iter().zip(&own) {
        turns[*i] = Some(*r);
    }
    off
}

/// Gaussian elimination, for a matrix that is its own transpose and positive.
fn solve(mut a: Vec<f64>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    for c in 0..n {
        let pivot = a[c * n + c];
        if !(pivot > 1e-12) {
            return None;
        }
        for r in c + 1..n {
            let m = a[r * n + c] / pivot;
            if m != 0.0 {
                for k in c..n {
                    a[r * n + k] -= m * a[c * n + k];
                }
                b[r] -= m * b[c];
            }
        }
    }
    for c in (0..n).rev() {
        let rest: f64 = (c + 1..n).map(|k| a[c * n + k] * b[k]).sum();
        b[c] = (b[c] - rest) / a[c * n + c];
    }
    Some(b)
}

/// Turn the world so that the frames' horizon is level and their middle is ahead.
fn level(turns: &mut [Mat3d]) {
    let axis = |k: usize| turns.iter().map(move |r| r[k]);
    let sum = |k: usize| axis(k).fold([0.0; 3], |s, v| std::array::from_fn(|i| s[i] + v[i]));
    // The directions the frames' rows run in all lie in the horizon.
    let mut c = [[0f64; 3]; 3];
    for x in axis(0) {
        for i in 0..3 {
            for j in 0..3 {
                c[i][j] += x[i] * x[j];
            }
        }
    }
    let down = sum(1);
    // The direction least in them, by inverse iteration from the frames' own down.
    let spread = (c[0][0] + c[1][1] + c[2][2]) * 1e-6;
    let flat: Vec<f64> = (0..9).map(|k| c[k / 3][k % 3] + if k % 4 == 0 { spread } else { 0.0 }).collect();
    let mut y = unit(down);
    for _ in 0..50 {
        match solve(flat.clone(), y.to_vec()) {
            Some(v) => y = unit([v[0], v[1], v[2]]),
            None => break,
        }
    }
    if dot(&y, &down) < 0.0 {
        y = y.map(|v| -v);
    }
    // Frames taken one over another all run the same way: nothing but their own
    // down says where down is.
    if dot(&y, &unit(down)) < 0.8 {
        y = unit(down);
    }
    let ahead = sum(2);
    let z = unit(std::array::from_fn(|i| ahead[i] - dot(&ahead, &y) * y[i]));
    let basis = kit::Matrix3([cross(&y, &z), y, z]).transpose();
    for r in turns.iter_mut() {
        *r = r.mul(&basis);
    }
}

// Laying down

/// What the frames are laid on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Surface {
    Plane,
    Cylinder,
    Sphere,
}

/// No picture is made wider or higher than this on a plane.
const PLANE_MOST: f64 = 1.3;
/// Nor higher than this, above or below the horizon, on a cylinder.
const CYLINDER_MOST: f64 = 0.8;
/// The most pixels a panorama is made with.
const PIXELS_MOST: f64 = 50e6;

impl Surface {
    /// What a column of the surface gives every ray of it, for `join`.
    fn column(self, x: f64) -> (f64, f64) {
        if self == Surface::Plane { (x, 1.0) } else { x.sin_cos() }
    }

    /// And a row.
    fn row(self, y: f64) -> (f64, f64) {
        if self == Surface::Sphere { y.sin_cos() } else { (y, 1.0) }
    }

    fn join(self, (x, z): (f64, f64), (y, flat): (f64, f64)) -> V3 {
        match self {
            Surface::Plane | Surface::Cylinder => unit([x, y, z]),
            Surface::Sphere => [x * flat, y, z * flat],
        }
    }

    fn at(self, r: &V3) -> (f64, f64) {
        let flat = r[0].hypot(r[2]);
        match self {
            Surface::Plane => (r[0] / r[2].max(0.05), r[1] / r[2].max(0.05)),
            Surface::Cylinder => (r[0].atan2(r[2]), r[1] / flat.max(0.05)),
            Surface::Sphere => (r[0].atan2(r[2]), r[1].atan2(flat)),
        }
    }
}

struct Piece {
    index: usize,
    w: usize,
    h: usize,
    half: Vec<u16>,
    small: Image,
    points: Vec<Point>,
    /// What it came as, without its picture.
    frame: Frame,
}

impl Piece {
    /// How large it was when its points were found, against what it is. The lens is
    /// in pixels of that size.
    fn found_scale(&self) -> f64 {
        let long = self.w.max(self.h);
        long.min(FIND_EDGE) as f64 / long as f64
    }

    /// Sample at full size, by Catmull and Rom's cubic.
    fn read(&self, x: f32, y: f32) -> [f32; 3] {
        let (fx, fy) = (x.floor(), y.floor());
        let cubic = |t: f32| [((2.0 - t) * t - 1.0) * t * 0.5, ((3.0 * t - 5.0) * t * t + 2.0) * 0.5,
                              ((4.0 - 3.0 * t) * t + 1.0) * t * 0.5, (t - 1.0) * t * t * 0.5];
        let (wx, wy) = (cubic(x - fx), cubic(y - fy));
        let mut out = [0f32; 3];
        for (j, b) in wy.iter().enumerate() {
            let row = (fy as isize + j as isize - 1).clamp(0, self.h as isize - 1) as usize * self.w;
            for (i, a) in wx.iter().enumerate() {
                let at = 3 * (row + (fx as isize + i as isize - 1).clamp(0, self.w as isize - 1) as usize);
                for (c, o) in out.iter_mut().enumerate() {
                    *o += a * b * from_half(self.half[at + c]);
                }
            }
        }
        out
    }

    /// How clear of clipping a pixel is, by its brightest channel: a frame's
    /// saturation is not kept.
    fn room(px: &[f32; 3]) -> f32 {
        1.0 - 0.95 * kit::smoothstep(0.85, 0.98, px[0].max(px[1]).max(px[2]))
    }
}

/// Where one frame is among the others.
struct Placed<'a> {
    piece: &'a Piece,
    turn: Mat3d,
    lens: Lens,
    /// Its size when its points were found.
    w: f64,
    h: f64,
    /// What its values are multiplied by.
    gain: f32,
}

impl<'a> Placed<'a> {
    fn new(piece: &'a Piece, turn: Mat3d, lens: Lens, gain: f32) -> Placed<'a> {
        let scale = piece.found_scale();
        Placed { piece, turn, lens, w: piece.w as f64 * scale, h: piece.h as f64 * scale, gain }
    }

    /// The direction of a place in the frame, as fractions of it from its middle.
    fn ray(&self, u: f64, v: f64) -> V3 {
        self.turn.transpose().apply(self.lens.ray(u * self.w, v * self.h))
    }

    /// Where a direction is in the frame, as fractions of it, if it is.
    fn find(&self, ray: &V3) -> Option<(f32, f32)> {
        let (x, y) = self.lens.project(&self.turn.apply(*ray))?;
        let (u, v) = (x / self.w + 0.5, y / self.h + 0.5);
        (u > 0.0 && v > 0.0 && u < 1.0 && v < 1.0).then_some((u as f32, v as f32))
    }

    /// How far inside the frame a place of it is, from its edges to its middle.
    fn inside((u, v): (f32, f32)) -> f32 {
        (1.0 - (2.0 * u - 1.0).abs()) * (1.0 - (2.0 * v - 1.0).abs())
    }

    fn small(&self, (u, v): (f32, f32)) -> [f32; 3] {
        let s = &self.piece.small;
        let (x, y) = ((u * s.w as f32) as usize, (v * s.h as f32) as usize);
        s.px()[y.min(s.h - 1) * s.w + x.min(s.w - 1)]
    }
}

/// What each frame's light is multiplied by for the frames to agree where they
/// overlap: what they say they were given, mended by what they read.
fn even(placed: &mut [Placed]) {
    let n = placed.len();
    let light = |px: [f32; 3], gain: f32| kit::luminance_px(&px) * gain;
    let (mut a, mut b) = (vec![0f64; n * n], vec![0f64; n]);
    for i in 0..n {
        for j in 0..n {
            if i == j {
                continue;
            }
            let mut ratios = Vec::new();
            for y in 0..24 {
                for x in 0..36 {
                    let place = ((x as f32 + 0.5) / 36.0, (y as f32 + 0.5) / 24.0);
                    let p = &placed[i];
                    let ray = p.ray(place.0 as f64 - 0.5, place.1 as f64 - 0.5);
                    let Some(other) = placed[j].find(&ray) else { continue };
                    let (mine, theirs) = (p.small(place), placed[j].small(other));
                    if [mine, theirs].iter().all(|v| v.iter().all(|c| *c < 0.8)
                                                && kit::luminance_px(v) > 0.002) {
                        ratios.push((light(theirs, placed[j].gain) / light(mine, p.gain)).ln());
                    }
                }
            }
            if ratios.len() >= 12 {
                let (m, w) = (kit::median(&ratios) as f64, ratios.len() as f64);
                // Each pair is seen from both ends, and they share what they say.
                a[i * n + j] -= w;
                a[j * n + i] -= w;
                b[i] += 2.0 * w * m;
            }
        }
    }
    for i in 0..n {
        a[i * n + i] = 1e-3 - (0..n).filter(|j| *j != i).map(|j| a[i * n + j]).sum::<f64>();
    }
    if let Some(x) = solve(a, b) {
        for (p, x) in placed.iter_mut().zip(x) {
            p.gain *= (x.clamp(-1.5, 1.5) as f32).exp();
        }
    }
}

/// The cells a side of the field that evens what is left between the frames.
const FIELD: usize = 160;
/// And how much it may.
const FIELD_MOST: f32 = 1.25;
/// How near two frames' weights are where one gives way to the other.
const SEAM: f32 = 0.04;

/// Where a panorama's pixels look.
struct Canvas {
    surface: Surface,
    /// Left and top on the surface, and how far a pixel goes.
    x0: f64,
    y0: f64,
    step: f64,
    w: usize,
    h: usize,
}

impl Canvas {
    fn ray(&self, x: f64, y: f64) -> V3 {
        self.surface.join(self.column(x), self.row(y))
    }

    fn column(&self, x: f64) -> (f64, f64) {
        self.surface.column(self.x0 + x * self.step)
    }

    fn row(&self, y: f64) -> (f64, f64) {
        self.surface.row(self.y0 + y * self.step)
    }

    fn around(placed: &[Placed]) -> Canvas {
        let edges: Vec<Vec<V3>> = placed.iter().map(|p| {
            (0..=32).flat_map(|t| {
                let t = t as f64 / 32.0 - 0.5;
                [(t, -0.5), (t, 0.5), (-0.5, t), (0.5, t)]
            }).map(|(u, v)| p.ray(u, v)).collect()
        }).collect();
        let rays = || edges.iter().flatten();
        let high = rays().map(|r| r[1].abs().asin()).fold(0.0, f64::max);
        let wide = rays().map(|r| r[0].atan2(r[2]).abs()).fold(0.0, f64::max);
        let surface = if wide.max(high) < PLANE_MOST / 2.0 { Surface::Plane }
                      else if high < CYLINDER_MOST { Surface::Cylinder } else { Surface::Sphere };
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for all in &edges {
            // A frame across the back is on both sides.
            let across = surface != Surface::Plane
                && all.iter().any(|r| r[2] < 0.0 && r[0] > 0.0) && all.iter().any(|r| r[2] < 0.0 && r[0] <= 0.0);
            for r in all {
                let (x, y) = surface.at(r);
                (x0, x1) = (x0.min(x), x1.max(x));
                (y0, y1) = (y0.min(y), y1.max(y));
            }
            if across {
                (x0, x1) = (-std::f64::consts::PI, std::f64::consts::PI);
            }
        }
        let mut step = placed[0].piece.found_scale() / placed[0].lens.f;
        let pixels = (x1 - x0) * (y1 - y0) / (step * step);
        if pixels > PIXELS_MOST {
            step *= (pixels / PIXELS_MOST).sqrt();
        }
        let size = |a: f64, b: f64| (((b - a) / step).round() as usize).max(16);
        Canvas { surface, x0, y0, step, w: size(x0, x1), h: size(y0, y1) }
    }
}

/// What all the frames make of each corner of a cell, against what each does.
fn fields(placed: &[Placed], canvas: &Canvas, cell: usize, (gw, gh): (usize, usize)) -> Vec<Plane> {
    let mut fields: Vec<Plane> = placed.iter().map(|_| Plane::filled(gw, gh, 1.0)).collect();
    for y in 0..gh {
        for x in 0..gw {
            let ray = canvas.ray((x * cell) as f64, (y * cell) as f64);
            let seen: Vec<(usize, f32, f32)> = placed.iter().enumerate().filter_map(|(i, p)| {
                let place = p.find(&ray)?;
                let px = p.small(place);
                Some((i, Placed::inside(place) * Piece::room(&px) + 1e-4,
                      (kit::luminance_px(&px) * p.gain).max(1e-5).ln()))
            }).collect();
            let all = seen.iter().map(|s| s.1).sum::<f32>();
            let mean = seen.iter().map(|s| s.1 * s.2).sum::<f32>() / all.max(1e-9);
            for (i, _, own) in &seen {
                fields[*i].d[y * gw + x] = (mean - own).exp().clamp(1.0 / FIELD_MOST, FIELD_MOST);
            }
        }
    }
    fields.iter().map(|f| kit::box_blur(f, 4)).collect()
}

/// Lay the frames down. The picture, and which cells of it have any.
fn lay(placed: &[Placed], canvas: &Canvas) -> (Image, Vec<bool>, (usize, usize)) {
    let cell = canvas.w.max(canvas.h).div_ceil(FIELD);
    let (cols, rows) = (canvas.w.div_ceil(cell), canvas.h.div_ceil(cell));
    let fields = fields(placed, canvas, cell, (cols + 1, rows + 1));
    let mut out = Image::new(canvas.w, canvas.h);
    let columns: Vec<_> = (0..canvas.w).map(|x| canvas.column(x as f64 + 0.5)).collect();
    // Rows in parallel; each lists the cells it found nothing for.
    let empty: Vec<Vec<usize>> = out.d.par_chunks_exact_mut(canvas.w * 3).enumerate().map(|(y, line)| {
        let row = canvas.row(y as f64 + 0.5);
        let mut empty = Vec::new();
        // The frames that might be in a run of pixels are looked for once a cell.
        let mut near: Vec<usize> = Vec::new();
        for x in 0..canvas.w {
            if x % cell == 0 {
                let (a, b) = (canvas.ray(x as f64, y as f64), canvas.ray((x + cell) as f64, y as f64));
                near.clear();
                near.extend((0..placed.len()).filter(|i| {
                    placed[*i].find(&a).is_some() || placed[*i].find(&b).is_some()
                }));
            }
            let ray = canvas.surface.join(columns[x], row);
            // The two that see it best.
            let (mut first, mut second) = ((0f32, 0usize, (0f32, 0f32)), (0f32, 0usize, (0f32, 0f32)));
            for i in &near {
                if let Some(place) = placed[*i].find(&ray) {
                    let w = Placed::inside(place) * Piece::room(&placed[*i].small(place)) + 1e-6;
                    if w > first.0 {
                        (second, first) = (first, (w, *i, place));
                    } else if w > second.0 {
                        second = (w, *i, place);
                    }
                }
            }
            if first.0 <= 0.0 {
                let at = (y / cell) * cols + x / cell;
                if empty.last() != Some(&at) {
                    empty.push(at);
                }
                continue;
            }
            let read = |(_, i, (u, v)): (f32, usize, (f32, f32))| {
                let p = &placed[i];
                let field = kit::sample_bilinear(&fields[i], x as f32 / cell as f32, y as f32 / cell as f32);
                p.piece.read(u * p.piece.w as f32 - 0.5, v * p.piece.h as f32 - 0.5)
                    .map(|c| c * p.gain * field)
            };
            let mut px = read(first);
            let apart = (first.0 - second.0) / (first.0 + second.0);
            if apart < SEAM {
                let other = read(second);
                let t = 0.5 + 0.5 * kit::smoothstep(0.0, SEAM, apart);
                px = std::array::from_fn(|c| t * px[c] + (1.0 - t) * other[c]);
            }
            line[x * 3..x * 3 + 3].copy_from_slice(&px);
        }
        empty
    }).collect();
    let mut seen = vec![true; cols * rows];
    for cell in empty.into_iter().flatten() {
        seen[cell] = false;
    }
    (out, seen, (cols, rows))
}

/// The largest rectangle with nothing missing, as fractions, if something is.
fn whole(seen: &[bool], (w, h): (usize, usize)) -> Option<Rect> {
    if seen.iter().all(|s| *s) {
        return None;
    }
    let mut heights = vec![0usize; w + 1];
    let (mut best, mut rect) = (0, (0, 0, w, h));
    for y in 0..h {
        for x in 0..w {
            heights[x] = if seen[y * w + x] { heights[x] + 1 } else { 0 };
        }
        let mut open: Vec<(usize, usize)> = Vec::new();
        for x in 0..=w {
            let mut from = x;
            while let Some((start, high)) = open.last().copied().filter(|(_, high)| *high > heights[x]) {
                open.pop();
                if high * (x - start) > best {
                    (best, rect) = (high * (x - start), (start, y + 1 - high, x - start, high));
                }
                from = start;
            }
            if open.last().is_none_or(|(_, high)| *high < heights[x]) {
                open.push((from, heights[x]));
            }
        }
    }
    let (w, h) = (w as f32, h as f32);
    (best > 0).then(|| (rect.0 as f32 / w, rect.1 as f32 / h, rect.2 as f32 / w, rect.3 as f32 / h))
}

/// A panorama being gathered.
#[derive(Default)]
pub struct Stitcher {
    pieces: Vec<Piece>,
    added: Vec<Added>,
}

impl Stitcher {
    pub fn new() -> Stitcher {
        Stitcher::default()
    }

    /// Add a frame, its lens corrected first.
    pub fn add(&mut self, frame: Frame, lenses: Option<&Database>) -> &Added {
        let mut added = Added::new(self.added.len());
        let held: usize = self.pieces.iter().map(|p| p.half.len() * 2).sum();
        if held + frame.linear.d.len() * 2 > HELD_MOST {
            added.left_out = Some("stack_memory");
        } else {
            let mut frame = crate::develop::lens_corrected(frame, lenses);
            let img = std::mem::replace(&mut frame.linear, Image::new(0, 0));
            frame.saturation = Vec::new();
            self.pieces.push(Piece {
                index: added.index, w: img.w, h: img.h, points: points(&img),
                small: kit::thumbnail(&img, SMALL_EDGE),
                half: img.d.iter().map(|v| to_half(*v)).collect(), frame,
            });
        }
        self.added.push(added);
        self.added.last().unwrap()
    }

    /// Stitch what was gathered: the picture, the frame it keeps the metadata of,
    /// and what was done.
    pub fn finish(mut self) -> Result<(Image, Frame, Notes), String> {
        let n = self.pieces.len();
        if n < 2 {
            return Err("a panorama needs at least two frames".into());
        }
        let points: Vec<&[Point]> = self.pieces.iter().map(|p| p.points.as_slice()).collect();
        let mut found = Vec::new();
        for i in 0..n {
            for j in i + 1..n {
                let m = matches(points[i], points[j]);
                if convincing(m.len(), 0) {
                    found.push((i, j, m));
                }
            }
        }
        // The focal length the file gives, or whichever the matches agree best under.
        let long = FIND_EDGE as f64;
        let told = self.pieces.iter().find_map(|p| {
            let f = p.frame.meta.focal35_mm;
            (f > 0.0).then(|| f as f64 / crate::profile::FULL_FRAME_DIAGONAL_MM as f64
                * long.hypot(long * p.w.min(p.h) as f64 / p.w.max(p.h) as f64))
        });
        let tried: Vec<f64> = match told {
            Some(f) => vec![f],
            None => (0..10).map(|k| long * 0.6 * 1.22f64.powi(k)).collect(),
        };
        let (mut lens, all) = tried.iter().map(|f| {
            let lens = Lens { f: *f, k: 0.0 };
            (lens, pairs(&found, &points, &lens))
        }).max_by_key(|(_, p)| p.iter().map(|p| p.same.len()).sum::<usize>()).unwrap();
        let mut turns = chain(n, &all);
        if placed(&turns) < 2 {
            return Err("no two of the frames overlap".into());
        }
        // Twice: with the lens fitted, more of the matches agree.
        fit(&mut turns, &mut lens, all);
        let all = pairs(&found, &points, &lens);
        let more = chain(n, &all);
        if placed(&more) > placed(&turns) {
            turns = more;
        }
        let off = fit(&mut turns, &mut lens, all);
        let kept: Vec<usize> = (0..n).filter(|i| turns[*i].is_some()).collect();
        let mut own: Vec<Mat3d> = turns.iter().flatten().copied().collect();
        level(&mut own);
        let exposure = |i: &usize| self.pieces[*i].frame.exposure();
        let least = kept.iter().map(exposure).fold(f32::MAX, f32::min);
        let mut placed: Vec<Placed> = kept.iter().zip(&own).map(|(i, r)| {
            Placed::new(&self.pieces[*i], *r, lens, least / exposure(i))
        }).collect();
        even(&mut placed);
        // In the light of the frame nearest the middle.
        let middle = (0..placed.len()).max_by(|a, b| own[*a][2][2].total_cmp(&own[*b][2][2])).unwrap();
        let light = placed[middle].gain;
        placed.iter_mut().for_each(|p| p.gain /= light);
        let canvas = Canvas::around(&placed);
        let (out, seen, cells) = lay(&placed, &canvas);
        drop(placed);
        for i in 0..n {
            if turns[i].is_none() {
                self.added[self.pieces[i].index].left_out = Some("no_correspondence");
            }
        }
        let mut notes = Notes { used: kept.len(), added: self.added, findings: Vec::new() };
        notes.report(&["no_correspondence", "stack_memory"]);
        if off > 2.0 {
            notes.findings.push(Finding::new("parallax", Vec::new(), off as f32));
        }
        let mut frame = self.pieces.swap_remove(kept[middle]).frame;
        frame.meta.covered = whole(&seen, cells);
        frame.meta.stitched = true;
        // It was one frame's, and is corrected.
        frame.meta.embedded_lens = None;
        Ok((out, frame, notes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Meta;

    /// What there is in a direction: something different everywhere, at every size.
    fn scene(r: &V3) -> [f32; 3] {
        let mut v = 0.25;
        for (k, s) in [(7.0, 0.1), (17.0, 0.07), (43.0, 0.05)] {
            let cell = |x: f64| (x * k).floor() as i64;
            let mut n = (cell(r[0] + 3.0) * 73856093) ^ (cell(r[1] + 3.0) * 19349663)
                ^ (cell(r[2] + 3.0) * 83492791);
            n = (n ^ (n >> 13)).wrapping_mul(0x5bd1e995) & 0xffff;
            v += s * (n as f32 / 65535.0 - 0.5);
        }
        [v, 0.8 * v, 0.6 * v]
    }

    const W: usize = 480;
    const H: usize = 320;
    const F: f64 = 520.0;

    fn looking(yaw: f64, pitch: f64, roll: f64) -> Mat3d {
        rotation(&[0.0, 0.0, roll]).mul(&rotation(&[pitch, 0.0, 0.0])).mul(&rotation(&[0.0, yaw, 0.0]))
    }

    fn shot(turn: &Mat3d, gain: f32) -> Frame {
        let mut img = Image::new(W, H);
        let lens = Lens { f: F, k: 0.0 };
        for (i, px) in img.px_mut().iter_mut().enumerate() {
            // Several samples a pixel: a lens does not alias.
            let mut sum = [0f32; 3];
            for s in 0..4 {
                let (x, y) = ((i % W) as f64 + 0.25 + 0.5 * (s % 2) as f64 - W as f64 / 2.0,
                              (i / W) as f64 + 0.25 + 0.5 * (s / 2) as f64 - H as f64 / 2.0);
                let c = scene(&turn.transpose().apply(lens.ray(x, y)));
                (0..3).for_each(|k| sum[k] += 0.25 * c[k] * gain);
            }
            *px = sum;
        }
        Frame { name: "f".into(), linear: img, exif: Vec::new(), saturation: Vec::new(),
                meta: Meta { shutter_s: 0.01 * gain, iso: 100.0, aperture: 8.0, ..Meta::default() } }
    }

    /// Frames turned from one another, in two rows, unevenly exposed and dropped in no
    /// order, come out as the scene, and one of something else is left out.
    #[test]
    fn turned_frames_are_stitched() {
        let mut s = Stitcher::new();
        for (yaw, pitch, roll, gain) in [(0.45, 0.02, 0.01, 1.0), (-0.45, -0.02, 0.0, 1.3), (0.0, 0.0, -0.02, 0.8),
                                         (0.02, 0.35, 0.0, 1.0)] {
            s.add(shot(&looking(yaw, pitch, roll), gain), None);
        }
        s.add(shot(&looking(2.6, 0.0, 0.0), 1.0), None);
        let (img, frame, notes) = s.finish().unwrap();
        assert_eq!(notes.used, 4);
        assert_eq!(notes.added[4].left_out, Some("no_correspondence"));
        assert!(frame.meta.stitched);
        // As wide as the turn and a frame: 0.9 radians and 2 atan(240 / 520).
        let wide = img.w as f64 / (0.9 + 2.0 * (240.0f64 / F).atan()) / F;
        assert!((wide - 1.0).abs() < 0.06, "{wide}");
        // And evenly lit: blocks along the middle vary as the scene does, no more.
        let (x, y, w, h) = frame.meta.covered.unwrap();
        let crop = img.crop((x * img.w as f32) as usize + 8, (y * img.h as f32) as usize + 8,
                            (w * img.w as f32) as usize - 16, (h * img.h as f32) as usize - 16);
        assert!(crop.px().iter().all(|p| p[1] > 0.05), "nothing is missing from what is covered");
        let (n, mut lo, mut hi) = (6, f32::MAX, 0f32);
        for k in 0..n {
            let part = crop.crop(k * crop.w / n, 0, crop.w / n, crop.h);
            let m = part.px().iter().map(|p| p[1]).sum::<f32>() / part.px().len() as f32;
            (lo, hi) = (lo.min(m), hi.max(m));
        }
        assert!(hi / lo < 1.15, "{lo} to {hi}");
    }

    #[test]
    fn the_whole_rectangle_is_found() {
        let mut seen = vec![true; 12 * 6];
        assert_eq!(whole(&seen, (12, 6)), None);
        for x in 0..12 {
            seen[x] = false;
        }
        seen[5 * 12 + 11] = false;
        let (x, y, w, h) = whole(&seen, (12, 6)).unwrap();
        assert_eq!(((x * 12.0).round(), (y * 6.0).round(), (w * 12.0).round(), (h * 6.0).round()),
                   (0.0, 1.0, 11.0, 5.0));
    }

    #[test]
    fn a_lens_goes_there_and_back() {
        for k in [-0.08, 0.0, 0.1] {
            let lens = Lens { f: 900.0, k };
            let (x, y) = lens.project(&lens.ray(310.0, -220.0)).unwrap();
            assert!((x - 310.0).abs() < 0.2 && (y + 220.0).abs() < 0.2, "{k}: {x} {y}");
        }
        // Past its bend it sees nothing.
        assert!(Lens { f: 900.0, k: -0.1 }.project(&[2.5, 0.0, 1.0]).is_none());
    }
}
