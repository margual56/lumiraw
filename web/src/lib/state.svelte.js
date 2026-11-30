/** The whole wizard's state, as runes. */

import { fileKey, recall } from './memory.js';
import { foldTableLook } from './looks.js';

export const STEPS = ['step.upload', 'step.framing', 'step.refocus', 'step.brightness',
                      'step.wb', 'step.vibrance', 'step.local', 'step.compare', 'step.looks',
                      'step.download'];

export const UPLOAD = 0, FRAME = 1, REFOCUS = 2, EXPOSURE = 3, WB = 4,
             VIBRANCE = 5, LOCAL = 6, COMPARE = 7, LOOKS = 8, DOWNLOAD = 9;

/** Whether a step is worth showing for the photograph in hand. */
export const stepVisible = (i) => i !== REFOCUS || app.focus?.verdict === 'soft';

const wheel = () => ({ hue: 0, amount: 0, lum: 0 });
export const blankWheels = () => ({ shadows: wheel(), midtones: wheel(), highlights: wheel(),
                                    global: wheel(), balance: 0, blending: 0.5 });

export const defaultSettings = () => ({
  framing: { angle: 0, perspective_v: 0, perspective_h: 0, crop: null, auto_fit: true,
             within: null },   // the part of a merge every frame covers
  exposure_rect: null,
  exposure_bias: 0,
  shadows: 0,
  midtones: 0,
  highlights: 0,
  refocus: 0,
  clarity: 0,        // local contrast, -1..1, on top of what the tone map kept
  dehaze: 0,         // haze out (to 1) or in (to -1); core/src/dehaze.rs
  denoise: 0,        // noise reduction, -1..1, on top of what was measured
  // Deep noise reduction on the raw mosaic (core/src/denoise.rs), done when
  // the file is opened, so turning it on opens the file again.
  deep_denoise: false,
  // Local work, in fractions of the framed picture.
  filters: [],
  spots: [],         // [{ at, r }]: healed spots
  wb_rect: null,
  temperature: 0,
  tint: 0,
  vibrance: 0,
  preset: 'natural',
  // The named look the grade was started from (core/src/looks.rs), by id; ''
  // for none. Only a name: choosing a look fills in the curves, mixer, wheels
  // and monochrome below (lib/looks.js), and those are what is developed.
  look: '',
  // The photographer's curves.
  curves: { strength: 1, rgb: [], r: [], g: [], b: [] },
  // Eight hue bands, each with a hue, a saturation and a lightness. Only the
  // bands that have been touched are here; the rest are absent and mean zero.
  mixer: {},
  // Colour grading wheels (core/src/wheels.rs): an Oklab hue in degrees, how
  // far out the point is, and a lightness, per zone; and where the zones meet.
  wheels: blankWheels(),
  // What skin looks like on this photograph's faces, `{ hue, chroma }` in
  // Oklab; null until measured, false when there were no faces to measure.
  skin: null,
  // How much of vibrance and the wheels is kept off skin.
  skin_protect: 0.55,
  // How much of the loaded 3D table to apply, and which one is loaded.
  lut: 0,
  lut_id: '',
  // The three things a curve cannot do, each 0..1. See `core/src/effects.rs`.
  monochrome: 0,
  vignette: 0,
  grain: 0,
  // The lens corrected for: '' to find it from the file, 'camera' for the
  // camera's own corrections, or a lens's model in the lens database.
  lens: '',
  enabled: {},
});

/** The part of the settings that is a grade rather than a correction. */
export const GRADE_KEYS = ['preset', 'look', 'curves', 'mixer', 'wheels', 'lut', 'lut_id',
                           'monochrome', 'vignette', 'grain'];

/** Whether these settings carry any grade at all. */
export function hasGrade(settings) {
  const blank = defaultSettings();
  return GRADE_KEYS.some((k) => JSON.stringify(settings[k]) !== JSON.stringify(blank[k]));
}

function readStraight() {
  try {
    return localStorage.getItem('lumiraw.straight') === '1';
  } catch {
    return false;
  }
}

