/** Several photographs at once: the roll, the filmstrip and the batch export. */

import * as api from './api.js';
import { app, resetForNewPhoto, settingsFor, usable, FRAME, UPLOAD, DOWNLOAD } from './state.svelte.js';
import { fileKey, recall } from './memory.js';
import { rememberedLens } from './lenschoice.js';
import { t } from './i18n.svelte.js';
import { errorText, isRaw } from './format.js';
import { zip } from './zip.js';
import { stamp } from './wasm/stamp.js';
import { NAME } from './brand.js';
import { isEditsFile, readEdits, rememberEdits, applyEdits, applyMarks, dropEditsFile } from './edits.svelte.js';

let keys = 0;

/** One file opening at a time. */
let opening = false;

/** Everything raw in a drop, folders included, in name order. */
export async function filesFromDrop(dataTransfer) {
  const entries = [...(dataTransfer.items ?? [])]
    .map((item) => item.webkitGetAsEntry?.())
    .filter(Boolean);
  if (!entries.length) return [...dataTransfer.files];
  const out = [];
  const walk = async (entry) => {
    if (entry.isFile) {
      out.push(await new Promise((resolve, reject) => entry.file(resolve, reject)));
    } else if (entry.isDirectory) {
      const reader = entry.createReader();
      for (;;) {
        const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
        if (!batch.length) break;
        for (const child of batch) await walk(child);
      }
    }
  };
  for (const entry of entries) await walk(entry);
  return out;
}

/** Start a roll from whatever was dropped or chosen, and open its first frame.
 *  An edits file dropped along with the raws puts back what it kept. */
export async function pickMany(files) {
  const raws = [...files].filter((f) => isRaw(f.name))
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true }));
  const editsFile = [...files].find(isEditsFile);
  if (!raws.length) {
    if (editsFile) app.message = t('edits.alone');
    // A single non-raw goes through anyway, so the decoder can say what it is.
    else if (files.length === 1) return openFile(files[0], { roll: [files[0]] });
    else app.message = t('roll.none');
    return;
  }
  const photos = editsFile && await readEditsOrSay(editsFile);
  // Into this browser's memory before the roll opens, so its first photograph
  // opens edited, as any remembered file does.
  const found = photos ? rememberEdits(raws, photos) : null;
  const skipped = files.length - raws.length - (editsFile ? 1 : 0);
  const said = app.message;
  await openFile(raws[0], { roll: raws });
  if (!app.id) return;
  if (found) {
    applyMarks(found);
    app.message = t('edits.loaded', { count: found.filter(Boolean).length, total: raws.length });
  } else if (editsFile) {
    app.message = said;
  }
  if (skipped > 0) app.message = t('roll.skipped', { count: skipped });
}

/** An edits file's photographs, or null, having said why. */
async function readEditsOrSay(file) {
  const photos = await readEdits(file);
  if (!photos) app.message = t('edits.unreadable', { name: file.name, app: NAME });
  return photos;
}

/** Put the edits an edits file kept onto the open roll. */
export async function loadEdits(file) {
  const photos = await readEditsOrSay(file);
  if (!photos) return;
  const { count, current } = applyEdits(photos);
  if (current) {
    // One step in the history, so it can be undone like any other.
    const deep = !!current.deep_denoise;
    app.settings = { ...current, deep_denoise: !!app.settings.deep_denoise };
    if (deep !== !!app.settings.deep_denoise) await setDeepDenoise(deep);
  }
  app.message = t('edits.loaded', { count, total: app.roll.length });
}

function newRoll(files) {
  dropEditsFile();
  for (const item of app.roll) if (item.thumb) URL.revokeObjectURL(item.thumb);
  app.roll = files.map((file) => ({
    key: ++keys, name: file.name, file, thumb: '', keep: true, settings: null, failed: false,
  }));
  app.rollAt = -1;
  thumbnails();
}

