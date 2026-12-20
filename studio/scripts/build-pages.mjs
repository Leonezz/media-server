import { cp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { build } from 'vite';
import { packageCatalog } from './packages.mjs';
import { landingPage, locales, origin } from './landing.mjs';

const out = 'dist/pages';
const assets = ['app.js', 'quickstart.js', 'scene.js', 'style.css', 'yams.svg', 'media-server.webp', 'studio.webp'];
await rm(out, { recursive: true, force: true });
await mkdir(out, { recursive: true });
const catalog = await packageCatalog(out, process.env);
const template = await readFile('../landing/index.html', 'utf8');
for (const locale of locales) {
  const dir = join(out, locale.path);
  await mkdir(dir, { recursive: true });
  await writeFile(join(dir, 'index.html'), landingPage(template, locale, catalog));
}
const pages = locales.map(({ path }) => `  <url><loc>${origin}${path}</loc></url>`);
await writeFile(join(out, 'sitemap.xml'), `<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
${pages.join('\n')}
</urlset>
`);
await writeFile(join(out, 'robots.txt'), `User-agent: *\nAllow: /\nSitemap: ${origin}sitemap.xml\n`);
await Promise.all(assets.map(name => cp(join('../landing', name), join(out, name))));
// Release assembly downloads the exact Studio bundle exercised with the server.
if (!process.argv.includes('--landing-only')) {
  await build({ mode: 'pages', base: './', build: { outDir: join(out, 'studio') } });
}