export function setStraight(on) {
  app.straight = on;
  try {
    localStorage.setItem('lumiraw.straight', on ? '1' : '0');
  } catch {
    // Private windows may refuse; the choice still holds for this visit.
  }
}

export const app = $state({
  id: null,
  version: __APP_VERSION__,   // stamped in at build time, from core/Cargo.toml
  info: null,
  step: UPLOAD,
  settings: defaultSettings(),
  ratio: '',                 // locked crop aspect, '' = free
  keepGrade: true,           // carry the grade to the next photograph
  // Open photographs straight at the download step, everything automatic.
  straight: readStraight(),
  showHistogram: true,       // the histogram in the corner of the picture
  showClipping: false,       // blown and crushed marked on the picture (J)
  coverCrop: null,           // largest empty-corner-free crop for the current tilt
  framingHint: null,         // what the framing step measured and could offer
  focus: null,               // { verdict, edge_px, blur_px } from the pipeline
  toggles: [],
  looks: [],                 // the named grades, read out of the wasm once
  curve: null,               // { rgb, r, g, b } baked tables, for the plot
  lut: null,                 // the loaded .cube, if any: { size, title, id, bytes, name }
  // Colour out. `space` is what the download is written in (srgb, hdr or cmyk),
  // `mergeSpace` what a merged bracket is; the printer's
  // profile (`profile`, as the module describes it, Coated FOGRA39 until one
  // is loaded) is what CMYK is written through and what `proof` previews.
  colour: { space: 'srgb', mergeSpace: 'hdr', intent: 'perceptual', proof: false, profile: null },

  // What is happening right now, for the progress bar.
  busy: false,
  // A control is being dragged and the picture should follow it as it moves:
  // previews go out as fast as they come back rather than after a pause.
  live: false,
  busyKey: '',            // translation key for what is running
  busyParams: {},
  progress: null,     // { fraction, code } straight from the pipeline
  job: null,          // { progress, stage, elapsed }
  message: '',
  exportState: '',

  // Rendered results, each tagged with the settings they were produced from.
  frame: { key: null, image: '', angle: 0 },   // framing step: whole canvas, uncropped
  preview: { key: null, image: '' },    // the cropped picture
  wipe: { key: null, before: '', after: '' },
  ungraded: { key: null, image: '' },   // grade step's "before": everything but the grade
  output: { key: null, image: '' },     // download step, fully graded
  // The piece of the picture the 100 % view is showing, at full resolution,
  // while that view is open.
  full: noPiece(),

  // Every raw dropped together, for the filmstrip.
  roll: [],
  rollAt: -1,

  // Which file the open photograph came from, as `memory.fileKey` puts it, so
  // its settings can be remembered.
  fileKey: null,
  restored: false,
});

/** The settings a photograph from the roll is exported with. */
export function settingsFor(index) {
  if (index === app.rollAt) return $state.snapshot(app.settings);
  const own = app.roll[index]?.settings ?? usable(recall(fileKey(app.roll[index]?.file)));
  if (own) return own;
  const grade = Object.fromEntries(GRADE_KEYS.map((k) => [k, $state.snapshot(app.settings[k])]));
  return { ...defaultSettings(), ...grade };
}

/** Remembered settings as they can be used now. */
export function usable(saved) {
  if (!saved) return null;
  const out = { ...defaultSettings(), ...foldTableLook(saved) };
  if (!app.lut || app.lut.id !== out.lut_id) {
    out.lut = 0;
    out.lut_id = '';
  }
  return out;
}

/** These settings with the grade step's own work taken off. */
export function ungraded(settings) {
  const blank = defaultSettings();
  return { ...$state.snapshot(settings), look: '', curves: blank.curves, mixer: blank.mixer,
           wheels: blank.wheels,
           lut: 0, monochrome: 0, vignette: 0, grain: 0 };
}

// Everything a render depends on. Derived once per change: the key is asked
// for from several components on every edit.
const keyOf = (settings) => `${app.id}|${JSON.stringify(settings)}`;
const key = $derived(keyOf(app.settings));
export const settingsKey = () => key;

