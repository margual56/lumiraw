/**
 * One of the developer's threads: the same module, on the memory the pipeline
 * worker shares with it, running whatever work it is handed until the page
 * goes.
 */

import { wasiImports } from './wasi.js';

onmessage = ({ data: { module, memory, tid, arg } }) => {
  const instance = new WebAssembly.Instance(module, {
    env: { memory, host_progress: () => {} },
    wasi_snapshot_preview1: wasiImports(() => memory),
    // The pipeline's threads start no threads of their own.
    wasi: { 'thread-spawn': () => -1 },
  });
  postMessage('started');
  // Never returns while there is work to wait for.
  instance.exports.wasi_thread_start(tid, arg);
};
