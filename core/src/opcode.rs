//! What a DNG asks for to be done to its values before they are a picture:
//! gain maps (`OpcodeList2`), with which phones even out their lens's shading,
//! a colour at a time. Other opcodes are left alone.

/// The opcode for a gain map.
const GAIN_MAP: u32 = 9;

/// Gains on a grid over the active area, for some of its photosites.
#[derive(Clone, Debug, PartialEq)]
pub struct GainMap {
    /// The photosites: top, left, bottom, right of the active area, and every
    /// how many rows and columns.
    area: [usize; 4],
    pitch: [usize; 2],
    planes: std::ops::Range<usize>,
    /// The grid: points down and across, how far apart and where the first one
    /// is, in fractions of the active area.
    points: [usize; 2],
    spacing: [f64; 2],
    origin: [f64; 2],
    map_planes: usize,
    gains: Vec<f32>,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_be_bytes)
    }
    fn size(&mut self) -> Option<usize> {
        self.u32().map(|v| v as usize)
    }
    fn f64(&mut self) -> Option<f64> {
        self.take().map(f64::from_be_bytes)
    }
    fn f32(&mut self) -> Option<f32> {
        self.take().map(f32::from_be_bytes)
    }
}

/// The gain maps of an opcode list, which is big-endian whatever the file is.
/// A list that breaks off keeps what came before.
pub fn gain_maps(list: &[u8]) -> Vec<GainMap> {
    let mut maps = Vec::new();
    let mut r = Reader(list);
    let count = r.u32().unwrap_or(0);
    for _ in 0..count {
        let mut head = || Some((r.u32()?, r.u32()?, r.u32()?, r.size()?));
        let Some((id, _version, _flags, size)) = head() else { break };
        let Some((body, rest)) = r.0.split_at_checked(size) else { break };
        r.0 = rest;
        if id == GAIN_MAP {
            maps.extend(gain_map(body));
        }
    }
    maps
}

fn gain_map(body: &[u8]) -> Option<GainMap> {
    let mut r = Reader(body);
    let area = [r.size()?, r.size()?, r.size()?, r.size()?];
    let (plane, planes) = (r.size()?, r.size()?);
    let pitch = [r.size()?, r.size()?];
    let points = [r.size()?, r.size()?];
    let spacing = [r.f64()?, r.f64()?];
    let origin = [r.f64()?, r.f64()?];
    let map_planes = r.size()?;
    let count = points[0].checked_mul(points[1])?.checked_mul(map_planes)?;
    if count == 0 || pitch.contains(&0) || count.checked_mul(4)? > r.0.len()
        || spacing.iter().chain(&origin).any(|v| !v.is_finite()) {
        return None;
    }
    let gains: Vec<f32> = (0..count).map(|_| r.f32()).collect::<Option<_>>()?;
    if gains.iter().any(|g| !g.is_finite() || *g <= 0.0) {
        return None;
    }
    Some(GainMap { area, pitch, planes: plane..plane.saturating_add(planes), points, spacing,
                   origin, map_planes, gains })
}

/// See `GainMap::place`.
pub type Place = (usize, usize, f32);

impl GainMap {
    /// The gain of a photosite of the active area, `w` by `h`, for one of its
    /// components; none where the map says nothing of it.
    pub fn at(&self, x: usize, y: usize, plane: usize, w: usize, h: usize) -> Option<f32> {
        let [top, left, bottom, right] = self.area;
        if y < top || y >= bottom || x < left || x >= right || !self.planes.contains(&plane)
            || (y - top) % self.pitch[0] != 0 || (x - left) % self.pitch[1] != 0 {
            return None;
        }
        Some(self.between(self.place(y, h, 0), self.place(x, w, 1), plane))
    }

    /// Whether it is more than a gain for the whole frame.
    pub fn varies(&self) -> bool {
        let (low, high) = self.gains.iter().fold((f32::MAX, 0f32), |(l, h), g| (l.min(*g), h.max(*g)));
        high > 1.05 * low
    }