// The proof each preview is asked for, sent with the request: the intent, or
// '' for none. The view key is built from the same value, so a preview is
// never cached under a proof it was not made with. Kept apart from
// `settingsKey`, which also drives the undo history and what is remembered per
// photograph, neither of which a proof belongs in.
const proof = $derived(app.colour.proof ? app.colour.intent : '');
export const proofParam = () => proof;
const proofTag = $derived(proof ? `|proof:${proof}:${app.colour.profile?.id ?? ''}` : '');
const view = $derived(key + proofTag);
export const viewKey = () => view;

// What a download is written in, as the module takes it. The choice stays as
// it was made; an RGB printer's profile only means it cannot be CMYK now.
const cmykOk = $derived(!app.colour.profile || app.colour.profile.kind === 'cmyk');
export const canCmyk = () => cmykOk;
// A merged bracket is shot for its range, so it is written in HDR unless the
// photographer says otherwise; that choice is kept apart from the one for
// single photographs.
const spaceFor = $derived(app.info?.bracket ? 'mergeSpace' : 'space');
export const setSpace = (space) => { app.colour[spaceFor] = space; };
const space = $derived.by(() => {
  const chosen = app.colour[spaceFor];
  if (cmykOk && chosen === 'cmyk') return `cmyk:${app.colour.intent}`;
  return ['hdr', 'p3'].includes(chosen) ? chosen : 'srgb';
});
export const exportSpace = () => space;
export const exportsHdr = () => space === 'hdr';
export const exportsP3 = () => space === 'p3';
export const exportsCmyk = () => space.startsWith('cmyk');
// What will be written in HDR is previewed in HDR, but for a proof: print has no
// HDR. The steps that show it key their pictures on it; framing does not.
const hdrPreview = $derived(space === 'hdr' && !proof);
export const previewsHdr = () => hdrPreview;
const hdrTag = $derived(hdrPreview ? '|hdr' : '');
export const shownKey = () => view + hdrTag;
/** The same for settings other than the current ones. */
export const shownKeyOf = (settings) => keyOf(settings) + proofTag + hdrTag;
/** Whether a merge made now will be written in HDR. */
export const mergesHdr = () => app.colour.mergeSpace === 'hdr';

/** Whether a settings key is for settings nobody has touched. */
export const isBlank = (k) => k === keyOf(defaultSettings());

/** A crop rectangle or a metering box belongs to the picture it was drawn on;
 *  carrying either onto the next file silently develops it wrongly. */
export function resetForNewPhoto() {
  // A loaded 3D table outlives the photograph it was first tried on.
  const table = app.lut && app.keepGrade
    ? { lut: app.settings.lut, lut_id: app.settings.lut_id } : {};
  const grade = app.keepGrade
    ? Object.fromEntries(GRADE_KEYS.filter((k) => !k.startsWith('lut'))
        .map((k) => [k, $state.snapshot(app.settings[k])]))
    : {};
  app.settings = { ...defaultSettings(), ...grade, ...table };
  app.fileKey = null;
  app.restored = false;
  app.ratio = '';
  app.coverCrop = null;
  app.focus = null;
  app.toggles = [];
  app.curve = null;
  app.exportState = '';
  app.job = null;
  app.progress = null;
  app.frame = { key: null, image: '', angle: 0 };
  app.preview = { key: null, image: '' };
  app.wipe = { key: null, before: '', after: '' };
  app.ungraded = { key: null, image: '' };
  app.output = { key: null, image: '' };
  dropPiece();
}

/** Let go of the piece the 100 % view shows. */
export function dropPiece() {
  app.full.bitmap?.close();
  if (app.full.image) URL.revokeObjectURL(app.full.image);
  app.full = noPiece();
}

function noPiece() {
  return { key: null, bitmap: null, image: '', x: 0, y: 0, width: 0, height: 0,
           fullWidth: 0, fullHeight: 0 };
}
