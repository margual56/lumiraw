//! One photograph, open for developing.

use crate::{Edit, Image, Progress, Report};
use lumiraw_core::develop::Development;
use lumiraw_core::geometry::Rect;
use lumiraw_core::{hdr, output};
use kit::Range;
use serde_json::Value;

/// How big a development should be.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Size {
    /// Scaled so its longer side is this many pixels (a preview).
    LongEdge(usize),
    /// Every pixel the sensor recorded (an export, or the 100 % view).
    Full,
}

impl Size {
    fn edge(self) -> Option<usize> {
        match self {
            Size::LongEdge(e) => Some(e),
            Size::Full => None,
        }
    }
}

/// A developed picture and everything the pipeline decided on the way.
pub struct Developed {
    pub image: Image,
    /// What each stage did, or why it did not.
    pub report: Report,
    /// The automatic corrections, each with what it decided and whether it can
    /// be switched off, for the interface's list.
    pub toggles: Value,
    /// The rectangle kept of the framing canvas, as fractions, when the edit
    /// crops or straightens.
    pub crop: Option<Rect>,
}

/// The colour space an export is written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColourSpace {
    Srgb,
    /// Through the printer's profile (see `colour`), with this intent.
    Cmyk(crate::Intent),
    /// Display P3 (not WebP).
    P3,
    /// For an HDR screen (JPEG, 16-bit PNG and TIFF only).
    Hdr,
}

impl ColourSpace {
    /// `srgb`, `p3`, `hdr`, or `cmyk:` and an intent (`cmyk:relative`); CMYK without an
    /// intent is perceptual, and anything else is sRGB.
    pub fn from_code(code: &str) -> ColourSpace {
        match code.split_once(':').map_or((code, ""), |(s, i)| (s, i)) {
            ("cmyk", intent) => ColourSpace::Cmyk(
                crate::Intent::from_id(intent).unwrap_or(crate::Intent::Perceptual)),
            ("p3", _) => ColourSpace::P3,
            ("hdr", _) => ColourSpace::Hdr,
            _ => ColourSpace::Srgb,
        }
    }
}

/// How to save a picture.
#[derive(Clone, Debug)]
pub struct Export {
    /// `png8`, `png16`, `jpeg`, `tiff` or `webp`.
    pub format: String,
    /// 1..100, for the lossy formats.
    pub quality: u8,
    /// Scale down so the longer side is this long; `None` keeps every pixel.
    pub long_edge: Option<usize>,
    /// The moment of the export (EXIF `YYYY:MM:DD HH:MM:SS+HH:MM`), for the
    /// file's own modified date. Passed in because wasm has no clock.
    pub modified: Option<String>,
    /// sRGB, CMYK for print (JPEG and TIFF only), or HDR.
    pub space: ColourSpace,
}

impl Export {
    pub fn new(format: &str) -> Export {
        Export { format: format.to_string(), quality: 92, long_edge: None, modified: None,
                 space: ColourSpace::Srgb }
    }
}

/// What an export encodes to.
pub enum Encoded {
    /// A finished file.
    File { bytes: Vec<u8>, mime: &'static str, ext: &'static str },
    /// WebP, which the host encodes (there is no pure-Rust encoder worth
    /// carrying).
    Canvas { image: Image, exif: Vec<u8> },
}

pub struct Exported {
    pub width: usize,
    pub height: usize,
    pub encoded: Encoded,
    /// When the photograph was taken, as the file records it, for dating the
    /// entry if the export goes into a zip.
    pub captured: Option<String>,
}

/// An open raw file. Decoding and lens correction are done once and kept, so
/// developing it again with different settings is cheap.
pub struct Photo {
    dev: Development,
}

impl Photo {
    pub(crate) fn new(dev: Development) -> Photo {
        Photo { dev }
    }

    /// Find this photograph's lens again in a set of calibrations that has
    /// grown since it was opened; see `Lenses::extend`.
    pub fn use_lenses(&mut self, lenses: &crate::Lenses) {
        self.dev.use_lenses(&lenses.0);
    }

    /// The lens mount whose calibrations `lenses` still lacks for this
    /// photograph, if any: the one to load before its lens can be corrected.
    pub fn missing_mount(&self, lenses: &crate::Lenses) -> Option<String> {
        self.dev.missing_mount(&lenses.0)
    }

    pub fn width(&self) -> usize {
        self.dev.width()
    }
    pub fn height(&self) -> usize {
        self.dev.height()
    }

    /// Size, camera, lens, capture profile and notes, and the export formats,
    /// as the interface shows them.
    pub fn describe(&self) -> Value {
        crate::with_formats(self.dev.describe())
    }

    /// Develop with these settings, cropped to the framing.
    pub fn develop(&mut self, edit: &Edit, size: Size, progress: Progress) -> Developed {
        self.render(edit, size, true, progress)
    }

    /// Develop with these settings on the whole framing canvas, uncropped:
    /// what the framing step shows while a crop is being placed.
    pub fn develop_canvas(&mut self, edit: &Edit, size: Size, progress: Progress) -> Developed {
        self.render(edit, size, false, progress)
    }

