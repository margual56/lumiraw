/**
 * The little of WASI the developer's module with threads asks for (see
 * core/darkroom): the clock, random bytes, printing a panic, and no
 * environment. Its memory is shared with its threads, so nothing here reads
 * or writes it through anything that refuses shared memory.
 */

const ERRNO_BADF = 8;

function wasiImports(memory) {
  // Views are made afresh each time, since the memory may have grown.
  const view = () => new DataView(memory.buffer);
  const bytes = (ptr, len) => new Uint8Array(memory.buffer, ptr, len);
  const decoder = new TextDecoder();
  return {
    random_get(ptr, len) {
      const out = new Uint8Array(len);
      for (let i = 0; i < len; i += 65536) crypto.getRandomValues(out.subarray(i, i + 65536));
      bytes(ptr, len).set(out);
      return 0;
    },
    environ_sizes_get(count, size) {
      view().setUint32(count, 0, true);
      view().setUint32(size, 0, true);
      return 0;
    },
    environ_get() {
      return 0;
    },
    clock_time_get(id, precision, out) {
      const ns = BigInt(Math.round((performance.timeOrigin + performance.now()) * 1e6));
      view().setBigUint64(out, ns, true);
      return 0;
    },
    fd_write(fd, iovs, count, written) {
      if (fd !== 1 && fd !== 2) return ERRNO_BADF;
      const v = view();
      let text = '';
      let total = 0;
      for (let k = 0; k < count; k++) {
        const ptr = v.getUint32(iovs + 8 * k, true);
        const len = v.getUint32(iovs + 8 * k + 4, true);
        text += decoder.decode(bytes(ptr, len).slice());
        total += len;
      }
      (fd === 2 ? console.error : console.log)(text.trimEnd());
      v.setUint32(written, total, true);
      return 0;
    },
    proc_exit(code) {
      throw new WebAssembly.RuntimeError(`the pipeline exited with ${code}`);
    },
    sched_yield() {
      return 0;
    },
  };
}

/** Everything the module with threads imports: its shared memory, where
 *  progress goes, and how a thread is asked for. */
export function threadImports(memory, progress, spawn) {
  return {
    env: { memory, host_progress: progress },
    wasi_snapshot_preview1: wasiImports(memory),
    wasi: { 'thread-spawn': spawn },
  };
}
