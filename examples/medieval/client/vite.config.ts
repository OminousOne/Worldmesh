import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vite';

export default defineConfig(({ mode }) => ({
  plugins: mode === 'medieval-3d' ? [{
    name: 'medieval-3d-entry',
    configureServer(server) {
      server.middlewares.use((req, _res, next) => {
        req.url = req.url?.replace(/^\/(?:index\.html)?(?=\?|$)/, '/3d.html');
        next();
      });
      // Old demos used /ws on this port. Close their connections before they reach the game.
      server.httpServer?.on('upgrade', (req, socket) => {
        if (/^\/ws(?:\?|$)/.test(req.url ?? '')) {
          socket.end('HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
        }
      });
    },
  }] : [],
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
      [mode === 'medieval-3d' ? '^/ws/medieval-3d(?=\\?|$)' : '^/ws(?=\\?|$)']: {
        target: process.env.MEDIEVAL_GATEWAY ?? 'http://127.0.0.1:8080',
        ws: true,
        rewrite: (path) => path.replace(/^\/ws\/medieval-3d/, '/ws'),
      },
    },
  },
}));
