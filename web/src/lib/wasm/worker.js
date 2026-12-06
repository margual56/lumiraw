/** The pipeline, off the main thread. */

let wasm = null;          // exports
let memory = null;
let ready = null;         // the init promise
let current = null;       // id of the call in flight, for progress messages
let queue = Promise.resolve();   // one request at a time: one wasm session

/** What the module is holding, kept on this side so it can be put back. */
const session = {
  photo: null,     // { name, buffer } of the file being developed
  frames: [],      // [{ name, buffer }] gathered for a merge
  merged: null,    // { align, deghost } when the photograph is a finished merge
  stacked: null,   // { mode, align, files } when the photograph is a finished stack
  gathering: null, // the same, for a stack still being gathered
  lut: null,       // the loaded .cube's bytes
  profile: null,   // the loaded ICC profile's bytes (the printer's)
  models: {},      // network name -> its bytes, as each was first needed
};

import { stamp } from './stamp.js';
import { withExif } from './webp.js';
import { wasiImports } from './wasi.js';

// Imported rather than fetched from a fixed path so the bundler fingerprints
// them.
import wasmUrl from './darkroom.wasm?url';
import threadedUrl from './darkroom-threads.wasm?url';
import databaseUrl from './lensfun.json?url';
import camerasUrl from './lenses/cameras.json?url';

// The lens calibrations come in pieces (see tools/split_lensfun.py).
const LENS_FILES = import.meta.glob('./lenses/lens-*.json',
                                    { query: '?url', import: 'default', eager: true });

// The networks the developer runs (see core/darkroom/src/models.rs), fetched
// the first time something needs one. They share the culling page's files.
const MODEL_FILES = import.meta.glob('./critic/{face-detector,segmenter,denoiser}.bin',
                                     { query: '?url', import: 'default', eager: true });

async function ensureModel(name) {
  if (session.models[name]) return;
  const url = MODEL_FILES[`./critic/${name}.bin`];
  if (!url) throw new Error(`no network called ${name}`);
  const bytes = await fetchBytes(url);
  loadModel(name, bytes);
  session.models[name] = bytes;
}

function loadModel(name, bytes) {
  const rc = withString(name, (ip, il) =>
    withBytes(new Uint8Array(bytes), (p, n) => wasm.ar_model_load(ip, il, p, n)));
  if (rc !== 0) fail(readJson());
}

/** What this session has loaded, so a fresh module can be given it again. */
const lenses = {
  chunks: {},      // mount -> file name, from cameras.json
  loaded: [],      // the mounts' lens buffers, in the order they were added
  whole: null,     // the whole database, once a photograph has needed it
};

const decoder = new TextDecoder();
const TRANSFER = Symbol('transfer');
const encoder = new TextEncoder();

// With the page cross-origin isolated, memory can be shared, and the module
// built with threads spreads its work over up to this many of them (see
// core/darkroom's `ar_threads`). Otherwise the one without does it all here.
const THREADED = self.crossOriginIsolated === true && typeof SharedArrayBuffer === 'function';
const THREADS = Math.min(navigator.hardwareConcurrency || 4, 8);
// Pages to start the shared memory with: more than the module's own data
// needs, since an imported memory has to start at least that big.
const FIRST_PAGES = 256;
const LAST_PAGES = 65536;

/** The threads' workers, so a module started again can let the old ones go. */
let threads = [];

/** The module's bytes from `ptr`: copied out when the memory is shared, which
 *  decoding text and making blobs refuse. */
function bytesAt(ptr, len) {
  const view = new Uint8Array(memory.buffer, ptr, len);
  return THREADED ? view.slice() : view;
}

/** wasm calls back into here at every stage boundary. */
function hostProgress(fraction, ptr, len) {
  const code = decoder.decode(bytesAt(ptr, len));
  if (current !== null) postMessage({ type: 'progress', id: current, fraction, code });
}

