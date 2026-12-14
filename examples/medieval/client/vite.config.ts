import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vite';

export default defineConfig({
  build: {
    rolldownOptions: {
      input: {
        planar: fileURLToPath(new URL('./index.html', import.meta.url)),
        three: fileURLToPath(new URL('./3d.html', import.meta.url)),
      },
    },
  },
  server: {
    proxy: {
      '/ws': { target: process.env.MEDIEVAL_GATEWAY ?? 'http://127.0.0.1:8080', ws: true },
    },
  },
});
