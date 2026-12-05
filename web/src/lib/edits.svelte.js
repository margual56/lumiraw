/**
 * The roll's edits in a file of their own: every photograph's settings and
 * whether it is marked for export, to keep beside the raws. Where the browser
 * can write to a file it was given (Chromium), the file is rewritten after
 * every change, so a crash loses nothing; elsewhere it is downloaded.
 */

import { app, usable } from './state.svelte.js';
import { fileKey, recall, remember } from './memory.js';
import { saveFile } from './format.js';

export const SUFFIX = '.lumiraw.json';
const KIND = 'lumiraw-edits';
const VERSION = 1;
const SETTLE_MS = 1500;

export const isEditsFile = (file) => file.name.toLowerCase().endsWith(SUFFIX);

/** The file being kept up to date, by name, or '' when there is none; and
 *  what loading one last found. */
export const edits = $state({ name: '', error: '', note: '' });

let handle = null;
let timer = null;
let writing = Promise.resolve();

/** Everything there is to keep about the roll, as it stands. */
function snapshot() {
  return {
    kind: KIND,
    version: VERSION,
    photos: app.roll.map((item, i) => ({
      name: item.name,
      size: item.file.size,
      keep: item.keep,
      settings: i === app.rollAt && app.id
        ? $state.snapshot(app.settings)
        : (item.settings ?? recall(fileKey(item.file))),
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
}

/** Something about the roll changed: write it out once it settles. */
export function editsChanged() {
  if (!handle) return;
  clearTimeout(timer);
  timer = setTimeout(write, SETTLE_MS);
}

/** A new roll is not the one the file describes. */
export function dropEditsFile() {
  clearTimeout(timer);
  handle = null;
  edits.name = '';
  edits.error = '';
  edits.note = '';
}

/** The photographs an edits file describes, or an error for one that is not. */
export async function readEdits(file) {
  const data = JSON.parse(await file.text());
  if (data?.kind !== KIND || !Array.isArray(data.photos)) throw new Error('not an edits file');
  return data.photos.filter((p) => typeof p?.name === 'string');
}

/** For each file, what the edits say about it: by name and size, or by name
 *  alone when only one photograph has that name. */
function match(files, photos) {
  return files.map((file) => {
    const same = photos.filter((p) => p.name === file.name);
    return same.find((p) => p.size === file.size) ?? (same.length === 1 ? same[0] : null);
  });
}

/** Keep the settings in this browser's memory, where opening a file looks for
 *  them. Done before a roll opens, so its first photograph opens edited. */
export function rememberEdits(files, photos) {
  match(files, photos).forEach((photo, i) => {
    if (photo?.settings) remember(fileKey(files[i]), photo.settings);
  });
}

/**
 * Put the edits onto the open roll. Returns how many photographs matched, and
 * the settings for the one open now, if the file has any.
 */
export function applyEdits(photos) {
  const found = match(app.roll.map((item) => item.file), photos);
  let current = null;
  found.forEach((photo, i) => {
    if (!photo) return;
    const item = app.roll[i];
    if (typeof photo.keep === 'boolean') item.keep = photo.keep;
    if (!photo.settings) return;
    remember(fileKey(item.file), photo.settings);
    if (i === app.rollAt) current = usable(photo.settings);
    else item.settings = usable(photo.settings);
  });
  return { count: found.filter(Boolean).length, current };
}
