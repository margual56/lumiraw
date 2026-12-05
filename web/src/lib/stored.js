/** What was kept under `key` in this browser, or an empty object if nothing can be read. */
export function readStored(key) {
  try {
    return JSON.parse(localStorage.getItem(key)) ?? {};
  } catch {
    return {};
  }
}

/** Keep `value` under `key` in this browser, if it will take it. */
export function writeStored(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // Full or refused: it holds for this visit only.
  }
}
