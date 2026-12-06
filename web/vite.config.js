import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { sveltekit } from '@sveltejs/kit/vite';
import tailwindcss from '@tailwindcss/vite';

/** Cargo owns the version. */
function version() {
  const manifest = fileURLToPath(new URL('../core/Cargo.toml', import.meta.url));
  const found = readFileSync(manifest, 'utf8').match(/^version\s*=\s*"([^"]+)"/m);
  return found ? found[1] : '0.0.0';
}

/** The isolation static/_headers asks Cloudflare for, from the dev and preview
 *  servers too, so the developer's threads run there (src/lib/wasm/worker.js). */
function isolated() {
  const add = (server) => {
    server.middlewares.use((req, res, next) => {
      res.setHeader('Cross-Origin-Opener-Policy', 'same-origin');
      res.setHeader('Cross-Origin-Embedder-Policy', 'credentialless');
      next();
    });
  };
  return { name: 'isolated', configureServer: add, configurePreviewServer: add };
}

export default {
  plugins: [isolated(), tailwindcss(), sveltekit()],
  define: { __APP_VERSION__: JSON.stringify(version()) },
  worker: { format: 'es' },
  // Lens, look and scoring files are fetched on demand, never inlined.
  build: {
    assetsInlineLimit: (file) => (/\/lib\/wasm\/(lenses|looks|critic)\//.test(file) ? false : undefined),
  },
};
