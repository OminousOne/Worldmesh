import { defineConfig } from 'vite';

export default defineConfig({
  server: {
    port: 5174,
    strictPort: true,
    proxy: {
      '/ws': { target: process.env.CHARACTER_GATEWAY ?? 'http://127.0.0.1:8080', ws: true },
    },
  },
});
