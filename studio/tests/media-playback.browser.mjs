// Exercise the production bundle against local YAMS and a real H.264/AAC publisher.
// Run after building yam_server and Studio. No external media or management token.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { chromium } from 'playwright';
import { preview } from 'vite';
import { pagesOrigin, testHostedStudio } from './hosted-studio.browser.mjs';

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
function start(bin, args) {
  const proc = spawn(bin, args, { cwd: temp, stdio: ['ignore', 'ignore', 'pipe'] });
  proc.stderr.setEncoding('utf8');
  proc.stderr.on('data', text => { proc.log = ((proc.log ?? '') + text).slice(-1200); });
  children.push(proc);
  return proc;
}

let browser, site, page;
const errors = [];
const requests = [];
try {
  const kinds = ['http', 'rtmp', 'rtsp', 'webrtc', 'moq'];
  const ports = await unusedPorts(kinds.length);
  const base = `http://127.0.0.1:${ports[0]}`;
  const api = async (key, signal) => (await fetch(`${base}/rest/v1/${key}`, { signal })).json();
  site = await preview({ preview: { host: '127.0.0.1', port: 0 }, logLevel: 'error' });
  const studio = `http://127.0.0.1:${site.httpServer.address().port}`;
  const server = start(resolve(process.env.YAM_SERVER ?? '../target/debug/yam_server'), [
    '-c', resolve('../config/config.example.ini'), '--log-level', 'warn', '--log-dir', temp,
    '--local-browser-origins', `${studio},${pagesOrigin}`,
    '--otlp-enable', 'false', ...kinds.flatMap((kind, index) => [`--${kind}-port`, String(ports[index])]),
  ]);
  const info = await sleepUntil(() => {
    assert.equal(server.exitCode, null, server.log);
    return api('server-info').catch(() => null);
  }, 'HTTP discovery');

  for (const proto of ['httpflv', 'httpfmp4', 'hls', 'dash']) assert.ok(info.http_media.playback.includes(proto));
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

  browser = await chromium.launch({ executablePath: process.env.STUDIO_CHROME, channel: process.env.STUDIO_CHROME_CHANNEL });
  page = await browser.newPage({ viewport: { width: 1500, height: 960 } });
  await page.addInitScript((httpBaseUrl) => {
    const send = window.fetch;
    window.mediaRequests = [];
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
  page.on('response', res => {
    if (res.url().startsWith(base) && !res.url().includes('/rest/')) {
      requests.push([res.status(), new URL(res.url()).pathname]);
    }
  });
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
    const players = await playback();
    return players.length === names.length && players.every((v, i) =>
      v.frames > first[i].frames + 10 && v.time > first[i].time + 0.5) && players;
  }, 'continuous decode in all four views');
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
    assert.ok(requests.some(([status, path]) => status === 200 && path.includes(`/${key}/`) &&
      path.includes(`/instances/${window.instance_id}/`)));
  }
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
  await page.goto(`${studio}/compare?app=live&stream=browser&protocol=httpfmp4`);
  const slotA = page.getByLabel('槽位 A 协议');
  const slotB = page.getByLabel('槽位 B 协议');
  assert.equal(await slotA.inputValue(), 'httpfmp4');
  await slotB.selectOption('dash');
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
    const views = await playback();
    return views.length === 1 && views[0].time > second.time && views[0].frames > second.frames &&
      !(await api('sessions')).some(n => n.meta.kind === 'httpfmp4_session');
  }, 'other slot keeps decoding after releasing the replaced player');
  await page.getByRole('button', { name: '停止', exact: true }).click();
  await sleepUntil(async () => !(await playback()).length, 'all slots stopped');
  console.log('Independent comparison slots and cleanup passed');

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
  if (process.argv.includes('--pages')) await testHostedStudio(browser, base, api, sleepUntil);
} catch (err) {
  if (page) {
    console.error('Page errors', errors.slice(0, 4));
    console.error('Recent media responses', requests.slice(-12).map(([status, path]) =>
      [status, ['hls', 'dash', 'cmaf', 'httpflv', 'httpfmp4'].find(kind => path.startsWith('/' + kind + '/')) ?? 'other']));
    console.error(await page.locator('video').evaluateAll(vs => vs.slice(0, 8).map(v => [
      v.videoWidth, v.currentTime, v.getVideoPlaybackQuality().totalVideoFrames, v.error?.code,
      { paused: v.paused, ready: v.readyState, seeking: v.seeking,
        ranges: Array.from({ length: Math.min(v.buffered.length, 8) }, (_, i) => [v.buffered.start(i), v.buffered.end(i)]) },
    ])).catch(() => 'Video state unavailable'));
    if (process.env.STUDIO_SCREENSHOT) {
      await page.screenshot({ path: process.env.STUDIO_SCREENSHOT }).catch(() => {});
    }
  }
  for (const child of children) if (child.log) console.error(child.log);
  throw err;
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
  await rm(temp, { recursive: true, force: true });
}