/** The module asks for a thread: a worker on the same module and memory. */
function spawn(module, arg, started) {
  const tid = threads.length + 1;
  const worker = new Worker(new URL('./thread.js', import.meta.url), { type: 'module' });
  started.push(new Promise((resolve, reject) => {
    worker.onmessage = resolve;
    worker.onerror = (event) => reject(new Error(event.message || 'a pipeline thread failed'));
  }));
  worker.postMessage({ module, memory, tid, arg });
  threads.push(worker);
  return tid;
}

/** The module and its instance: with threads, on memory shared with them. */
async function start() {
  for (const worker of threads) worker.terminate();
  threads = [];
  if (!THREADED) return compile(wasmUrl, { env: { host_progress: hostProgress } });
  memory = new WebAssembly.Memory({ initial: FIRST_PAGES, maximum: LAST_PAGES, shared: true });
  const started = [];
  let module = null;
  const made = await compile(threadedUrl, {
    env: { memory, host_progress: hostProgress },
    wasi_snapshot_preview1: wasiImports(() => memory),
    wasi: { 'thread-spawn': (arg) => spawn(module, arg, started) },
  });
  module = made.module;
  made.instance.exports._initialize();
  // Every thread is asked for, and has started, before any work can wait on one.
  made.instance.exports.ar_threads(THREADS);
  await Promise.all(started);
  return made;
}

/** Streaming compilation needs the server to say `application/wasm`; not every
 *  host does, so fall back to compiling from the bytes rather than failing. */
async function compile(url, imports) {
  try {
    return await WebAssembly.instantiateStreaming(fetch(url), imports);
  } catch {
    const bytes = await (await fetch(url)).arrayBuffer();
    return WebAssembly.instantiate(bytes, imports);
  }
}

const fetchBytes = (url) => fetch(url).then((r) => {
  if (!r.ok) throw new Error(`${url}: ${r.status}`);
  return r.arrayBuffer();
});

async function init() {
  const [module, cameras] = await Promise.all([
    start(),
    fetchBytes(camerasUrl).catch(() => null),
  ]);
  wasm = module.instance.exports;
  memory = wasm.memory ?? memory;
  wasm.ar_version();
  const { version } = readJson();
  // The database as far as this session had got with it: a module started
  // again after a crash is given everything the one before had.
  if (lenses.whole) {
    withBytes(new Uint8Array(lenses.whole), (p, n) => wasm.ar_set_database(p, n));
  } else if (cameras) {
    lenses.chunks = JSON.parse(decoder.decode(cameras)).chunks ?? {};
    withBytes(new Uint8Array(cameras), (p, n) => wasm.ar_set_database(p, n));
    for (const bytes of lenses.loaded) {
      withBytes(new Uint8Array(bytes), (p, n) => wasm.ar_add_lenses(p, n));
    }
  }
  return { version, lenses: cameras || lenses.whole ? readJson().lenses ?? 0 : 0 };
}

/**
 * Load the lens calibrations a photograph is waiting for, and have the module
 * look its lens up again.
 */
async function ensureLenses(info) {
  const mount = info?.lens_mount_needed;
  if (!mount || lenses.whole) return info;
  try {
    const file = lenses.chunks[mount];
    const url = file && LENS_FILES[`./lenses/${file}.json`];
    if (url) {
      const bytes = await fetchBytes(url);
      lenses.loaded.push(bytes);
      withBytes(new Uint8Array(bytes), (p, n) => wasm.ar_add_lenses(p, n));
    } else {
      lenses.whole = await fetchBytes(databaseUrl);
      withBytes(new Uint8Array(lenses.whole), (p, n) => wasm.ar_set_database(p, n));
    }
    return { ...info, ...readJson() };
  } catch {
    return info;
  }
}

/** Copy bytes into wasm memory and return the pointer (freed by the caller). */
function copyIn(bytes) {
  const ptr = wasm.ar_alloc(bytes.length);
  new Uint8Array(memory.buffer, ptr, bytes.length).set(bytes);
  return ptr;
}

/** Hand a block of bytes to the module for the duration of one call. */
function withBytes(bytes, fn) {
  const ptr = copyIn(bytes);
  try {
    return fn(ptr, bytes.length);
  } finally {
    wasm.ar_free(ptr, bytes.length);
  }
}