    fn render(&mut self, edit: &Edit, size: Size, crop: bool, progress: Progress) -> Developed {
        let (image, report) = self.dev.render(edit, size.edge(), crop, progress);
        let toggles = self.dev.toggles(edit, &report);
        let crop = lumiraw_core::geometry::effective_crop(self.dev.width(), self.dev.height(),
                                                          &edit.framing);
        Developed { image, report, toggles, crop }
    }

    /// A piece of the picture at full size, for looking at 100 %.
    pub fn develop_region(&mut self, edit: &Edit, centre: (f32, f32), size: (usize, usize),
                          progress: Progress) -> crate::Region {
        self.dev.render_region(edit, centre, size, Range::Sdr, progress)
    }

    /// The same for an HDR screen: the piece, and it as a JPEG with a gain map.
    pub fn develop_region_hdr(&mut self, edit: &Edit, centre: (f32, f32), size: (usize, usize),
                              progress: Progress) -> Result<(Value, Vec<u8>), String> {
        let region = self.dev.render_region(edit, centre, size, Range::Sdr, progress);
        let place = region.place();
        // Kept in 8 bits while the other is developed, as in an export.
        let base = hdr::base8(&region.image);
        drop(region);
        let wide = self.dev.render_region(edit, centre, size, Range::Hdr, None).image;
        Ok((place, hdr::save(wide, Some(&base), "jpeg", 95, &[], None)?))
    }

    /// Let go of the full-size frame `develop_region` keeps between calls.
    pub fn release_region(&mut self) {
        self.dev.release_region();
    }

    /// Develop for an HDR screen, as a preview: a JPEG with a gain map, and what
    /// `develop` says of the ordinary picture in it.
    pub fn preview_hdr(&mut self, edit: &Edit, size: Size, progress: Progress)
                       -> Result<(Vec<u8>, Report, Value), String> {
        let export = Export { quality: 90, long_edge: size.edge(), space: ColourSpace::Hdr,
                              ..Export::new("jpeg") };
        let (bytes, _, _, report) = self.export_hdr(edit, &export, None, progress)?;
        let report = report.unwrap_or_default();
        let toggles = self.dev.toggles(edit, &report);
        Ok((bytes, report, toggles))
    }

    /// Keep an edit within the part of a merge that every frame covers.
    pub fn fit(&self, edit: &mut Edit) {
        edit.framing.within = edit.framing.within.or(self.dev.meta.covered);
    }

    /// A merged frame as a DNG, undeveloped.
    pub fn dng(&self, modified: Option<&str>) -> Vec<u8> {
        self.dev.dng(modified)
    }

    /// Show `before` as bright as the picture the camera embedded in the file, if it
    /// did; some take most of a second to read.
    pub fn match_camera(&mut self, bytes: &[u8]) {
        if let Ok(preview) = lumiraw_core::decode::thumbnail(bytes, 200, 120) {
            self.dev.match_camera(&preview);
        }
    }

    /// The same photograph with every automatic correction switched off (the
    /// photographer's own choices kept), for a before/after comparison.
    pub fn before(&mut self, edit: &Edit, size: Size) -> Image {
        self.dev.baseline(edit, size.edge())
    }

    /// Develop at export size and encode.
    pub fn export(&mut self, edit: &Edit, export: &Export, mut progress: Progress)
                  -> Result<Exported, String> {
        let long_edge = export.long_edge.map(|e| self.dev.edge_for(edit, e));
        let export = &Export { long_edge, ..export.clone() };
        let modified = export.modified.as_deref().filter(|s| !s.is_empty());
        // Refused before the development, not after it.
        match export.space {
            ColourSpace::Srgb => {}
            ColourSpace::P3 => output::check_space(&export.format, output::Space::P3)?,
            ColourSpace::Cmyk(intent) => crate::colour::with_profile(|p| {
                output::check_space(&export.format, output::Space::Cmyk(p, intent))
            })?,
            ColourSpace::Hdr => {
                let (bytes, width, height, _) = self.export_hdr(edit, export, modified, progress)?;
                return Ok(Exported { width, height, encoded: file(&export.format, bytes),
                                     captured: self.captured() });
            }
        }
        let image = {
            let mut scaled = progress.as_mut().map(|cb| {
                let f: Box<dyn FnMut(f32, &str) + '_> = Box::new(move |f, code| cb(f * 0.8, code));
                f
            });
            let inner: Progress = match scaled.as_mut() {
                Some(b) => Some(&mut **b),
                None => None,
            };
            match export.space {
                ColourSpace::P3 => self.dev.render_wide(edit, export.long_edge, true, inner),
                _ => self.dev.render(edit, export.long_edge, true, inner).0,
            }
        };
        let (width, height) = (image.w, image.h);
        let captured = self.captured();
        let meta = &self.dev.exif;
        if let Some(cb) = progress.as_mut() {
            cb(0.85, "encoding");
        }
        let encoded = if export.format == "webp" {
            let exif = output::exif_block(width, height, meta, modified);
            Encoded::Canvas { image, exif }
        } else {
            let (fmt, quality) = (&export.format, export.quality.clamp(1, 100));
            let save = |space: output::Space| {
                output::save_in(&image, fmt, quality, meta, modified, space)
            };
            let bytes = match export.space {
                ColourSpace::Hdr => unreachable!("returned above"),
                ColourSpace::Srgb => save(output::Space::Srgb)?,
                ColourSpace::P3 => save(output::Space::P3)?,
                ColourSpace::Cmyk(intent) => {
                    crate::colour::with_profile(|p| save(output::Space::Cmyk(p, intent)))?
                }
            };
            file(&export.format, bytes)
        };
        if let Some(cb) = progress.as_mut() {
            cb(1.0, "done");
        }
        Ok(Exported { width, height, encoded, captured })
    }

