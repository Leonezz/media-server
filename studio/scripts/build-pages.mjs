import { createHash } from 'node:crypto';
import { cp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { zipSync } from 'fflate';
import { build } from 'vite';
import { packageCatalog } from './packages.mjs';
import { analyzerRedirect, landingPage, locales, origin } from './landing.mjs';

const out = 'dist/pages';
const assets = ['app.js', 'quickstart.js', 'scene.js', 'style.css', 'analyzer.css', 'analyzer.js', 'yams.svg', 'favicon.ico', 'media-server.webp', 'studio.webp'];
await rm(out, { recursive: true, force: true });
await mkdir(out, { recursive: true });
const catalog = await packageCatalog(out, process.env);
const pages = [];
const template = await readFile('../landing/index.html', 'utf8');
for (const locale of locales) {
  const dir = join(out, locale.path);
  await mkdir(join(dir, 'analyzer'), { recursive: true });
  await writeFile(join(dir, 'index.html'), landingPage(template, locale, catalog));
  await writeFile(join(dir, 'analyzer/index.html'), analyzerRedirect(locale));
  pages.push(`  <url><loc>${origin}${locale.path}</loc></url>`);
}
await writeFile(join(out, 'sitemap.xml'), `<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
${pages.join('\n')}
</urlset>
`);
await writeFile(join(out, 'robots.txt'), `User-agent: *\nAllow: /\nSitemap: ${origin}sitemap.xml\n`);
await Promise.all(assets.map(name => cp(join('../landing', name), join(out, name))));
await cp('../analyzer/gpui/assets/analyzer.svg', join(out, 'analyzer.svg'));
const media = join(out, 'media/analyzer');
await cp('../landing/media/analyzer', media, { recursive: true });
await writeFile(join(media, 'press.zip'), await pressKit(media));
// Release assembly downloads the exact Studio bundle exercised with the server.
if (!process.argv.includes('--landing-only')) {
  await build({ mode: 'pages', base: './', build: { outDir: join(out, 'studio') } });
}

// Package the same files the page serves, without checking duplicate videos
// into the repository. Only these public assets belong in the press kit.
async function pressKit(dir) {
  const kit = { 'icons/analyzer.svg': await readFile(join(out, 'analyzer.svg')) };
  const assets = ['icon.png', 'gallery.mp4', 'press.txt'];
  for (const lang of ['zh', 'en']) {
    for (const name of ['promo.mp4', 'promo.vtt', 'share.jpg', 'motion.webp', 'reference.webp',
      'timing.webp', 'bitstream.webp', 'audio.webp', 'export.webp']) {
      assets.push(lang + '/' + name);
    }
  }
  for (const name of assets) {
    kit[name === 'icon.png' ? 'icons/analyzer.png' : name] = await readFile(join(dir, name));
  }
  kit.SHA256SUMS = Buffer.from(Object.keys(kit).sort().map(name =>
    createHash('sha256').update(kit[name]).digest('hex') + '  ' + name + '\n').join(''));
  // The images and films are compressed already. A fixed local time keeps the
  // output reproducible across the independent Pages and release builders.
  return zipSync({ 'YAMS-Analyzer-Press': kit }, { level: 0, mtime: new Date(1980, 0, 1) });
}
