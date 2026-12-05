/**
 * The roll's edits in a file of their own: every photograph's settings and
 * whether it is marked for export, to keep beside the raws. Where the browser
 * can write to a file it was given (Chromium), the file is rewritten after
 * every change, so a crash loses nothing; elsewhere it is downloaded.
 */

import { app, settingsKey, usable } from './state.svelte.js';
import { fileKey, recallAll, rememberMany } from './memory.js';
import { saveFile } from './format.js';

export const SUFFIX = '.lumiraw.json';
const KIND = 'lumiraw-edits';
const VERSION = 1;
const SETTLE_MS = 1500;

export const isEditsFile = (file) => file.name.toLowerCase().endsWith(SUFFIX);

/** The file being kept up to date, by name, or '' when there is none. */
export const edits = $state({ name: '', error: '' });

let handle = null;
let timer = null;
let unwatch = null;
let writing = Promise.resolve();

/** Everything there is to keep about the roll, as it stands. */
function snapshot() {
  const remembered = recallAll();
  return {
    kind: KIND,
    version: VERSION,
    photos: app.roll.map((item, i) => ({
      name: item.name,
      size: item.file.size,
      keep: item.keep,
      settings: i === app.rollAt && app.id
        ? $state.snapshot(app.settings)
        : (item.settings ?? remembered[fileKey(item.file)] ?? null),
    })),
  };
}

const text = () => JSON.stringify(snapshot(), null, 1);

function suggestedName() {
  const first = app.roll[0]?.name ?? 'roll';
  return first.replace(/\.[^.]+$/, '') + SUFFIX;
}

function write() {
  if (!handle) return writing;
  const target = handle;
  const body = text();
  writing = writing.then(async () => {
    const out = await target.createWritable();
    await out.write(body);
    await out.close();
    edits.error = '';
  }).catch((err) => {
    edits.error = err?.message ?? String(err);
  });
  return writing;
}

/** Save the roll's edits: to a file kept up to date from now on, or as a download. */
export async function saveEdits() {
  if (!('showSaveFilePicker' in window)) {
    saveFile(new Blob([text()], { type: 'application/json' }), suggestedName());
    return;
  }
  try {
    handle = await window.showSaveFilePicker({
      suggestedName: suggestedName(),
      types: [{ description: 'LumiRaw', accept: { 'application/json': [SUFFIX] } }],
    });
  } catch {
    return;   // the picker was closed
  }
  edits.name = handle.name;
  await write();
  // From now on, any change to what the file holds (the settings, the marks,
  // or which photograph is open) writes it again once things settle.
  unwatch ??= $effect.root(() => {
    $effect(() => {
      settingsKey();
      for (const item of app.roll) void item.keep;
      clearTimeout(timer);
      timer = setTimeout(write, SETTLE_MS);
    });
  });
}

/** A new roll is not the one the file describes. */
export function dropEditsFile() {
  clearTimeout(timer);
  unwatch?.();
  unwatch = null;
  handle = null;
  edits.name = '';
  edits.error = '';
}

/** The photographs an edits file describes, or null for a file that is not one. */
export async function readEdits(file) {
  try {
    const data = JSON.parse(await file.text());
    if (data?.kind !== KIND || !Array.isArray(data.photos)) return null;
    return data.photos.filter((p) => typeof p?.name === 'string');
  } catch {
    return null;
  }
}

/** For each file, what the edits say about it: by name and size, or by name
 *  alone when only one photograph has that name. */
function match(files, photos) {
  return files.map((file) => {
    const same = photos.filter((p) => p.name === file.name);
    return same.find((p) => p.size === file.size) ?? (same.length === 1 ? same[0] : null);
  });
}

/**
 * Keep the edits' settings in this browser's memory, where opening a file
 * looks for them, but for the file at `skip`, whose settings the caller puts
 * on the page itself. Returns what was found for each file.
 */
export function rememberEdits(files, photos, skip = -1) {
  const found = match(files, photos);
  rememberMany(found.flatMap((photo, i) =>
    (photo?.settings && i !== skip ? [[fileKey(files[i]), photo.settings]] : [])));
  return found;
}

/** The marks the edits kept, onto the open roll. */
export function applyMarks(found) {
  found.forEach((photo, i) => {
    if (typeof photo?.keep === 'boolean') app.roll[i].keep = photo.keep;
  });
}

/**
 * Put the edits onto the open roll. Returns how many photographs matched, and
 * the settings for the one open now, if the file has any.
 */
export function applyEdits(photos) {
  const found = rememberEdits(app.roll.map((item) => item.file), photos, app.rollAt);
  applyMarks(found);
  found.forEach((photo, i) => {
    if (photo?.settings && i !== app.rollAt) app.roll[i].settings = usable(photo.settings);
  });
  const own = found[app.rollAt]?.settings;
  return { count: found.filter(Boolean).length, current: own ? usable(own) : null };
}
