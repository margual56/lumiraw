#!/usr/bin/env bash
# Build the whole application.
#   --wasm  rebuild the two wasm modules and stop (for a release)
#   --db    rebake the lens database first
set -euo pipefail
cd "$(dirname "$0")/.."

# One module at a time: built together, Cargo would hand the developer's
# module the culling one's exports along with the networks they share.
# Target flags (simd128, the getrandom backend) live in .cargo/config.toml.
build_wasm() {
  for module in darkroom critic; do
    cargo build --release --manifest-path core/Cargo.toml -p "$module" --target wasm32-unknown-unknown
    cp "core/target/wasm32-unknown-unknown/release/$module.wasm" "web/src/lib/wasm/$module.wasm"
  done
  # The developer again, with threads, for a page that can share memory.
  cargo build --release --manifest-path core/Cargo.toml -p darkroom --target wasm32-wasip1-threads
  cp core/target/wasm32-wasip1-threads/release/darkroom.wasm web/src/lib/wasm/darkroom-threads.wasm
}

if [[ "${1:-}" == "--wasm" ]]; then
  build_wasm
  exit 0
fi

if [[ "${1:-}" == "--db" ]]; then
  python tools/bake_lensfun.py /usr/share/lensfun/version_1 web/src/lib/wasm/lensfun.json
  python tools/split_lensfun.py
fi

if command -v cargo >/dev/null && rustup target list --installed 2>/dev/null | grep -q wasm32-unknown-unknown \
    && rustup target list --installed 2>/dev/null | grep -q wasm32-wasip1-threads; then
  build_wasm
  echo "rebuilt the wasm modules from core/darkroom and core/critic"
else
  for module in darkroom darkroom-threads critic; do
    test -f "web/src/lib/wasm/$module.wasm" || {
      echo "no Rust toolchain and no committed web/src/lib/wasm/$module.wasm" >&2
      exit 1
    }
  done
  echo "no Rust toolchain here, using the committed wasm modules"
fi

(cd web && npm ci --no-audit --no-fund && npm run build)

printf '\n%-28s %s\n' "wasm module" "$(du -h web/src/lib/wasm/darkroom.wasm | cut -f1)"
printf '%-28s %s\n' "scoring module" "$(du -h web/src/lib/wasm/critic.wasm | cut -f1)"
printf '%-28s %s\n' "scoring weights" "$(du -ch web/src/lib/wasm/critic/*.bin | tail -1 | cut -f1)"
printf '%-28s %s\n' "lens database" "$(du -h web/src/lib/wasm/lensfun.json | cut -f1)"
printf '%-28s %s\n' "site total" "$(du -sh web/build | cut -f1)"
echo
echo "serve it with:  python -m http.server -d web/build 8790"