function withString(text, fn) {
  return withBytes(encoder.encode(text), fn);
}

function readJson() {
  const ptr = wasm.ar_json_ptr();
  const len = wasm.ar_json_len();
  if (!len) return {};
  return JSON.parse(decoder.decode(bytesAt(ptr, len)));
}

function fail(info) {
  const error = new Error(info.error || 'the pipeline failed');
  error.reason = info.code;
  error.params = info.params;
  throw error;
}

// Pixels -> something an <img> can show
/** WebP at 0.92 is a good preview carrier: encoding a 1300px frame costs a few
 *  milliseconds and the blob is a fraction of a PNG's. */
async function toBlob(pixels, w, h, type = 'image/webp', quality = 0.92) {
  const canvas = new OffscreenCanvas(w, h);
  const ctx = canvas.getContext('2d');
  const view = new Uint8ClampedArray(pixels.buffer, pixels.byteOffset, pixels.length);
  ctx.putImageData(new ImageData(view, w, h), 0, 0);
  return canvas.convertToBlob({ type, quality });
}

function primary() {
  const w = wasm.ar_width();
  const h = wasm.ar_height();
  const ptr = wasm.ar_pixels_ptr();
  const len = wasm.ar_pixels_len();
  // Copy out: the next call into wasm may grow (and therefore move) memory.
  return { w, h, pixels: new Uint8Array(memory.buffer, ptr, len).slice() };
}

function secondary() {
  const w = wasm.ar_width_b();
  const h = wasm.ar_height_b();
  const ptr = wasm.ar_pixels_b_ptr();
  const len = wasm.ar_pixels_b_len();
  return { w, h, pixels: new Uint8Array(memory.buffer, ptr, len).slice() };
}

/** In the module's own memory, unless it is shared: to be copied before the
 *  next call into it. */
function encodedBytes() {
  return bytesAt(wasm.ar_bytes_ptr(), wasm.ar_bytes_len());
}

// Operations
/** The open call for a photograph: with deep noise reduction on its mosaic,
 *  or without. */
const opener = (deep) => (deep ? wasm.ar_open_denoised : wasm.ar_open);

/** The call that adds a frame to a merge, likewise. */
const adder = (deep) => (deep ? wasm.ar_merge_add_denoised : wasm.ar_merge_add);

async function open({ name, buffer, deep = false }) {
  if (deep) await ensureModel('denoiser');
  wasm.ar_close();
  const bytes = new Uint8Array(buffer);
  const ptr = copyIn(bytes);
  const rc = withString(name, (np, nl) => opener(deep)(np, nl, ptr, bytes.length));
  wasm.ar_free(ptr, bytes.length);
  const info = readJson();
  if (rc !== 0) {
    // The previous photograph was closed to make room. Put it back before
    // saying no, or the page goes on showing a picture the module has lost.
    await restorePhoto();
    fail(info);
  }
  session.photo = { name, buffer, deep };
  session.merged = null;
  session.stacked = null;
  return ensureLenses(info);
}

/** Reopen whatever was being developed, quietly. */
async function restorePhoto() {
  if (session.merged) {
    await replayMerge();
  } else if (session.stacked) {
    await replayStack(session.stacked);
  } else if (session.photo) {
    const bytes = new Uint8Array(session.photo.buffer);
    session.photo.matched = false;
    withBytes(bytes, (p, n) =>
      withString(session.photo.name, (np, nl) => opener(session.photo.deep)(np, nl, p, n)));
  }
}

async function replayMerge() {
  wasm.ar_merge_reset();
  for (const frame of session.frames) {
    withBytes(new Uint8Array(frame.buffer), (p, n) =>
      withString(frame.name, (np, nl) => adder(frame.deep)(np, nl, p, n)));
  }
  if (session.merged) {
    wasm.ar_merge_finish(session.merged.align ? 1 : 0, session.merged.deghost ?? -1);
  }
}

