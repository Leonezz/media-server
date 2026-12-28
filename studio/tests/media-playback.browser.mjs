// Exercise the production bundle against local YAMS and a real H.264/AAC publisher.
// Run after building yam_server and Studio. No external media or management token.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { access, constants, mkdtemp, readdir, readFile, realpath, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { stripVTControlCharacters } from 'node:util';
import { chromium, firefox, webkit } from 'playwright';
import { preview } from 'vite';
import { browserLaunchDetail, pagesOrigin, probeMoqHandshake, testHostedMoq, testHostedStudio } from './hosted-studio.browser.mjs';

const sleepUntil = async (read, label, timeout = 20000) => {
  const end = Date.now() + timeout;
  do {
    const value = await read();
    if (value) return value;
    await delay(150);
  } while (Date.now() < end);
  throw new Error(`Timed out waiting for ${label}`);
};

async function unusedPorts(count) {
  const servers = Array.from({ length: count }, () => createServer());
  try {
    await Promise.all(servers.map(s => once(s.listen(0, '127.0.0.1'), 'listening')));
    return servers.map(s => s.address().port);
  } finally {
    for (const s of servers) s.close();
  }
}

const temp = await mkdtemp(join(tmpdir(), 'studio-browser-'));
const children = [];
function start(bin, args, env) {
  const proc = spawn(bin, args, {
    cwd: temp,
    stdio: ['ignore', 'ignore', 'pipe'],
    env: env ? { ...process.env, ...env } : process.env,
  });
  proc.stderr.setEncoding('utf8');
  proc.stderr.on('data', text => { proc.log = ((proc.log ?? '') + text).slice(-1200); });
  children.push(proc);
  return proc;
}

let browser, site, page;
const errors = [];
const servedInstances = new Set();
// Frequent MPD refreshes must not evict the last actual segment transfers.
const transfers = { manifests: [], media: [] };
const dashStatuses = [];
const hasDashRefreshAndRollover = () =>
  dashStatuses.filter(s => s.asset === 'manifest' && s.status === 200).length >= 2 &&
  ['audio', 'video'].every(track => {
    const ok = dashStatuses.filter(s => s.track === track && s.status === 200);
    return ok.some(s => s.asset === 'init') &&
      new Set(ok.filter(s => s.asset === 'segment').map(s => s.sequence)).size >= 2;
  });
function observeMedia(page, base) {
  const pending = new WeakMap();
  page.on('request', request => {
    const url = new URL(request.url());
    if (url.origin !== base) return;
    const path = url.pathname;
    const protocol = /^\/(dash|hls|cmaf|live_stream|fmp4)\//.exec(path)?.[1];
    if (!protocol) return;
    const manifest = /\.(mpd|m3u8)$/.test(path);
    const media = /\/(?:isoff_)?(?:(audio|video)_)?(init\.mp4|seg_(\d{1,20})\.(?:m4s|ts))$/.exec(path);
    const track = media?.[1], sequence = media?.[3];
    const asset = manifest ? 'manifest' : media?.[2] === 'init.mp4' ? 'init' : sequence ? 'segment' : 'media';
    const sample = { protocol, asset, track, sequence, state: 'requested' };
    pending.set(request, sample);
    const recent = manifest ? transfers.manifests : transfers.media;
    recent.push(sample);
    if (recent.length > 8) recent.shift();
  });
  page.on('response', response => {
    const sample = pending.get(response.request());
    if (!sample) return;
    sample.status = response.status();
    sample.state = 'headers';
    if (sample.protocol === 'dash') {
      dashStatuses.push({ asset: sample.asset, track: sample.track, sequence: sample.sequence, status: sample.status });
    }
    // Keep the instance for the ownership assertion only, never in the report.
    const instance = /\/instances\/([^/]+)\//.exec(new URL(response.url()).pathname)?.[1];
    if (instance && sample.status === 200) servedInstances.add(`${sample.protocol}/${instance}`);
  });
  for (const event of ['requestfinished', 'requestfailed']) {
    page.on(event, request => {
      const sample = pending.get(request);
      if (sample) sample.state = event === 'requestfinished' ? 'finished' : 'failed';
    });
  }
}

// Only fixed labels and bounded numeric fields belong in the probe report.
// Browser launch errors can contain the command line and local paths.
class BrowserCheckError extends Error {}

async function launchBrowser(engine) {
  if (engine === 'chromium') return chromium.launch({
    executablePath: process.env.STUDIO_CHROME,
    channel: process.env.STUDIO_CHROME_CHANNEL,
  });
  if (engine === 'firefox' && process.platform === 'darwin') {
    // With a symlinked browser cache (e.g. /var -> /private/var), macOS can
    // deny Firefox's decoder process access to the app bundle. WebCodecs
    // still advertises Opus but the first AudioDecoder.configure() fails.
    const installed = firefox.executablePath();
    const executablePath = await realpath(installed);
    if (executablePath !== installed) return firefox.launch({ executablePath });
  }
  return { firefox, webkit }[engine].launch();
}