/** Open one file. */
export async function openFile(file, { roll = null, index = 0 } = {}) {
  if (opening) return;
  opening = true;
  app.busy = true;
  app.busyKey = 'busy.decode';
  app.busyParams = {};
  app.message = t('upload.decoding', { file: file.name });
  // Keep what the one being left was set to before anything can replace it.
  const leaving = app.rollAt;
  const kept = leaving >= 0 && app.id ? $state.snapshot(app.settings) : null;
  try {
    let info = await api.upload(file);
    if (roll) {
      newRoll(roll);
    } else if (leaving >= 0 && app.roll[leaving]) {
      app.roll[leaving].settings = kept;
    }
    // What this photograph was left at: this visit, from the roll, or an
    // earlier one, from this browser's memory of the file.
    const own = roll ? null : app.roll[index]?.settings;
    const saved = own ? null : usable(recall(fileKey(file)));
    const wasOpen = !!app.id;
    resetForNewPhoto();
    if (own) app.settings = $state.snapshot(own);
    else if (saved) app.settings = saved;
    app.fileKey = fileKey(file);
    app.restored = !!saved;
    // Remembered with deep noise reduction on: open it again that way.
    if (app.settings.deep_denoise) {
      app.busyKey = 'busy.denoise';
      info = { ...info, ...(await api.upload(file, { deep: true })), id: info.id };
    }
    // A lens chosen for this camera and lens before, unless this file
    // remembers a choice of its own.
    if (!own && !saved) app.settings.lens = rememberedLens(info);
    app.id = info.id;
    app.info = info;
    app.rollAt = roll ? 0 : index;
    app.message = '';
    // From the drop zone into the wizard; from the filmstrip, stay on the
    // step you were on, which is what comparing frames needs.
    if (!wasOpen || app.step === UPLOAD) app.step = app.straight ? DOWNLOAD : FRAME;
  } catch (err) {
    app.message = errorText(err);
    if (!roll && app.roll[index]) app.roll[index].failed = true;
  } finally {
    opening = false;
    app.busy = false;
    app.busyKey = '';
    app.progress = null;
  }
}

/**
 * Open the photograph being developed again, with deep noise reduction or
 * without, keeping everything else about it. The previews are dropped, since
 * every one of them came from the frame as it was.
 */
export async function setDeepDenoise(on) {
  const file = app.roll[app.rollAt]?.file;
  if (!file || opening) return;
  opening = true;
  app.busy = true;
  app.busyKey = on ? 'busy.denoise' : 'busy.decode';
  app.busyParams = {};
  try {
    const info = await api.upload(file, { deep: on });
    app.info = { ...info, id: app.id, original_name: app.info?.original_name ?? info.original_name };
    app.settings.deep_denoise = on;
    app.preview = { key: null, image: '' };
    app.frame = { key: null, image: '', angle: 0 };
    app.wipe = { key: null, before: '', after: '' };
    app.ungraded = { key: null, image: '' };
    app.output = { key: null, image: '' };
  } catch (err) {
    app.message = errorText(err);
  } finally {
    opening = false;
    app.busy = false;
    app.busyKey = '';
    app.progress = null;
  }
}

export function openAt(index) {
  const item = app.roll[index];
  if (!item || index === app.rollAt) return;
  return openFile(item.file, { index });
}

/** The photograph marked for export before (-1) or after (1) the open one, or -1. */
export function markedFrom(direction) {
  for (let i = app.rollAt + direction; i >= 0 && i < app.roll.length; i += direction) {
    if (app.roll[i].keep) return i;
  }
  return -1;
}

/** Thumbnails, one after another, behind whatever else the worker is doing.
 *  A roll replaced halfway through stops this one. */
async function thumbnails() {
  const roll = app.roll;
  for (const item of roll) {
    if (app.roll !== roll) return;
    if (item.thumb) continue;
    try {
      item.thumb = await api.thumbnail(item.file);
    } catch {
      // No embedded preview: the strip shows the name instead.
      item.thumb = '';
    }
  }
}

/** Export every photograph marked to keep, into one zip. */
export async function exportRoll({ format, quality, max_size, space, intent, onstatus }) {
  const chosen = app.roll.map((item, i) => ({ item, i })).filter(({ item }) => item.keep);
  const settings = chosen.map(({ i }) => settingsFor(i));
  const now = stamp();
  const files = [];
  const failed = [];
  const current = app.rollAt;
  try {
    for (const [n, { item }] of chosen.entries()) {
      onstatus?.(t('roll.exporting', { n: n + 1, total: chosen.length, name: item.name }), n / chosen.length);
      try {
        await api.upload(item.file, { deep: settings[n].deep_denoise });
        const out = await api.exportOnce({
          settings: settings[n], format, quality, max_size, space, intent,
          original_name: item.name,
        }, (fraction) => onstatus?.(
          t('roll.exporting', { n: n + 1, total: chosen.length, name: item.name }),
          (n + fraction) / chosen.length));
        files.push({ name: out.filename, blob: out.blob, captured: out.captured });
      } catch (err) {
        failed.push(`${item.name}: ${errorText(err)}`);
      }
    }
  } finally {
    // Put back the photograph that was being developed. The page's own id is
    // kept: its previews and history still describe this same file.
    const item = app.roll[current];
    if (item) await api.upload(item.file, { deep: app.settings.deep_denoise }).catch(() => {});
  }
  if (!files.length) throw new Error(failed.join('\n') || t('roll.nothing'));
  // Two exports of one stem (a raw and its DNG, say) must not overwrite
  // each other inside the zip.
  const seen = new Map();
  for (const f of files) {
    const count = seen.get(f.name) ?? 0;
    seen.set(f.name, count + 1);
    if (count) f.name = f.name.replace(/(\.[^.]+)$/, `_${count + 1}$1`);
  }
  const blob = await zip(files, now);
  return { blob, count: files.length, failed };
}