/** A stack is put back from its files, which are only references to what is
 *  on disk, so keeping them costs nothing. */
async function replayStack({ mode, align, files }) {
  stackBegin({ mode, align });
  for (const file of files) await stackAdd({ file });
  await stackFinish();
}

/** A fresh module with the session put back into it. */
async function recover() {
  const saved = { ...session, frames: [...session.frames] };
  ready = init();
  await ready;
  try {
    if (saved.lut) withBytes(new Uint8Array(saved.lut), (p, n) => wasm.ar_lut_load(p, n));
    if (saved.profile) {
      withBytes(new Uint8Array(saved.profile), (p, n) => wasm.ar_profile_load(p, n));
    }
    for (const [name, bytes] of Object.entries(saved.models)) loadModel(name, bytes);
    if (saved.frames.length || saved.merged) await replayMerge();
    if (!saved.merged) await restorePhoto();
  } catch {
    // What had been open is itself what traps. Nothing can be put back, so
    // start from nothing rather than trap on every request from here on.
    ready = init();
    await ready;
    Object.assign(session, { photo: null, frames: [], merged: null, stacked: null,
                             gathering: null, lut: null, profile: null,
                             models: {} });
  }
}

function settingsPointer(settings, fn) {
  return withString(JSON.stringify(settings ?? {}), fn);
}

/** `proof` is an intent ('perceptual', 'relative') to show the picture through
 *  the printer's profile with, or '' for the picture as it is. */
async function render({ settings, size, uncropped, live, proof = '' }) {
  const rc = settingsPointer(settings, (sp, sl) => withString(proof, (pp, pl) =>
    wasm.ar_render(sp, sl, size ?? 1300, uncropped ? 0 : 1, pp, pl)));
  const info = readJson();
  if (rc !== 0) fail(info);
  const { w, h, pixels } = primary();
  // While a control is dragged, a frame is on screen for a moment only, and
  // JPEG encodes several times faster than WebP.
  const blob = await (live ? toBlob(pixels, w, h, 'image/jpeg', 0.85) : toBlob(pixels, w, h));
  return {
    image: blob,
    width: w,
    height: h,
    toggles: info.toggles ?? [],
    report: info.report ?? {},
    cover_crop: info.crop ?? null,
  };
}

/** The picture for an HDR screen: a JPEG with a gain map, which the module
 *  encodes, since a canvas would lose everything past white. */
async function renderHdr({ settings, size }) {
  const rc = settingsPointer(settings, (sp, sl) => wasm.ar_render_hdr(sp, sl, size ?? 1300));
  const info = readJson();
  if (rc !== 0) fail(info);
  return {
    image: new Blob([encodedBytes()], { type: info.mime }),
    toggles: info.toggles ?? [],
    report: info.report ?? {},
  };
}

/** A piece of the picture at full size, for the 100 % view. */
async function region({ settings, centre, width, height, proof = '' }) {
  const rc = settingsPointer(settings, (sp, sl) =>
    withString(proof, (pp, pl) =>
      wasm.ar_render_region(sp, sl, centre[0], centre[1], width, height, pp, pl)));
  const info = readJson();
  if (rc !== 0) fail(info);
  const { w, h, pixels } = primary();
  const bitmap = await createImageBitmap(new ImageData(new Uint8ClampedArray(pixels.buffer), w, h));
  return { ...info, bitmap, [TRANSFER]: [bitmap] };
}

/** The same for an HDR screen: a JPEG with a gain map. */
async function regionHdr({ settings, centre, width, height }) {
  const rc = settingsPointer(settings, (sp, sl) =>
    wasm.ar_render_region_hdr(sp, sl, centre[0], centre[1], width, height));
  const info = readJson();
  if (rc !== 0) fail(info);
  return { ...info, image: new Blob([encodedBytes()], { type: 'image/jpeg' }) };
}

/** The 100 % view has closed; the module lets go of the full-size frame. */
function releaseRegion() {
  wasm.ar_release_region();
  return {};
}