// Read only known codes and numeric settings from this probe's private server.
// No peer text, certificate pins, URLs or unfiltered debug lines reach the report.
async function handshakeLog() {
  const files = (await readdir(temp)).filter(file => file.startsWith('yam.log.')).sort();
  const logs = await Promise.all(files.map(file => readFile(join(temp, file), 'utf8')));
  const statuses = [];
  let failure;
  for (const line of stripVTControlCharacters(logs.join('\n')).split('\n')) {
    if (line.includes('operation="moq.webtransport_connect"')) {
      const status = line.match(/\bstatus=(\d{3})\b/);
      if (status) statuses.push(Number(status[1]));
    } else if (line.includes('operation="moq.session"') && !failure) {
      const code = line.match(/code="(moq\.(?:quic_datagram_required|reset_stream_at_required|webtransport_setting_required))"/)?.[1];
      if (!code) continue;
      const setting = line.match(/\bsetting=(\d+) advertised=(true|false)\b/);
      failure = setting ? code + ' setting=0x' + Number(setting[1]).toString(16) + ' advertised=' + setting[2] : code;
    }
  }
  return { statuses, failure };
}

// WebTransport.ready cannot distinguish a policy refusal from a certificate
// error. Run sequential probes before any media, then match the local server's
// CONNECT decisions. No connection with the wrong pin may reach HTTP/3.
async function checkWebTransport(browser, base, moq, origin, deniedOrigin) {
  const version = browser.version().match(/^\d{1,5}(?:\.\d{1,10}){0,4}$/)?.[0] ?? 'unknown';
  const label = browser.browserType().name() + ' ' + version + ' WebTransport';
  const probe = async (from, protocols, endpoint = moq) => {
    let page, result;
    let stage = 'page setup';
    try {
      page = await browser.newPage();
      if (from.startsWith('https://')) {
        await page.context().grantPermissions(['local-network-access'], { origin: from });
        await page.route(from + '/**', route => route.fulfill({ contentType: 'text/html', body: '<title>MoQ</title>' }));
        await page.goto(from + '/');
      } else {
        // Intercepting a request can stall Firefox's UDP connection.
        await page.goto(from + (from === base ? '/rest/v1/server-info' : '/studio/'));
      }
      stage = 'probe evaluation';
      result = await probeMoqHandshake(page, base, endpoint, protocols);
    } catch {
      throw new BrowserCheckError(label + ' ' + stage + ' failed');
    } finally {
      await page?.close().catch(() => {
        if (result !== undefined) throw new BrowserCheckError(label + ' page cleanup failed');
      });
    }
    if (['moqt-23', 'rejected', 'mismatch'].includes(result)) return result;
    // A missing API must never count as a rejected negative policy probe.
    const known = ['insecure context', 'missing WebTransport constructor', 'missing WebTransport.protocol',
      'construction failed', 'CONNECT timeout'].includes(result);
    throw new BrowserCheckError(label + ' failed (' + (known ? result : 'unknown probe result') + ')');
  };
  const selected = await probe(origin);
  if (selected !== 'moqt-23') {
    const detail = selected === 'rejected' ? (await handshakeLog()).failure ?? selected : selected;
    throw new BrowserCheckError(label + ' handshake failed (' + detail + ')');
  }
  if (deniedOrigin) {
    assert.equal(await probe(deniedOrigin), 'rejected', 'Untrusted WebTransport origin');
    assert.equal(await probe(origin, []), 'rejected', 'Missing WebTransport protocol offer');
    assert.equal(await probe(origin, ['moqt-22']), 'rejected', 'Stale MOQT protocol offer');
  }
  const badPin = '0'.repeat(64);
  assert.ok(!moq.cert_sha256_hashes.includes(badPin));
  assert.equal(await probe(origin, undefined, { ...moq, cert_sha256_hashes: [badPin] }), 'rejected', 'Wrong certificate pin');
  assert.equal(await probe(origin), 'moqt-23', 'Valid connection after refusals');
  const expected = deniedOrigin ? [200, 403, 400, 400, 200] : [200, 200];
  const decisions = await sleepUntil(async () => {
    const { statuses } = await handshakeLog();
    return statuses.length >= expected.length && statuses;
  }, 'WebTransport CONNECT statuses', 5000);
  assert.deepEqual(decisions, expected, 'WebTransport CONNECT policy');
  console.log(label + ' negotiated moqt-23 and rejected a wrong certificate pin. CONNECT statuses', decisions);
}

