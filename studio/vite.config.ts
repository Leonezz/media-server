import fs from 'node:fs';
import path from 'node:path';
import { defineConfig, type Plugin } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';

/**
 * Vite's built-in Chokidar watcher hardcodes `**\/.git/**` in its ignore list.
 * When developing inside a git worktree located under `.git/` (e.g. `.git/obs-worktree`),
 * Chokidar silently ignores all file changes and serves stale modules from `moduleGraph`.
 * This dev-only plugin bridges macOS/Linux recursive `fs.watch` on `src/` so HMR/reload works.
 */
function gitWorktreeWatchFix(): Plugin {
  return {
    name: 'yams-git-worktree-watch-fix',
    configureServer(server) {
      if (!__dirname.includes(`${path.sep}.git${path.sep}`)) return;
      const srcDir = path.resolve(__dirname, './src');
      let timer: ReturnType<typeof setTimeout> | null = null;
      const pending = new Set<string>();

      const watcher = fs.watch(srcDir, { recursive: true }, (_event, filename) => {
        if (!filename) return;
        const abs = path.resolve(srcDir, filename).replace(/\\/g, '/');
        pending.add(abs);
        if (timer) clearTimeout(timer);
        timer = setTimeout(() => {
          for (const file of pending) {
            server.moduleGraph.onFileChange(file);
            const mods = server.moduleGraph.getModulesByFile(file);
            if (mods) {
              for (const mod of mods) {
                server.moduleGraph.invalidateModule(mod);
              }
            }
          }
          pending.clear();
          server.ws.send({ type: 'full-reload' });
        }, 80);
      });

      server.httpServer?.once('close', () => watcher.close());
    },
  };
}

export default defineConfig({
  plugins: [
    react(), tailwindcss(), gitWorktreeWatchFix(),
    {
      name: 'yams-site-icon',
      transformIndexHtml() {
        // Studio can be served at / or a nested Pages path. Reuse the site's
        // mark without serving the parent directory through the dev server.
        const svg = fs.readFileSync(path.join(__dirname, '../landing/yams.svg'), 'base64');
        return [{ tag: 'link', attrs: { rel: 'icon', href: `data:image/svg+xml;base64,${svg}` } }];
      },
    },
  ],
  resolve: {
    alias: {
      '@': path.resolve(__dirname, './src'),
    },
  },
  server: {
    port: 5173,
    host: '127.0.0.1',
    fs: {
      deny: ['.env', '.env.*', '*.{crt,pem}'],
    },
    proxy: {
      '/ext-proxy/jaeger': {
        target:
          process.env.YAM_JAEGER_URL || process.env.VITE_JAEGER_URL || 'http://127.0.0.1:16686',
        changeOrigin: true,
        rewrite: (p) => p.replace(/^\/ext-proxy\/jaeger/, ''),
      },
      '/ext-proxy/prom': {
        target:
          process.env.YAM_PROMETHEUS_URL ||
          process.env.VITE_PROMETHEUS_URL ||
          'http://127.0.0.1:9090',
        changeOrigin: true,
        rewrite: (p) => p.replace(/^\/ext-proxy\/prom/, ''),
      },
    },
  },
  preview: {
    port: 4173,
    host: '127.0.0.1',
  },
  build: {
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (!id.includes('node_modules')) return undefined;
          if (id.includes('@xyflow')) return 'vendor-xyflow';
          if (id.includes('mpegts.js')) return 'vendor-mpegts';
          if (id.includes('uplot')) return 'vendor-uplot';
          if (
            id.includes('@radix-ui') ||
            id.includes('lucide-react') ||
            id.includes('cmdk')
          ) {
            return 'vendor-ui';
          }
          if (
            id.includes('/react/') ||
            id.includes('/react-dom/') ||
            id.includes('react-router') ||
            id.includes('zustand') ||
            id.includes('scheduler')
          ) {
            return 'vendor-react';
          }
          return undefined;
        },
      },
    },
  },
});