/** A filmstrip thumbnail from the file's embedded preview. The photograph
 *  being developed stays open; nothing in the session changes. */
async function thumbnail({ buffer, size }) {
  const bytes = new Uint8Array(buffer);
  const rc = withBytes(bytes, (p, n) => wasm.ar_thumbnail(p, n, size ?? 240));
  const info = readJson();
  if (rc !== 0) fail(info);
  const { w, h, pixels } = primary();
  return { image: await toBlob(pixels, w, h, 'image/jpeg', 0.85), width: w, height: h };
}

/** A raw's embedded preview, as RGBA pixels, and when it was taken. Left
 *  uncompressed, so whatever measures it sees the camera's own pixels. Like
 *  the thumbnail, it leaves the photograph being developed alone. */
function preview({ buffer, size }) {
  const rc = withBytes(new Uint8Array(buffer), (p, n) => wasm.ar_preview(p, n, size));
  const info = readJson();
  if (rc !== 0) fail(info);
  const { w, h, pixels } = primary();
  return { pixels: pixels.buffer, width: w, height: h, captured_s: info.captured_s ?? 0,
           [TRANSFER]: [pixels.buffer] };
}

/** When any file the EXIF reader knows says it was taken. */
function captured({ buffer }) {
  withBytes(new Uint8Array(buffer), (p, n) => wasm.ar_captured(p, n));
  return readJson();
}

async function compare({ settings, size, proof = '' }) {
  // Once a photograph, and not on opening it: the camera's picture is slow to read.
  if (session.photo && !session.photo.matched) {
    withBytes(new Uint8Array(session.photo.buffer), (p, n) => wasm.ar_match_camera(p, n));
    session.photo.matched = true;
  }
  const rc = settingsPointer(settings, (sp, sl) => withString(proof, (pp, pl) =>
    wasm.ar_compare(sp, sl, size ?? 1300, pp, pl)));
  const info = readJson();
  if (rc !== 0) fail(info);
  const after = primary();
  const before = secondary();
  const [afterBlob, beforeBlob] = await Promise.all([
    toBlob(after.pixels, after.w, after.h),
    toBlob(before.pixels, before.w, before.h),
  ]);
  return {
    after: afterBlob,
    before: beforeBlob,
    toggles: info.toggles ?? [],
    report: info.report ?? {},
  };
}

/** Wheels that bring the open photograph toward a reference's colour. */
function match({ settings, pixels, width, height }) {
  const rc = settingsPointer(settings, (sp, sl) =>
    withBytes(new Uint8Array(pixels), (p) => wasm.ar_match(sp, sl, p, width, height)));
  const info = readJson();
  if (rc !== 0) fail(info);
  return info.wheels;
}

/** The segmenter, before any settings with a filter that follows the subject
 *  are developed. Without it that filter does nothing, rather than failing. */
async function ensureMasks(settings) {
  if (!settings?.filters?.some((f) => f.kind === 'subject')) return;
  await ensureModel('segmenter').catch(() => {});
}

/** A sky or subject mask as the filters see it: grey RGBA over the framed picture. */
async function mask({ settings, kind }) {
  if (kind === 'subject') await ensureModel('segmenter');
  const rc = settingsPointer(settings, (sp, sl) =>
    withString(kind, (kp, kl) => wasm.ar_mask(sp, sl, kp, kl)));
  const info = readJson();
  if (rc !== 0) fail(info);
  const { w, h, pixels } = primary();
  return { width: w, height: h, pixels: pixels.buffer, [TRANSFER]: [pixels.buffer] };
}

/** What skin looks like on the open photograph's faces. */
async function skin({ settings }) {
  await ensureModel('face-detector');
  const rc = settingsPointer(settings, (sp, sl) => wasm.ar_skin(sp, sl));
  const info = readJson();
  if (rc !== 0) fail(info);
  return info;
}

/** Every named grade, with the control points that define it. */
async function looks() {
  if (wasm.ar_looks() !== 0) fail(readJson());
  return readJson();
}

