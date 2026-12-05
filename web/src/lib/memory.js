/** Edits remembered between visits. */
import { readStored } from './stored.js';

const STORE = 'lumiraw.edits';
const LIMIT = 300;

export const fileKey = (file) => (file ? `${file.name}|${file.size}|${file.lastModified}` : null);

const load = () => readStored(STORE);

function save(all) {
  try {
    localStorage.setItem(STORE, JSON.stringify(all));
  } catch {
    // Full or refused: the edit still holds for this visit.
  }
}

/** The settings last left on this file, or null. */
export function recall(key) {
  return (key && load()[key]?.settings) || null;
}

/** Every file's remembered settings at once, by key: one read for many files. */
export function recallAll() {
  return Object.fromEntries(Object.entries(load()).map(([k, v]) => [k, v.settings]));
}

export function remember(key, settings) {
  rememberMany([[key, settings]]);
}

/** Several files' settings, as [key, settings] pairs, in one write. */
export function rememberMany(entries) {
  const all = load();
  const at = Date.now();
  for (const [key, settings] of entries) if (key) all[key] = { settings, at };
  const keys = Object.keys(all);
  if (keys.length > LIMIT) {
    keys.sort((a, b) => all[a].at - all[b].at)
      .slice(0, keys.length - LIMIT)
      .forEach((k) => delete all[k]);
  }
  save(all);
}

export function forget(key) {
  if (!key) return;
  const all = load();
  delete all[key];
  save(all);
}