async function run() {
  const moqOnly = process.argv.find(arg => arg === '--moq' || arg.startsWith('--moq='));
  const probe = process.argv.find(arg => arg === '--moq-handshake' || arg.startsWith('--moq-handshake='));
  const option = probe ?? moqOnly;
  const engine = option?.includes('=') ? option.slice(option.indexOf('=') + 1) : 'chromium';
  if (probe || moqOnly) {
    assert.ok(['chromium', 'firefox', 'webkit'].includes(engine), 'Expected chromium|firefox|webkit');
    assert.ok(!(moqOnly && probe) && !process.argv.includes('--pages'), 'Run each browser check separately');
  }
  const localMoq = moqOnly && engine !== 'chromium';
  const pages = process.argv.includes('--pages');
  const binary = resolve(process.env.YAM_SERVER ?? '../target/debug/yam_server');
  await access(binary, constants.X_OK).catch(() => {
    throw new BrowserCheckError('yam_server executable unavailable (check YAM_SERVER or build yam_server)');
  });
  if (moqOnly || pages) await access('dist/pages/studio/index.html').catch(() => {
    throw new BrowserCheckError('Studio Pages bundle unavailable (run npm run build:pages in studio)');
  });
  // Launch before starting the local services so their logs cannot obscure
  // a browser installation or startup failure.
  browser = await launchBrowser(engine).catch(error => {
    const detail = browserLaunchDetail(error);
    throw new BrowserCheckError(engine + ' launch failed on ' + process.platform + '/' + process.arch + ' (' + detail + ')');
  });
  const kinds = ['http', 'rtmp', 'rtsp', 'webrtc', 'moq'];
  const ports = await unusedPorts(kinds.length);
  const base = `http://127.0.0.1:${ports[0]}`;
  const api = async (key, signal) => (await fetch(`${base}/rest/v1/${key}`, { signal })).json();
  if (!probe && (!moqOnly || localMoq)) site = await preview({
    build: { outDir: localMoq ? 'dist/pages' : 'dist' },
    preview: { host: '127.0.0.1', port: 0 }, logLevel: 'error',
  });
  const studio = site && `http://127.0.0.1:${site.httpServer.address().port}`;
  const server = start(binary, [
    '-c', resolve('../config/config.example.ini'), '--log-level', probe || moqOnly || pages ? 'debug' : 'warn', '--log-dir', temp,
    '--local-browser-origins', probe ? base : [studio, pagesOrigin].filter(Boolean).join(','),
    '--otlp-enable', 'false', ...kinds.flatMap((kind, index) => [`--${kind}-port`, String(ports[index])]),
  ], { YAM_HTTP_CMAF_IDLE_TIMEOUT_MS: '6000' });
  const info = await sleepUntil(() => {
    assert.equal(server.exitCode, null);
    return api('server-info').catch(() => null);
  }, 'HTTP discovery').catch(() => {
    const exit = server.exitCode === null ? '' : ' (exitCode=' + server.exitCode + ')';
    throw new BrowserCheckError('yam_server HTTP discovery failed' + exit);
  });

  if (probe || moqOnly || pages) {
    if (probe) {
      await checkWebTransport(browser, base, info.moq, base);
      return;
    }
    await checkWebTransport(browser, base, info.moq,
      localMoq ? studio : pagesOrigin, localMoq ? base : 'https://other.example');
    await testHostedMoq(browser, base, api, sleepUntil, localMoq ? studio : undefined);
    if (moqOnly) return;
  }

  for (const proto of ['httpflv', 'httpfmp4', 'hls', 'hls-ts', 'dash', 'dash-isoff']) assert.ok(info.http_media.playback.includes(proto));
  assert.ok(info.http_media.publish.includes('cmaf'));

  const encoder = [
    '-hide_banner', '-loglevel', 'error', '-re', '-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=25',
    '-f', 'lavfi', '-i', 'sine=frequency=1000:sample_rate=48000',
    '-c:v', 'libx264', '-threads', '2', '-pix_fmt', 'yuv420p', '-preset', 'ultrafast',
    '-tune', 'zerolatency', '-profile:v', 'baseline', '-g', '25', '-keyint_min', '25',
    '-sc_threshold', '0', '-c:a', 'aac', '-ac', '2', '-b:a', '96k',
    '-movflags', '+empty_moov+default_base_moof+frag_keyframe', '-f', 'mp4',
  ];
  const pub = start('ffmpeg', [...encoder, '-method', 'POST', `${base}/cmaf/v1/live/browser`]);
  await sleepUntil(async () => {
    assert.equal(pub.exitCode, null, pub.log);
    return (await api('sessions')).some(n => n.meta.kind === 'cmaf_ingest_session' && n.snapshot.video_frames >= 40);
  }, 'CMAF video frames');

  page = await browser.newPage({ viewport: { width: 1500, height: 960 } });
  await page.addInitScript((httpBaseUrl) => {
    const send = window.fetch;
    window.mediaRequests = [];
    window.mediaEvents = new WeakMap();
    for (const type of ['playing', 'waiting', 'seeking', 'seeked', 'error']) {
      document.addEventListener(type, ({ target }) => {
        if (!(target instanceof HTMLVideoElement)) return;
        const events = window.mediaEvents.get(target) ?? [];
        events.push([type, target.currentTime, target.getVideoPlaybackQuality().totalVideoFrames]);
        if (events.length > 8) events.shift();
        window.mediaEvents.set(target, events);
      }, true);
    }
    window.fetch = (resource, init) => {
      const request = resource instanceof Request ? resource : null;
      const path = new URL(request?.url ?? resource, location.href).pathname;
      if (/^\/(dash|hls)\//.test(path)) {
        window.mediaRequests.push({ path, credentials: request?.credentials, redirect: request?.redirect });
      }
      return send.call(window, resource, init);
    };
    localStorage.setItem('yams_studio_targets_v1', JSON.stringify({
      activeId: 'test', targets: [{ id: 'test', name: 'Playback', httpBaseUrl }],
    }));
  }, base);
  page.on('pageerror', () => errors.push('page error'));
  observeMedia(page, base);
  if (process.env.STUDIO_PLAYBACK_TRACE) {
    page.on('requestfailed', req => console.log('Media request failed', req.resourceType()));
    page.on('response', res => {
      if (res.url().includes('/dash/')) console.log('DASH response', res.status());
    });
  }
  await page.goto(`${studio}/streams/live/browser`);
  const names = ['HTTP-fMP4', 'HLS', 'DASH', 'HTTP-FLV'];
  for (const name of names) {
    const play = page.getByRole('button', { name: `播放 ${name}`, exact: true });
    await play.waitFor();
    await play.click();
  }
  const playback = () => page.locator('video').evaluateAll(videos => videos.map(v => ({
    width: v.videoWidth, height: v.videoHeight, frames: v.getVideoPlaybackQuality().totalVideoFrames,
    time: v.currentTime, error: v.error?.code, url: !!(v.getAttribute('src') || v.srcObject),
  })).filter(v => v.url));
  const first = await sleepUntil(async () => {
    const snapshot = await playback();
    return snapshot.length === names.length && snapshot.every(v => v.frames > 5 && v.time > 0) && snapshot;
  }, 'browser frames', 30000);
  const next = await sleepUntil(async () => {
    assert.deepEqual(dashStatuses.filter(s => s.status >= 400), [], 'steady live playback must not emit DASH HTTP errors');
    const players = await playback();
    return players.length === names.length &&
      players.every((v, i) => v.frames >= first[i].frames + 35 && v.time >= first[i].time + 1.4) &&
      hasDashRefreshAndRollover() &&
      players;
  }, 'continuous decode across DASH refresh in all four views', 30000);
  for (const player of next) assert.deepEqual([player.width, player.height], [320, 180]);
  console.log('Decoded views', next.map(({ width, height, frames }) => [width, height, frames]));
  const sessions = await api('sessions');
  const progress = sessions.filter(n => ['httpflv_session', 'httpfmp4_session'].includes(n.meta.kind))
    .map(n => n.snapshot.delivery_stall);
  const center = (await api('streams'))[0].snapshot;
  console.log('Video progress', [center.ingest_stall, ...progress].map(s =>
    [s?.stall_count, s?.current_freeze_ms, s?.stall_ratio_60s]));
  assert.equal(progress.length, 2);
  for (const sample of [center.ingest_stall, ...progress]) {
    assert.ok(sample && sample.stall_ratio_60s < 0.5, 'healthy one-second fragments must not look continuously stalled');
  }
  const windows = sessions.filter(n => n.meta.kind === 'cmaf_packager_session' && n.lifecycle.state === 'active');
  assert.equal(windows.length, 1);
  const window = windows[0].snapshot;
  for (const key of ['hls', 'dash']) {
    assert.ok(window.delivery[key].body_bytes > 0);
    assert.ok(servedInstances.has(`${key}/${window.instance_id}`), `${key} served the active window`);
  }
  const firstInstanceId = window.instance_id;
  assert.ok(dashStatuses.some(s => s.asset === 'init' && s.status === 200), 'expected DASH 200 for init');
  for (const asset of ['manifest', 'segment']) {
    assert.ok(
      dashStatuses.filter(s => s.asset === asset && s.status === 200).length >= 2,
      `expected at least two DASH 200 responses for ${asset}`,
    );
  }
  assert.deepEqual(dashStatuses.filter(s => s.status >= 400), [], 'steady live playback must not emit DASH HTTP errors');
  const assets = await page.evaluate(() => window.mediaRequests);
  for (const key of ['hls', 'dash']) {
    const children = assets.filter(r => r.path.startsWith(`/${key}/`));
    assert.ok(children.some(r => r.path.endsWith('.m4s')), key + ' media uses the scoped loader');
    assert.ok(children.every(r => r.credentials === 'omit' && r.redirect === 'error'));
  }
  const subs = center.topology.subscribers;
  assert.deepEqual(subs.map(s => s.protocol).sort(), ['cmaf_packager', 'httpflv', 'httpfmp4']);
  if (process.env.STUDIO_SCREENSHOT) await page.screenshot({ path: process.env.STUDIO_SCREENSHOT });
  const stop = page.getByTitle('停止该路播放');
  assert.equal(await stop.count(), names.length);
  for (const _ of names) await stop.first().click();
  await sleepUntil(async () => (await api('streams'))[0].snapshot.topology.subscribers.every(
    s => s.protocol === 'cmaf_packager'), 'direct subscription cleanup');
  await sleepUntil(async () => !(await api('sessions')).some(
    n => n.meta.kind === 'cmaf_packager_session' && n.lifecycle.state === 'active',
  ), 'CMAF window idle expiry', 20000);
  for (const staleFile of ['init.mp4', 'seg_0.m4s', 'audio_init.mp4', 'video_init.mp4', 'audio_seg_0.m4s', 'video_seg_0.m4s']) {
    const staleRes = await fetch(`${base}/dash/v1/live/browser/instances/${firstInstanceId}/${staleFile}`);
    assert.equal(staleRes.status, 404, `retired DASH instance_id ${staleFile} must return HTTP 404`);
    await staleRes.body?.cancel();
  }
  await page.goto(`${studio}/compare?app=live&stream=browser&protocol=httpfmp4`);
  const slotA = page.getByLabel('槽位 A 协议');
  const slotB = page.getByLabel('槽位 B 协议');
  assert.equal(await slotA.inputValue(), 'httpfmp4');
  await slotB.selectOption('dash');
  transfers.manifests.length = transfers.media.length = 0;
  dashStatuses.length = 0;
  await page.getByRole('button', { name: '同步重连' }).click();
  await sleepUntil(async () => {
    const values = await playback();
    return values.length === 2 && values.every(v => v.width === 320 && v.frames > 5);
  }, 'two independent comparison slots', 30000);
  assert.equal(await page.getByRole('button', { name: '停止', exact: true }).count(), 2);
  if (process.env.STUDIO_SCREENSHOT) await page.screenshot({ path: process.env.STUDIO_SCREENSHOT + '.compare.png' });
  const second = (await playback())[1];
  await slotA.selectOption('hls');
  await sleepUntil(async () => {
    assert.deepEqual(dashStatuses.filter(s => s.status >= 400), [], 'comparison DASH playback must not emit HTTP errors');
    const views = await playback();
    return views.length === 1 &&
      views[0].time >= second.time + 1.4 &&
      views[0].frames >= second.frames + 35 &&
      hasDashRefreshAndRollover() &&
      !(await api('sessions')).some(n => n.meta.kind === 'httpfmp4_session');
  }, 'other slot keeps decoding across DASH refresh after releasing the replaced player', 30000);
  const recreatedWindows = (await api('sessions')).filter(
    n => n.meta.kind === 'cmaf_packager_session' && n.lifecycle.state === 'active',
  );
  assert.equal(recreatedWindows.length, 1);
  const recreatedId = recreatedWindows[0].snapshot.instance_id;
  assert.notEqual(recreatedId, firstInstanceId, 'reopening after idle expiry must create a new CMAF window instance');
  assert.ok(servedInstances.has(`dash/${recreatedId}`), 'DASH must serve the recreated window instance');
  const staleLiveRes = await fetch(`${base}/dash/v1/live/browser/instances/${firstInstanceId}/seg_0.m4s`);
  assert.equal(staleLiveRes.status, 404, 'stale DASH instance_id must still return HTTP 404 after recreation');
  await staleLiveRes.body?.cancel();
  assert.ok(dashStatuses.some(s => s.asset === 'init' && s.status === 200), 'expected comparison DASH 200 for init');
  for (const asset of ['manifest', 'segment']) {
    assert.ok(
      dashStatuses.filter(s => s.asset === asset && s.status === 200).length >= 2,
      `expected at least two comparison DASH 200 responses for ${asset}`,
    );
  }
  assert.deepEqual(dashStatuses.filter(s => s.status >= 400), [], 'comparison DASH playback must not emit HTTP errors');
  const metricsText = await (await fetch(`${base}/metrics`)).text();
  const dashMetricLines = metricsText.split('\n').filter(line => line.startsWith('yams_dash_requests_total{'));
  for (const [asset, stage, status] of [
    ['manifest', 'pre_bind', '200'],
    ['init', 'bound', '200'],
    ['segment', 'bound', '200'],
    ['segment', 'pre_bind', '404'],
  ]) {
    assert.ok(
      dashMetricLines.some(line =>
        line.includes(`asset="${asset}"`) &&
        line.includes(`stage="${stage}"`) &&
        line.includes(`status="${status}"`),
      ),
      `expected yams_dash_requests_total series (${asset}, ${stage}, ${status})`,
    );
  }
  for (const line of dashMetricLines) {
    assert.ok(!line.includes('browser'), 'DASH metric labels must stay bounded without stream names');
    assert.ok(!line.includes(firstInstanceId), 'DASH metric labels must not include instance IDs');
    assert.ok(!line.includes(recreatedId), 'DASH metric labels must not include recreated instance IDs');
  }
  await page.getByRole('button', { name: '停止', exact: true }).click();
  await sleepUntil(async () => !(await playback()).length, 'all slots stopped');
  console.log('Independent comparison slots, window recreation and cleanup passed');

  await page.goto(`${studio}/streams/live/browser`);
  await page.getByRole('button', { name: '播放 HLS-TS', exact: true }).click();
  await sleepUntil(async () => {
    const [v] = await playback();
    return v && v.width === 320 && v.height === 180 && v.frames > 35 && v.time > 1.4 && !v.error;
  }, 'HLS MPEG-TS browser playback', 30000);
  const tsRequests = await page.evaluate(() => window.mediaRequests.filter(r => r.path.startsWith('/hls/')));
  assert.ok(tsRequests.some(r => r.path.endsWith('/index-ts.m3u8')));
  assert.ok(tsRequests.some(r => r.path.endsWith('.ts')));
  assert.ok(tsRequests.every(r => r.credentials === 'omit' && r.redirect === 'error'));
  const tsWindow = (await api('sessions')).find(n => n.meta.kind === 'cmaf_packager_session' &&
    n.lifecycle.state === 'active' && n.snapshot.segment_format === 'mpegts');
  assert.ok(tsWindow && tsWindow.snapshot.delivery.hls.body_bytes > 0);
  assert.notEqual(tsWindow.snapshot.instance_id, recreatedId);
  await page.getByTitle('停止该路播放').click();
  await sleepUntil(async () => !(await playback()).length, 'HLS MPEG-TS stopped');
  console.log('HLS MPEG-TS H.264 and AAC browser playback passed');

  dashStatuses.length = 0;
  await page.goto(`${studio}/streams/live/browser`);
  await page.getByRole('button', { name: '播放 DASH ISO BMFF', exact: true }).click();
  await sleepUntil(async () => {
    const [v] = await playback();
    return v && v.width === 320 && v.height === 180 && v.frames > 35 && v.time > 1.4 && !v.error &&
      hasDashRefreshAndRollover();
  }, 'DASH ISO BMFF browser playback across complete segments', 30000);
  const isoRequests = await page.evaluate(() => window.mediaRequests.filter(r => r.path.startsWith('/dash/')));
  assert.ok(isoRequests.some(r => r.path.endsWith('/manifest-isoff.mpd')));
  assert.ok(isoRequests.every(r => r.path.endsWith('/manifest-isoff.mpd') || r.path.includes('/isoff_')));
  assert.ok(isoRequests.every(r => r.credentials === 'omit' && r.redirect === 'error'));
  assert.deepEqual(dashStatuses.filter(s => s.status >= 400), []);
  const isoWindow = (await api('sessions')).find(n => n.meta.kind === 'cmaf_packager_session' &&
    n.lifecycle.state === 'active' && n.snapshot.segment_format === 'dash-isoff');
  assert.ok(isoWindow && isoWindow.snapshot.delivery.dash.body_bytes > 0);
  assert.equal(isoWindow.snapshot.delivery.hls.body_bytes, 0);
  assert.notEqual(isoWindow.snapshot.instance_id, recreatedId);
  assert.notEqual(isoWindow.snapshot.instance_id, tsWindow.snapshot.instance_id);
  assert.ok(servedInstances.has(`dash/${isoWindow.snapshot.instance_id}`));
  await page.getByTitle('停止该路播放').click();
  await sleepUntil(async () => !(await playback()).length, 'DASH ISO BMFF stopped');
  console.log('DASH ISO BMFF H.264 and AAC browser playback passed');

  await page.goto(`${studio}/compare?app=live&stream=browser&protocol=httpfmp4&tracks=audio`);
  await page.getByRole('button', { name: '连接', exact: true }).first().click();
  await sleepUntil(async () => {
    const [v] = await playback();
    return v && v.time > 0.5 && !v.width && !v.error;
  }, 'audio-only presentation');
  const audio = (await api('sessions')).find(n => n.meta.kind === 'httpfmp4_session');
  assert.ok(audio && !audio.snapshot.delivery_stall, 'audio must not expose a video stall ratio');
  await page.getByText(/音频起播/).first().waitFor();
  await page.getByRole('button', { name: '停止', exact: true }).click();
  console.log('Audio-only playback passed');

  // Requires FFmpeg with libmp3lame and a browser with MPEG audio MSE support.
  // An audio-only presentation cannot progress on decoded video alone.
  if (process.argv.includes('--mp3')) {
    const mp3 = start('ffmpeg', [
      '-hide_banner', '-loglevel', 'error', '-re', '-f', 'lavfi', '-i', 'sine=frequency=800:sample_rate=44100',
      '-vn', '-c:a', 'libmp3lame', '-ar', '44100', '-ac', '2', '-b:a', '128k', '-f', 'flv',
      `rtmp://127.0.0.1:${ports[kinds.indexOf('rtmp')]}/live/tsmp3`,
    ]);
    await sleepUntil(async () => {
      assert.equal(mp3.exitCode, null, mp3.log);
      return (await api('streams')).some(({ snapshot: s }) =>
        s.app === 'live' && s.stream_name === 'tsmp3' && s.audio_frames_total > 0 && s.video_frames_total === 0);
    }, 'MP3 publication');
    await page.goto(`${studio}/compare?app=live&stream=tsmp3&protocol=hls-ts&tracks=audio`);
    await page.getByRole('button', { name: '连接', exact: true }).first().click();
    const audioStart = await sleepUntil(async () => {
      const [v] = await playback();
      return v && !v.width && !v.error && v.time > 0 && v.time;
    }, 'HLS MPEG-TS MP3 start', 30000);
    const audioTime = await sleepUntil(async () => {
      const [v] = await playback();
      return v && !v.width && !v.error && v.time >= audioStart + 1.4 && v.time;
    }, 'HLS MPEG-TS MP3 audio progress', 10000);
    const requests = await page.evaluate(() => window.mediaRequests.filter(r => r.path.startsWith('/hls/v1/live/tsmp3/')));
    assert.ok(requests.some(r => r.path.endsWith('/index-ts.m3u8')));
    assert.ok(requests.some(r => r.path.endsWith('.ts')));
    assert.ok(requests.every(r => r.credentials === 'omit' && r.redirect === 'error'));
    await page.getByRole('button', { name: '停止', exact: true }).click();
    console.log('HLS MPEG-TS MP3 audio-only playback passed', audioStart, audioTime);

    await page.goto(`${studio}/compare?app=live&stream=tsmp3&protocol=dash-isoff&tracks=audio`);
    const supported = await page.evaluate(() => MediaSource.isTypeSupported('audio/mp4; codecs="mp4a.6b"'));
    if (supported) {
      await page.getByRole('button', { name: '连接', exact: true }).first().click();
      const start = await sleepUntil(async () => {
        const [v] = await playback();
        return v && !v.width && !v.error && v.time > 0 && v.time;
      }, 'DASH ISO BMFF MP3 audio-only start', 30000);
      await sleepUntil(async () => {
        const [v] = await playback();
        return v && !v.width && !v.error && v.time >= start + 1.4;
      }, 'DASH ISO BMFF MP3 audio progress', 10000);
      await page.getByRole('button', { name: '停止', exact: true }).click();
      console.log('DASH ISO BMFF MP3 audio-only playback passed');
    } else {
      await page.getByText(/DASH ISO BMFF.*MP3.*HLS-TS/).first().waitFor();
      assert.ok(await page.getByRole('button', { name: '轨道不兼容', exact: true }).first().isDisabled());
      assert.deepEqual(await playback(), []);
      console.log('DASH ISO BMFF MP3 unavailable in this browser, HLS-TS alternative shown');
    }
    await page.goto(`${studio}/streams/live/tsmp3`);
    await page.getByRole('button', { name: '推流 / 拉流', exact: true }).click();
    await page.getByRole('button', { name: '命令行 / OBS', exact: true }).click();
    await page.getByLabel('协议与方式').selectOption('dash-isoff_play');
    await page.locator('pre').filter({ hasText: /ffplay .*\/live\/tsmp3\/manifest-isoff\.mpd\?tracks=auto/ }).waitFor();
    await page.getByText(/需要支持 DASH 解复用的 ffplay/).waitFor();
    await page.getByLabel('协议与方式').selectOption('dash_play');
    await page.getByRole('alert').filter({ hasText: /CMAF.*不支持 MP3/ }).waitFor();
    console.log('DASH ISO BMFF ffplay command generation and CMAF MP3 rejection passed');
  }

  const file = join(temp, 'upload.mp4');
  const fixture = start('ffmpeg', [...encoder.filter(a => a !== '-re'), '-t', '2', file]);
  assert.equal((await once(fixture, 'exit'))[0], 0, fixture.log);
  await page.goto(`${studio}/streams/live/rejected`);
  await page.getByRole('button', { name: 'CMAF 推流' }).click();
  await page.getByLabel('CMAF 分片文件').setInputFiles({
    name: 'missing-init.mp4', mimeType: 'video/mp4', buffer: Buffer.from('\0\0\0\x08moof'),
  });
  await page.getByRole('button', { name: '开始上传' }).click();
  await page.getByText(/服务端未确认上传 \(HTTP 400\)/).waitFor();
  assert.equal(await page.getByText(/服务端已确认接收/).count(), 0);
  console.log('Invalid CMAF POST rejected');

  await page.goto(`${studio}/streams/live/upload`);
  await page.getByRole('button', { name: 'CMAF 推流' }).click();
  await page.getByLabel('CMAF 上传方式').selectOption('PUT');
  await page.getByLabel('CMAF 分片文件').setInputFiles(file);
  await page.getByRole('button', { name: '开始上传' }).click();
  await page.getByText(/服务端已确认接收/).waitFor();
  const uploaded = await sleepUntil(async () => (await api('sessions?include_closed=true')).find(n =>
    n.meta.kind === 'cmaf_ingest_session' && n.snapshot.stream_id === 'live/upload' && n.lifecycle.state !== 'active'
  ), 'archived browser ingest');
  assert.equal(uploaded.snapshot.video_frames, 50);
  assert.ok(uploaded.snapshot.audio_frames > 0 && uploaded.snapshot.publication_id);
  console.log('Browser PUT and archived media', uploaded.snapshot.video_frames, uploaded.snapshot.audio_frames);
  // A poll can discover the publication while the uploader still awaits its
  // response. Automatic inspection must not unmount it and cancel the upload.
  await page.waitForResponse(r => r.url().startsWith(base + '/rest/v1/streams?'));
  await page.getByText(/服务端已确认接收/).waitFor({ timeout: 2500 });
  await page.getByRole('button', { name: '查看流详情' }).click();
  await page.getByText(/服务端已确认接收/).waitFor({ state: 'hidden', timeout: 2500 });
  await page.goto(`${studio}/history?tab=closed&instance=${encodeURIComponent(uploaded.meta.instance_id)}`);
  await page.getByText(uploaded.snapshot.publication_id, { exact: true }).first().waitFor();
  await page.goto(`${studio}/history?tab=closed&instance=obsolete.999`);
  await page.getByText('该归档实例不存在或已过期').waitFor();
  assert.equal(await page.getByText(uploaded.snapshot.publication_id, { exact: true }).count(), 0);
  console.log('Exact archive and expired instance passed');
  assert.deepEqual(errors, []);
  await page.close();
  page = undefined;
  if (pages) await testHostedStudio(browser, base, api, sleepUntil);
}