/** The four curves a settings object comes to, baked, for drawing. */
async function curves({ settings }) {
  const rc = settingsPointer(settings, (sp, sl) => wasm.ar_curves(sp, sl));
  const info = readJson();
  if (rc !== 0) fail(info);
  return info;
}

/** Read a file into the module with `load`, and keep it in the session under
 *  `key` so that a fresh module can be given it again. */
function loadInto(buffer, load, key) {
  const rc = withBytes(new Uint8Array(buffer), load);
  const info = readJson();
  if (rc !== 0) fail(info);
  session[key] = buffer;
  return info;
}

/** Read a `.cube` file into the module, where it stays. */
const lutLoad = ({ buffer }) => loadInto(buffer, (p, n) => wasm.ar_lut_load(p, n), 'lut');

function lutClear() {
  session.lut = null;
  wasm.ar_lut_clear();
  return readJson();
}

/** The printer's profile, read into the module, where it stays. */
const profileLoad = ({ buffer }) =>
  loadInto(buffer, (p, n) => wasm.ar_profile_load(p, n), 'profile');

/** Back to the built-in profile. */
function profileClear() {
  session.profile = null;
  wasm.ar_profile_clear();
  return readJson();
}

/** What the printer's profile is. */
function profile() {
  wasm.ar_profile();
  return readJson();
}

/** `space` is 'srgb', 'p3', 'hdr', or 'cmyk:' and an intent, as `exportSpace` gives it. */
async function exportImage({ settings, format, quality, max_size, original_name,
                             space = 'srgb' }) {
  // There is no clock in the wasm, so the host passes the time in.
  const now = stamp();
  const stem = (original_name || 'photo').replace(/\.[^.]+$/, '');
  const rc = settingsPointer(settings, (sp, sl) =>
    withString(format, (fp, fl) =>
      withString(now, (np, nl) =>
        withString(space, (cp, cl) =>
          wasm.ar_export(sp, sl, fp, fl, quality ?? 92,
                         max_size ? Number(max_size) : 0, np, nl, cp, cl)))));
  const info = readJson();
  if (rc !== 0) fail(info);
  let blob;
  if (info.canvas) {
    // WebP has no pure-Rust encoder worth carrying, so the browser's own
    // encoder finishes the job, and then the metadata is spliced back in,
    // because the canvas throws all of it away.
    const { w, h, pixels } = primary();
    blob = await toBlob(pixels, w, h, 'image/webp', (quality ?? 92) / 100);
    // An engine without a WebP encoder hands back a PNG instead, which must
    // not be saved under a .webp name.
    if (blob.type !== 'image/webp') throw new Error('this browser cannot encode WebP');
    if (info.exif) {
      blob = await withExif(blob, encodedBytes().slice(), w, h);
    }
  } else {
    blob = new Blob([encodedBytes()], { type: info.mime });
  }
  // When the photograph was taken travels with it, for a zip entry's dates.
  return { blob, filename: `${stem}.${info.ext ?? 'webp'}`, captured: info.captured ?? null };
}

async function mergeAdd({ name, buffer, deep = false }) {
  if (deep) await ensureModel('denoiser');
  const bytes = new Uint8Array(buffer);
  const ptr = copyIn(bytes);
  const rc = withString(name, (np, nl) => adder(deep)(np, nl, ptr, bytes.length));
  wasm.ar_free(ptr, bytes.length);
  const info = readJson();
  if (rc !== 0) fail(info);
  session.frames.push({ name, buffer, deep });
  return info;
}

/** What is odd about the bracket so far, from the metadata alone. */
function mergeCheck() {
  wasm.ar_merge_check();
  return readJson();
}

function mergeRemove({ index }) {
  session.frames.splice(index, 1);
  wasm.ar_merge_remove(index);
  return {};
}

function mergeReset() {
  session.frames = [];
  wasm.ar_merge_reset();
  return {};
}

