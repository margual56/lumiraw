/**
 * One of the developer's threads: the same module, on the memory the pipeline
 * worker shares with it, running whatever work it is handed until the page
 * goes.
 */

import { threadImports } from './wasi.js';

onmessage = ({ data: { module, memory, tid, arg } }) => {
  // Progress is the pipeline worker's to report, and the pipeline's threads
  // start no threads of their own.
  const instance = new WebAssembly.Instance(module, threadImports(memory, () => {}, () => -1));
  postMessage('started');
  // Never returns while there is work to wait for.
  instance.exports.wasi_thread_start(tid, arg);
};