try {
  await run();
} catch (err) {
  if (page) {
    const videos = await page.locator('video').evaluateAll(elements => {
      const ranges = value => Array.from({ length: Math.min(value.length, 8) }, (_, i) => [value.start(i), value.end(i)]);
      return elements.slice(0, 8).map((v, index) => ({
        index, width: v.videoWidth, time: v.currentTime, frames: v.getVideoPlaybackQuality().totalVideoFrames,
        error: v.error?.code, paused: v.paused, ready: v.readyState, seeking: v.seeking,
        buffered: ranges(v.buffered), seekable: ranges(v.seekable), events: window.mediaEvents?.get(v),
      }));
    }).catch(() => 'Video state unavailable');
    // Node's default object formatting collapses nested time ranges to [Array].
    console.error('Playback failure', JSON.stringify({
      pageErrors: errors.length,
      dashErrors: dashStatuses.filter(s => s.status >= 400),
      transfers,
      videos,
    }));
    if (process.env.STUDIO_SCREENSHOT) {
      await page.screenshot({ path: process.env.STUDIO_SCREENSHOT }).catch(() => {});
    }
  }
  if (err instanceof BrowserCheckError) {
    console.error(err.message);
    process.exitCode = 1;
  } else {
    for (const child of children) if (child.log) console.error(child.log);
    throw err;
  }
} finally {
  for (const child of children.reverse()) {
    if (child.exitCode !== null || child.signalCode !== null) continue;
    const ended = once(child, 'exit');
    child.kill('SIGINT');
    const timer = setTimeout(() => child.kill('SIGKILL'), 3000);
    await ended;
    clearTimeout(timer);
  }
  await browser?.close();
  await site?.close();
  await rm(temp, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