/** Merge the bracket; the result becomes the frame the wizard develops. */
async function mergeFinish({ align, deghost }) {
  // A negative amount asks the merge to measure one, which is the default.
  const rc = wasm.ar_merge_finish(align ? 1 : 0, deghost ?? -1);
  const info = readJson();
  if (rc !== 0) fail(info);
  session.merged = { align, deghost };
  session.stacked = null;
  session.photo = null;
  return ensureLenses(info);
}

/** The merge being developed, as a DNG. */
function mergeDng() {
  const rc = withString(stamp(), (np, nl) => wasm.ar_merge_dng(np, nl));
  if (rc !== 0) fail(readJson());
  return { blob: new Blob([encodedBytes()], { type: 'image/x-adobe-dng' }) };
}

/** How a file says it was taken, from its first bytes, for a list of frames. */
function exposure({ buffer }) {
  withBytes(new Uint8Array(buffer), (p, n) => wasm.ar_exposure(p, n));
  return readJson();
}

/** A stack is gathered frame by frame, each read here from its file and let go
 *  once folded in, so the page never holds the frames' bytes. */
function stackBegin({ mode, align }) {
  const rc = withString(mode, (mp, ml) => wasm.ar_stack_begin(mp, ml, align ? 1 : 0));
  if (rc !== 0) fail(readJson());
  session.gathering = { mode, align, files: [] };
  return {};
}

async function stackAdd({ file }) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  // A panorama's frames have their lens corrected before they are stitched.
  if (session.gathering?.mode === 'pano') {
    withBytes(bytes, (p, n) => wasm.ar_lens_needed(p, n));
    await ensureLenses(readJson());
  }
  const rc = withBytes(bytes, (p, n) =>
    withString(file.name, (np, nl) => wasm.ar_stack_add(np, nl, p, n)));
  const info = readJson();
  if (rc !== 0) fail(info);
  session.gathering?.files.push(file);
  return info;
}

function stackReset() {
  session.gathering = null;
  wasm.ar_stack_reset();
  return {};
}

/** Stack what was gathered; the result becomes the frame the wizard develops. */
async function stackFinish() {
  const rc = wasm.ar_stack_finish();
  const info = readJson();
  if (rc !== 0) fail(info);
  session.stacked = session.gathering;
  session.gathering = null;
  session.merged = null;
  session.photo = null;
  return ensureLenses(info);
}

const HANDLERS = { open, render, renderHdr, region, regionHdr, releaseRegion, thumbnail, preview, captured,
                   compare, looks, curves, match, skin, mask,
                   lutLoad, lutClear, profile, profileLoad, profileClear,
                   export: exportImage,
                   mergeAdd, mergeRemove, mergeReset, mergeFinish, mergeCheck, mergeDng,
                   exposure, stackBegin, stackAdd, stackReset, stackFinish };

async function handle({ type, id, ...rest }) {
  try {
    ready = ready || init();
    const info = await ready;
    if (type === 'init') {
      postMessage({ type: 'result', id, ok: true, data: info });
      return;
    }
    const handler = HANDLERS[type];
    if (!handler) throw new Error(`unknown request: ${type}`);
    current = id;
    await ensureMasks(rest.settings);
    const data = await handler(rest);
    // A handler that returns something large marks what may be moved rather
    // than copied to the page.
    const transfer = data?.[TRANSFER] ?? [];
    if (data) delete data[TRANSFER];
    postMessage({ type: 'result', id, ok: true, data }, transfer);
  } catch (error) {
    if (error instanceof WebAssembly.RuntimeError) {
      // The module panicked and is unusable from here on; see `session`.
      await recover().catch(() => { ready = null; });
      const file = rest.name ?? session.photo?.name ?? '';
      error.reason = ['open', 'mergeAdd', 'stackAdd'].includes(type) ? 'undecodable' : 'crashed';
      error.params = { file: rest.file?.name ?? file };
    }
    postMessage({
      type: 'result', id, ok: false,
      error: { message: error.message, reason: error.reason, params: error.params },
    });
  } finally {
    current = null;
  }
}

// Requests are queued rather than run as they arrive.
onmessage = (event) => {
  queue = queue.then(() => handle(event.data));
};