    /// `export`, for an HDR screen: the file, the picture's size, and the report
    /// of the ordinary picture where the file has one.
    fn export_hdr(&mut self, edit: &Edit, export: &Export, modified: Option<&str>,
                  mut progress: Progress)
                  -> Result<(Vec<u8>, usize, usize, Option<Report>), String> {
        hdr::check(&export.format)?;
        let mut part = |from: f32, to: f32, f: f32, code: &str| {
            if let Some(cb) = progress.as_mut() {
                cb(from + (to - from) * f, code);
            }
        };
        // A JPEG's base picture first, and kept in 8 bits: two full-size frames
        // in floating point are more than a large sensor leaves room for.
        let jpeg = export.format == "jpeg";
        let half = if jpeg { 0.42 } else { 0.0 };
        let (base, report) = jpeg.then(|| {
            let mut cb = |f: f32, code: &str| part(0.0, half, f, code);
            let (image, report) = self.dev.render(edit, export.long_edge, true, Some(&mut cb));
            (hdr::base8(&image), report)
        }).unzip();
        let image = {
            let mut cb = |f: f32, code: &str| part(half, 0.84, f, code);
            self.dev.render_hdr(edit, export.long_edge, true, Some(&mut cb))
        };
        let (w, h) = (image.w, image.h);
        part(0.85, 1.0, 0.0, "encoding");
        let bytes = hdr::save(image, base.as_deref(), &export.format,
                              export.quality.clamp(1, 100), &self.dev.exif, modified)?;
        part(0.85, 1.0, 1.0, "done");
        Ok((bytes, w, h, report))
    }

    /// When the photograph was taken, so that a bundle can date each member
    /// by it rather than by the moment the zip was written.
    fn captured(&self) -> Option<String> {
        lumiraw_core::exif::captured_at(&self.dev.exif)
    }

    /// Wheels that bring this photograph's colour toward a reference, given as
    /// sRGB RGBA pixels: the settings' `wheels` to use.
    pub fn match_colour(&mut self, edit: &Edit, rgba: &[u8], w: usize, h: usize) -> Value {
        let reference = output::from_rgba8(rgba, w, h);
        self.dev.match_colour(edit, &reference).to_json()
    }

    /// Where a filter following the sky or the subject would reach, as a grey
    /// picture over the framed photograph (white is all the way); `None` when
    /// that mask cannot be found (the subject before the segmenter is loaded).
    pub fn mask(&mut self, edit: &Edit, kind: &str) -> Option<Image> {
        let kind = lumiraw_core::masks::Kind::from_code(kind)?;
        let plane = self.dev.mask(edit, kind)?;
        let mut img = Image::new(plane.w, plane.h);
        for (px, v) in img.px_mut().iter_mut().zip(&plane.d) {
            *px = [*v; 3];
        }
        Some(img)
    }

    /// What skin looks like on this photograph's faces, for the settings'
    /// `skin`: `{hue, chroma, faces}`, or `{faces: 0}` when there are none.
    pub fn skin(&mut self, edit: &Edit) -> Result<Value, String> {
        let found = crate::models::with("face-detector", |g| self.dev.measure_skin(edit, g))?;
        Ok(match found {
            Some((skin, faces)) => serde_json::json!({"hue": kit::round_to(skin.hue, 4),
                "chroma": kit::round_to(skin.chroma, 4), "faces": faces}),
            None => serde_json::json!({"faces": 0}),
        })
    }

    /// The camera's metadata as read from the file, as the export carries it.
    pub fn exif(&self) -> &[lumiraw_core::exif::Entry] {
        &self.dev.exif
    }

    pub(crate) fn from_merge(name: &str, image: Image, meta: lumiraw_core::decode::Meta,
                             exif: Vec<lumiraw_core::exif::Entry>,
                             lenses: Option<&crate::Lenses>) -> Photo {
        Photo::new(Development::from_frame(name, image, meta, exif, lenses.map(|l| &l.0)))
    }
}

/// A finished file of this format.
fn file(fmt: &str, bytes: Vec<u8>) -> Encoded {
    let spec = output::format_spec(fmt);
    Encoded::File { bytes, mime: spec.mime, ext: spec.ext }
}
