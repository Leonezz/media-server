import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { access, appendFile, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import { parse } from 'parse5';
import { analyzerRedirect, landingPage, locales, origin } from '../scripts/landing.mjs';
import { previewRun } from '../scripts/preview-run.mjs';
import { packageCatalog, repository } from '../scripts/packages.mjs';

const version = '1.3.7';
const template = await readFile(new URL('../../landing/index.html', import.meta.url), 'utf8');

function elementsOf(html) {
  const elements = [];
  function collect(node) {
    if (node.attrs) elements.push({ node, tag: node.tagName, ...Object.fromEntries(node.attrs.map(a => [a.name, a.value])) });
    node.childNodes?.forEach(collect);
  }
  collect(parse(html));
  return elements;
}

test('Analyzer is a section of each landing page with local media and downloads under a subpath', async () => {
  const base = origin + 'media-server/';
  for (const locale of locales) {
    const url = base + locale.path;
    const html = landingPage(template, locale, null);
    const nodes = elementsOf(html);
    const canonical = origin + locale.path;
    const lang = locale.lang === 'en' ? 'en' : 'zh';
    const media = base + 'media/analyzer/' + lang + '/';
    assert.doesNotMatch(html, / data-en(?:-alt)?=/);
    assert.equal(nodes.find(n => n.rel === 'canonical').href, canonical);
    assert.equal(nodes.find(n => n.property === 'og:url').content, canonical);
    assert.deepEqual(nodes.filter(n => n.rel === 'alternate').map(n => n.href),
      [origin, origin + 'en/', origin]);
    const graph = JSON.parse(html.match(/<script type="application\/ld\+json">(.+?)<\/script>/)[1])['@graph'];
    const project = graph.find(n => n['@type'] === 'SoftwareSourceCode');
    const analyzer = project.targetProduct.find(p => p.name === 'YAMS Analyzer');
    assert.equal(analyzer.url, canonical + '#analyzer');
    assert.equal(analyzer.downloadUrl, canonical + '#download-analyzer');
    const [promo, recording] = analyzer.video;
    assert.equal(promo.uploadDate, '2026-12-21T19:18:24Z');
    assert.equal(promo.thumbnailUrl, origin + 'media/analyzer/' + lang + '/share.jpg');
    assert.equal(promo.contentUrl, origin + 'media/analyzer/' + lang + '/promo.mp4');
    assert.equal(recording.uploadDate, '2026-12-26T09:18:04Z');
    assert.equal(recording.duration, 'PT48S');
    assert.equal(recording.thumbnailUrl, origin + 'media/analyzer/three-platforms.jpg');
    assert.equal(recording.contentUrl, origin + 'media/analyzer/three-platforms.mp4');
    assert.equal(recording.caption.contentUrl, origin + 'media/analyzer/en/three-platforms.vtt');
    const links = nodes.filter(n => n.tag === 'a' && n.href).map(n => new URL(n.href, url).href);
    assert.ok(links.includes(url + '#download-analyzer'));
    assert.ok(links.includes(url + '#analyzer'));
    assert.ok(!links.some(link => link.startsWith(url + 'analyzer/')));
    assert.ok(links.includes(base + locale.path + '#download-probe'));
    for (const name of ['train-passage.mp4', 'gallery.mp4', 'press.zip', 'three-platforms.mp4']) {
      assert.ok(links.includes(base + 'media/analyzer/' + name));
    }
    assert.ok(links.includes(repository + '/releases/tag/v0.1.0-alpha.2'));
    const [video, testVideo] = nodes.filter(n => n.tag === 'video');
    for (const player of [video, testVideo]) {
      assert.equal(player.preload, 'none');
      assert.equal(player.loading, 'lazy');
      assert.ok('controls' in player && !('autoplay' in player));
    }
    assert.equal(new URL(video.src, url).href, media + 'promo.mp4');
    assert.equal(new URL(video.poster, url).href, media + 'motion.webp');
    assert.equal(new URL(testVideo.src, url).href, base + 'media/analyzer/three-platforms.mp4');
    assert.equal(new URL(testVideo.poster, url).href, base + 'media/analyzer/three-platforms.jpg');
    const [track, english] = nodes.filter(n => n.tag === 'track');
    assert.equal(track.srclang, locale.lang);
    assert.equal(new URL(track.src, url).href, media + 'promo.vtt');
    assert.equal(english.srclang, 'en');
    assert.equal('default' in english, lang === 'en');
    assert.equal(new URL(english.src, url).href, base + 'media/analyzer/en/three-platforms.vtt');
    for (const name of ['three-platforms.mp4', 'three-platforms.jpg', 'en/three-platforms.vtt']) {
      await access(new URL('../../landing/media/analyzer/' + name, import.meta.url));
    }
    const views = nodes.filter(n => n.tag === 'figure' && n.id.startsWith('analyzer-'));
    assert.deepEqual(nodes.filter(n => n['aria-controls']?.startsWith('analyzer-')).map(n => n['aria-controls']),
      views.map(n => n.id));
    assert.deepEqual(views.slice(0, 2).map(n => n.id), ['analyzer-film', 'analyzer-three-platforms']);
    const pages = views.slice(2).map(n => ({ ...n, id: n.id.slice('analyzer-'.length) }));
    assert.deepEqual(pages.map(p => p.id), ['reference', 'timing', 'bitstream', 'audio', 'export']);
    for (const figure of pages) {
      assert.ok(!('hidden' in figure), 'All screenshots are readable without JavaScript');
      const src = media + figure.id + '.webp';
      assert.ok(links.includes(src));
      assert.ok(nodes.some(n => n.tag === 'img' && n.alt && new URL(n.src, url).href === src));
    }
    for (const name of ['share.jpg', 'preview.webp', 'motion.webp', 'promo.vtt', 'promo.mp4', ...pages.map(n => n.id + '.webp')]) {
      await access(new URL('../../landing/media/analyzer/' + lang + '/' + name, import.meta.url));
    }
  }
});

test('the TUI guide links the original screenshots and works without JavaScript in both languages', async () => {
  const base = origin + 'media-server/';
  for (const locale of locales) {
    const html = landingPage(template, locale, null);
    const url = base + locale.path;
    const nodes = elementsOf(html);
    const links = nodes.filter(n => n.tag === 'a' && n.href).map(n => new URL(n.href, url).href);
    assert.ok(links.includes(url + '#probe-tui'));
    const panels = nodes.filter(n => n.tag === 'figure' && n.id.startsWith('probe-'));
    assert.deepEqual(panels.map(n => n.id), ['probe-bitstream', 'probe-video', 'probe-audio']);
    assert.deepEqual(nodes.filter(n => n['aria-controls']?.startsWith('probe-')).map(n => n['aria-controls']),
      panels.map(n => n.id));
    for (const panel of panels) {
      const view = panel.id.slice('probe-'.length);
      const path = 'media/analyzer/tui-' + view + '.webp';
      const image = nodes.find(n => n.tag === 'img' && new URL(n.src, url).href === base + path);
      assert.ok(!('hidden' in panel));
      assert.ok(image.alt);
      assert.equal(/\p{Script=Han}/u.test(image.alt), locale.lang !== 'en');
      assert.equal(image.loading, 'lazy');
      assert.ok(links.includes(base + path));
      await access(new URL('../../landing/' + path, import.meta.url));
    }
  }
});

test('former Analyzer routes have one local fallback link and no duplicate content', () => {
  for (const locale of locales) {
    const nodes = elementsOf(analyzerRedirect(locale));
    assert.equal(nodes.find(n => n.rel === 'canonical').href, origin + locale.path);
    assert.equal(nodes.find(n => n.name === 'robots').content, 'noindex');
    assert.equal(nodes.find(n => n.tag === 'a').href, '../#analyzer');
    assert.equal(nodes.some(n => n.tag === 'video' || n.tag === 'main'), false);
  }
});

test('the downloadable clip matches the documented record numbers and bit offset', async () => {
  const clip = await readFile(new URL('../../landing/media/analyzer/train-passage.mp4', import.meta.url));
  assert.equal(createHash('sha256').update(clip).digest('hex'),
    '86ed2a4dc80b184722cb1d5f941515fa35205845cb05d3a97be73b2dd266c518');
  assert.equal(clip[0x2e7beb], 0x9e);
});

test('the source quick start runs the packaged probe features in both languages', async () => {
  const script = await readFile(new URL('../../landing/quickstart.js', import.meta.url), 'utf8');
  for (const { lang } of locales) {
    const code = {};
    const link = { dataset: { product: 'yams-probe' }, hash: '#download-probe', setAttribute() {} };
    const agent = {};
    const stub = { addEventListener() {}, removeAttribute() {}, querySelector: () => ({}) };
    const controls = new Map([
      ['#packages', { textContent: 'null' }],
      ['#platform', { ...stub, value: 'linux-x86_64' }],
      ['#studio-start .launch', { href: new URL('studio/', origin).href }],
      ['#source-start', { querySelector: () => code }],
      ['#agent-text', agent],
    ]);
    runInNewContext(script, {
      URL,
      document: {
        documentElement: { lang },
        querySelector: selector => controls.get(selector) ?? stub,
        querySelectorAll: selector => selector === '[data-product]' ? [link] : [],
      },
      window: { addEventListener() {} },
      location: { hash: link.hash },
      navigator: { platform: 'Linux x86_64', userAgent: 'Linux' },
    });
    const command = 'cargo run --release -p analyzer-cli --features tui,deep-analysis --bin yams-probe -- doctor --demo --format json';
    assert.equal(code.textContent.split('\n').at(-1), command);
    assert.ok(agent.textContent.includes(command));
  }
});

test('both locales render complete, linked pages without JavaScript', () => {
  for (const locale of locales) {
    const html = landingPage(template, locale, null);
    const elements = elementsOf(html);
    const url = origin + locale.path;
    const ids = elements.flatMap(el => el.id ? [el.id] : []);
    assert.equal(ids.length, new Set(ids).size);
    assert.equal(elements.find(el => el.tag === 'html').lang, locale.lang);
    assert.equal(elements.filter(el => el.tag === 'h1').length, 1);
    const title = elements.find(el => el.tag === 'title').node.childNodes[0].value;
    const description = elements.find(el => el.name === 'description').content;
    const openSource = locale.lang === 'en' ? /open-source Rust/i : /开源 Rust/;
    assert.match(title, openSource);
    assert.match(description, openSource);
    for (const term of ['Server', 'RTMP', 'RTSP', 'WebRTC', 'HLS', 'DASH', 'Studio', 'Client', 'Analyzer', 'yams-probe']) {
      assert.ok(description.includes(term), locale.lang + ' description missing ' + term);
    }
    assert.equal(elements.find(el => el.property === 'og:title').content, title);
    assert.equal(elements.find(el => el.name === 'twitter:title').content, title);
    assert.equal(elements.find(el => el.property === 'og:description').content, description);
    assert.equal(elements.find(el => el.name === 'twitter:description').content, description);
    assert.deepEqual(elements.filter(el => el.rel === 'canonical').map(el => el.href), [url]);
    assert.equal(elements.find(el => el.property === 'og:url').content, url);
    assert.deepEqual(Object.fromEntries(elements.filter(el => el.rel === 'alternate').map(el => [el.hreflang, el.href])),
      { 'zh-Hans': origin, en: origin + 'en/', 'x-default': origin });
    assert.doesNotMatch(html, / data-en=/);
    assert.match(html, locale.lang === 'en' ? /Which frame went wrong\?/ : /如何定位异常帧/);
    assert.match(html, /yam_client --format json pipe -i synthetic/);
    assert.match(html, /yams-probe doctor --demo/);
    for (const term of ['GB/T 28181', 'ONVIF', 'WHEP', 'HTTP-TS', 'SRT / RIST', 'SFrame', 'CENC', 'G.722', 'ProRes']) {
      assert.ok(html.includes(term), locale.lang + ' missing ' + term);
    }
    assert.match(html, /pull "\$STREAM_URL" --protocol httpflv/);
    assert.match(html, /matrix --ingest rtmp --egress httpflv,rtsp/);
    assert.equal(new URL(elements.find(el => el.class?.includes('trace-sample')).href, url).href,
      url + '#analyzer');
    for (const link of elements.filter(el => el.tag === 'a' && el.href)) {
      if (link.href.startsWith('#')) assert.ok(ids.includes(link.href.slice(1)), link.href);
      if (link.hreflang) assert.equal(new URL(link.href, url).href, link.lang === 'en' ? origin + 'en/' : origin);
      if (link.class?.split(' ').includes('launch')) assert.equal(new URL(link.href, url).href, origin + 'studio/');
    }
    const graph = JSON.parse(html.match(/<script type="application\/ld\+json">(.+?)<\/script>/)[1])['@graph'];
    const page = graph.find(item => item['@type'] === 'WebPage');
    assert.equal(page.name, title);
    assert.equal(page.description, description);
    const project = graph.find(item => item['@type'] === 'SoftwareSourceCode');
    assert.equal(project.codeRepository, repository);
    assert.deepEqual(project.targetProduct.map(p => p.name), ['YAMS Client', 'yams-probe', 'YAMS Analyzer', 'YAMS Server']);
    const server = project.targetProduct.find(p => p.name === 'YAMS Server');
    assert.equal(server.featureList, url + '#studio');
    const screenshot = elements.find(el => el.tag === 'img' && new URL(el.src, url).href === server.screenshot);
    assert.match(screenshot.alt, /YAMS Server/);
    assert.equal(elements.find(el => el.property === 'og:image:alt').content, screenshot.alt);
  }
});

test('the Analyzer FAQ covers local recordings and live capture in both languages', () => {
  for (const locale of locales) {
    const elements = elementsOf(landingPage(template, locale, null));
    const answer = elements.find(el => el.id === 'analyzer-inputs')?.node;
    assert.ok(answer, locale.lang + ' missing Analyzer inputs');
    const paragraphs = answer.childNodes.filter(n => n.tagName === 'p').map(n => n.childNodes[0].value);
    const live = paragraphs.find(p => p.includes(locale.lang === 'en' ? 'Live capture' : '直播抓取'));
    const local = paragraphs.filter(p => p !== live).join(' ');
    for (const term of ['MOV', 'ProRes', 'MPEG-TS', 'MPEG-PS', 'MKV', 'WebM', 'Ogg', 'VVC', 'AV2', 'E-AC-3', 'PCAPNG', 'SDP']) {
      assert.ok(local.includes(term), locale.lang + ' missing local input ' + term);
    }
    assert.match(local, locale.lang === 'en' ? /without playback/ : /不支持播放/);
    for (const term of ['RTMP', 'RTSP', 'WHEP', 'HTTP-FLV', 'HTTP-fMP4', 'HTTP-TS', 'HLS', 'DASH', 'MoQ', 'SRT', 'RIST']) {
      assert.ok(live?.includes(term), locale.lang + ' missing live input ' + term);
    }
  }
});

async function fixture(t, packageVersion = version) {
  const dir = await mkdtemp(join(tmpdir(), 'yams-packages-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const out = join(dir, 'pages');
  await mkdir(out);
  const sums = [];
  for (const platform of ['macos-aarch64', 'macos-x86_64', 'linux-aarch64', 'linux-x86_64']) {
    const names = ['yam_server', 'yam_client', 'yams-probe'].map(bin => `${bin}-v${packageVersion}-${platform}.tar.gz`);
    if (platform !== 'linux-aarch64') {
      const desktop = `yams-analyzer-v${packageVersion}-${platform}`;
      names.push(desktop + '.zip', desktop + (platform.startsWith('macos-') ? '.dmg' : '.deb'));
    }
    const lines = [];
    for (const name of names) {
      const bytes = Buffer.from(name);
      await writeFile(join(dir, name), bytes);
      lines.push(`${createHash('sha256').update(bytes).digest('hex')}  ${name}`);
    }
    await writeFile(join(dir, 'SHA256SUMS-' + platform), lines.join('\n') + '\n');
    sums.push(...lines);
  }
  return { out, dir, sums, env: { YAMS_PACKAGES: dir, YAMS_VERSION: packageVersion, YAMS_CHANNEL: 'release' } };
}

test('previews serve verified installers, portable ZIPs and command-line archives', async t => {
  const { out, env } = await fixture(t);
  assert.equal(await packageCatalog(out, {}), null);
  const preview = await packageCatalog(out, { ...env, YAMS_CHANNEL: 'preview' });
  assert.equal(preview.base, './downloads/');
  const sums = (await readFile(join(out, 'downloads/SHA256SUMS'), 'utf8')).trimEnd().split('\n');
  assert.equal(sums.length, 18);
  for (const [product, entries] of Object.entries(preview.entries)) {
    for (const [platform, pkg] of Object.entries(entries)) {
      if (product === 'yams-analyzer') {
        assert.match(pkg.file, platform.startsWith('macos-') ? /\.dmg$/ : /\.deb$/);
        assert.equal(pkg.portable.file, pkg.file.replace(/\.(dmg|deb)$/, '.zip'));
      } else {
        assert.match(pkg.file, /\.tgz$/);
        assert.equal(pkg.portable, undefined);
      }
      for (const { file, sha256 } of pkg.portable ? [pkg, pkg.portable] : [pkg]) {
        const bytes = await readFile(join(out, 'downloads', file));
        assert.equal(createHash('sha256').update(bytes).digest('hex'), sha256);
        assert.ok(sums.includes(`${sha256}  ${file}`));
      }
    }
  }
  assert.equal(preview.entries['yams-analyzer']['linux-aarch64'], undefined);
});

test('a tagged Pages archive and the hosted site pin the same release URLs and digests', async t => {
  const { dir, out, env, sums } = await fixture(t);
  const release = await packageCatalog(out, env);
  assert.equal(release.base, repository + '/releases/download/v1.3.7/');
  assert.equal(release.entries.yam_client['linux-x86_64'].file, 'yam_client-v1.3.7-linux-x86_64.tar.gz');
  assert.equal(release.entries['yams-analyzer']['macos-x86_64'].file, 'yams-analyzer-v1.3.7-macos-x86_64.dmg');
  assert.equal(release.entries['yams-analyzer']['linux-x86_64'].file, 'yams-analyzer-v1.3.7-linux-x86_64.deb');
  await assert.rejects(access(join(out, 'downloads')), { code: 'ENOENT' });
  const production = { ...env, YAMS_CHANNEL: 'published' };
  await writeFile(join(dir, 'SHA256SUMS'), sums.join('\n') + '\n');
  await assert.rejects(packageCatalog(out, production), /Missing Pages/);
  await appendFile(join(dir, 'SHA256SUMS'), `${'ab'.repeat(32)}  yams-pages-v1.3.7.tar.gz\n`);
  assert.deepEqual(await packageCatalog(out, production), release);
  for (const locale of locales) {
    const html = landingPage(template, locale, release);
    const data = html.match(/<script type="application\/json" id="packages">(.+?)<\/script>/)[1];
    assert.deepEqual(JSON.parse(data), release);
  }
});

test('an alpha archive pins its own installers but cannot replace the stable site', async t => {
  const { dir, out, env, sums } = await fixture(t, '0.1.0-alpha.1');
  const release = await packageCatalog(out, env);
  assert.equal(release.base, repository + '/releases/download/v0.1.0-alpha.1/');
  assert.equal(release.preview, false);
  assert.equal(release.entries['yams-analyzer']['linux-x86_64'].file, 'yams-analyzer-v0.1.0-alpha.1-linux-x86_64.deb');
  const preview = await packageCatalog(out, { ...env, YAMS_CHANNEL: 'preview' });
  assert.equal(preview.entries['yams-analyzer']['macos-aarch64'].portable.file, 'yams-analyzer-v0.1.0-alpha.1-macos-aarch64.zip');
  await writeFile(join(dir, 'SHA256SUMS'), sums.join('\n') + '\n');
  await assert.rejects(packageCatalog(out, { ...env, YAMS_CHANNEL: 'published' }), /Expected YAMS_PACKAGES/);
  for (const suffix of ['alpha', 'alpha.0', 'alpha.01', 'alpha.256', 'alpha.1+meta', 'rc.1']) {
    await assert.rejects(packageCatalog(out, { ...env, YAMS_VERSION: '0.1.0-' + suffix }), /Expected YAMS_PACKAGES/);
  }
});

test('each installer and its matching updater ZIP must be present and independently verified', async t => {
  const { out, dir, env, sums } = await fixture(t);
  for (const suffix of ['macos-aarch64.dmg', 'macos-x86_64.zip', 'linux-x86_64.deb', 'linux-x86_64.zip']) {
    const file = `yams-analyzer-v${version}-${suffix}`;
    await writeFile(join(dir, file), 'corrupt');
    await assert.rejects(packageCatalog(out, env), { message: `Unverified package ${file}` });
    await writeFile(join(dir, file), file);
    const incomplete = sums.filter(line => !line.endsWith(file));
    await writeFile(join(dir, 'SHA256SUMS'), incomplete.join('\n') + '\n');
    await assert.rejects(packageCatalog(out, { ...env, YAMS_CHANNEL: 'published' }),
      { message: `Missing checksum for ${file}` });
  }
});

test('a mismatched version, corrupt archive, duplicate or missing entry blocks assembly', async t => {
  const { out, dir, env, sums } = await fixture(t);
  for (const invalid of ['01.0.0', '1.0.0-rc', '../1.2.3', '2.0.0']) {
    await assert.rejects(packageCatalog(out, { ...env, YAMS_VERSION: invalid }));
  }
  const file = join(dir, 'SHA256SUMS-extra');
  await writeFile(file, sums[0]);
  await assert.rejects(packageCatalog(out, env), /duplicate/);
  await writeFile(file, `${'00'.repeat(32)}  unknown.zip`);
  await assert.rejects(packageCatalog(out, env), /Unexpected/);
  await rm(file);
  await writeFile(join(dir, 'yams-probe-v1.3.7-linux-aarch64.tar.gz'), 'wrong');
  await assert.rejects(packageCatalog(out, env), /Unverified package yams-probe/);
  await rm(join(dir, 'SHA256SUMS-macos-aarch64'));
  await assert.rejects(packageCatalog(out, env), /Missing checksum/);
});

test('Pages only reuses complete master previews with unchanged native inputs', () => {
  const repo = 'owner/repo';
  const run = { head_repository: { full_name: repo }, head_branch: 'master', event: 'push',
    path: '.github/workflows/pages.yml', conclusion: 'success', head_sha: 'old' };
  const candidate = { workflow_run: { id: 41, head_branch: 'master' } };
  const packages = ['linux-aarch64', 'linux-x86_64', 'macos-x86_64', 'macos-aarch64',
    'desktop-macos-aarch64', 'desktop-macos-x86_64', 'desktop-linux-x86_64'].map(p => ({ name: 'yams-packages-' + p }));
  const change = { filename: 'landing/quickstart.js' };
  function select({ meta = {}, candidates = [candidate], artifacts = packages, files = [change], status = 'ahead' } = {}) {
    return previewRun(path => ({
      'actions/artifacts': { artifacts: candidates },
      'actions/runs/41': { ...run, ...meta },
      'compare/old...new': { status, files },
      'actions/runs/41/artifacts': { artifacts },
    })[path.split('?')[0]], repo, 'new');
  }
  assert.equal(select(), 41);
  assert.equal(select({ files: [{ filename: 'README.zh-CN.md', previous_filename: 'README.en.md' }, { filename: 'analyzer/ARCHITECTURE.md' }] }), 41);
  assert.equal(select({ meta: { event: 'workflow_dispatch' } }), 41);
  for (const meta of [{ event: 'pull_request' }, { event: 'workflow_run' }, { head_branch: 'topic' },
    { path: '.github/workflows/yams-release.yml' }, { head_repository: { full_name: 'another/repo' } },
    { conclusion: 'failure' }]) assert.equal(select({ meta }), null);
  assert.equal(select({ candidates: [{ ...candidate, expired: true }] }), null);
  assert.equal(select({ artifacts: packages.slice(1) }), null);
  assert.equal(select({ artifacts: packages.map((a, i) => ({ ...a, expired: !i })) }), null);
  assert.equal(select({ status: 'diverged' }), null);
  assert.equal(select({ files: Array(300).fill(change) }), null);
  assert.equal(select({ files: [{ ...change, previous_filename: 'src/lib.rs' }] }), null);
  for (const filename of ['Cargo.toml', 'src/main.rs', 'config/config.example.ini',
    'analyzer/gpui/assets/analyzer.svg', '.github/workflows/yams-packages.yml']) {
    assert.equal(select({ files: [{ filename }] }), null);
  }
});