    /// Where a row (0) or a column (1) of the active area is on the grid: the points
    /// before and after it, and how far between them.
    pub fn place(&self, i: usize, size: usize, k: usize) -> Place {
        let last = (self.points[k] - 1) as f64;
        let at = ((i as f64 + 0.5) / size as f64 - self.origin[k]) / self.spacing[k];
        let at = if at.is_finite() { at.clamp(0.0, last) } else { 0.0 };
        (at as usize, (at as usize + 1).min(last as usize), at.fract() as f32)
    }

    fn between(&self, (y0, y1, fy): Place, (x0, x1, fx): Place, plane: usize) -> f32 {
        let c = (plane - self.planes.start).min(self.map_planes - 1);
        let gain = |y: usize, x: usize| self.gains[(y * self.points[1] + x) * self.map_planes + c];
        let across = |y: usize| gain(y, x0) + (gain(y, x1) - gain(y, x0)) * fx;
        across(y0) + (across(y1) - across(y0)) * fy
    }

    /// Multiply `out` by the gains of a row of a mosaic, whose columns are at `columns`.
    pub fn row(&self, y: usize, h: usize, columns: &[Place], out: &mut [f32]) {
        let [top, left, bottom, right] = self.area;
        if y < top || y >= bottom || !self.planes.contains(&0) || (y - top) % self.pitch[0] != 0 {
            return;
        }
        let at = self.place(y, h, 0);
        for x in (left..right.min(out.len())).step_by(self.pitch[1]) {
            out[x] *= self.between(at, columns[x], 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list with one map of 2x2 gains over the odd columns of a 10x10 area,
    /// after an opcode of another kind.
    fn list() -> Vec<u8> {
        let mut body = Vec::new();
        for v in [0u32, 1, 10, 10, 0, 1, 1, 2, 2, 2] {
            body.extend(v.to_be_bytes());
        }
        for v in [1.0f64, 1.0, 0.0, 0.0] {
            body.extend(v.to_be_bytes());
        }
        body.extend(1u32.to_be_bytes());
        for v in [1.0f32, 3.0, 1.0, 3.0] {
            body.extend(v.to_be_bytes());
        }
        let mut out = 2u32.to_be_bytes().to_vec();
        for (id, body) in [(1u32, vec![7u8; 5]), (GAIN_MAP, body)] {
            for v in [id, 0x0103_0000, 0, body.len() as u32] {
                out.extend(v.to_be_bytes());
            }
            out.extend(body);
        }
        out
    }

    #[test]
    fn a_gain_map_is_read_and_interpolated() {
        let maps = gain_maps(&list());
        assert_eq!(maps.len(), 1);
        assert!(maps[0].varies());
        assert!(!GainMap { gains: vec![2.0; 4], ..maps[0].clone() }.varies());
        let at = |x, y| maps[0].at(x, y, 0, 10, 10);
        assert_eq!(at(2, 4), None, "a column it says nothing of");
        assert!((at(5, 4).unwrap() - (1.0 + 2.0 * 0.55)).abs() < 1e-6);
        assert!((at(1, 0).unwrap() - 1.3).abs() < 1e-6);
        assert_eq!(maps[0].at(5, 4, 1, 10, 10), None, "another plane");
    }

    #[test]
    fn a_row_is_given_what_each_of_its_photosites_is() {
        let map = &gain_maps(&list())[0];
        let columns: Vec<_> = (0..12).map(|x| map.place(x, 10, 1)).collect();
        for y in 0..12 {
            let mut row = [2.0f32; 12];
            map.row(y, 10, &columns, &mut row);
            for (x, v) in row.iter().enumerate() {
                assert_eq!(*v, 2.0 * map.at(x, y, 0, 10, 10).unwrap_or(1.0), "{x} {y}");
            }
        }
    }

    #[test]
    fn a_broken_list_is_no_map_rather_than_a_panic() {
        let whole = list();
        for n in 0..whole.len() {
            assert!(gain_maps(&whole[..n]).is_empty(), "cut at {n}");
        }
        assert!(gain_maps(&[0xff; 64]).is_empty());
    }
}
