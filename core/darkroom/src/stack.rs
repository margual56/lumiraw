//! Many frames of one scene stacked into one photograph: averaged, the median,
//! the brightest, or the sharpest of each part; or several side by side, stitched.

use crate::{DecodeError, Lenses, Photo};
use lumiraw_core::develop::lens_corrected;
use lumiraw_core::merge::Frame;
use lumiraw_core::pano::Stitcher;
use lumiraw_core::stack::{Added, Mode, Notes, Options, Stacker};
use serde_json::{json, Value};

/// The code of a panorama, among the stack's modes.
const PANORAMA: &str = "pano";

/// A stack being gathered: each frame is decoded, lined up and folded in as
/// it arrives, and let go. A panorama's are kept until it is stitched.
pub enum Stack {
    Fold(Stacker),
    Panorama(Stitcher),
}

impl Stack {
    /// By its mode's code; none if there is no such mode.
    pub fn begin(code: &str, align: bool) -> Option<Stack> {
        if code == PANORAMA {
            return Some(Stack::Panorama(Stitcher::new()));
        }
        Some(Stack::Fold(Stacker::new(Options::new(Mode::from_code(code)?, align))))
    }

    /// Decode a frame and fold it in. A panorama's lenses are corrected on the way.
    pub fn add(&mut self, name: &str, bytes: &[u8], lenses: Option<&Lenses>)
               -> Result<Added, DecodeError> {
        let frame = Frame::open(name, bytes)?;
        Ok(match self {
            Stack::Fold(stack) => stack.add(frame),
            Stack::Panorama(pano) => pano.add(lens_corrected(frame, lenses.map(|l| &l.0))),
        }.clone())
    }

    /// The stacked photograph, ready to develop. The page reports the
    /// progress, frame by frame, so this does not.
    pub fn finish(self, lenses: Option<&Lenses>) -> Result<(Photo, Value), String> {
        let (image, reference, notes, code, done) = match self {
            Stack::Fold(stack) => {
                let code = stack.mode().code();
                let (image, reference, notes) = stack.finish()?;
                (image, reference, notes, code, "stacked")
            }
            Stack::Panorama(pano) => {
                let (image, reference, notes) = pano.finish()?;
                (image, reference, notes, PANORAMA, "stitched")
            }
        };
        let photo = Photo::from_merge(&format!("{} ({done})", reference.name), image,
                                      reference.meta, reference.exif, lenses);
        Ok((photo, notes_json(code, &notes)))
    }
}

/// One frame's fate, as the interface reads it.
pub fn added_json(a: &Added) -> Value {
    json!({
        "index": a.index,
        "left_out": a.left_out,
        "shift": [a.shift.0, a.shift.1],
        "scale": (a.scale * 10000.0).round() / 10000.0,
        "stops": (a.stops * 100.0).round() / 100.0,
    })
}

fn notes_json(mode: &str, notes: &Notes) -> Value {
    json!({
        "mode": mode,
        "frames": notes.added.len(),
        "used": notes.used,
        "added": notes.added.iter().map(added_json).collect::<Vec<_>>(),
        "findings": notes.findings.iter().map(crate::finding_json).collect::<Vec<_>>(),
    })
}
