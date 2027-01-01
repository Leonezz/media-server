// Serve the actual Pages artifact under the production HTTPS origin in an
// isolated browser. Only static assets are intercepted. The API and live media
// go over the network to the real, separately bound, loopback yam_server.
import assert from 'node:assert/strict';
import { join } from 'node:path';
import { chromium } from 'playwright';
import { setTimeout as delay } from 'node:timers/promises';
import messages from '../src/core/media/media-error.zh-CN.json' with { type: 'json' };

export const pagesOrigin = 'https://yams.zhuwenq.cc';

// Playwright includes the command line, paths and browser stderr in a launch
// error. Only report the child process status, including Windows DWORDs.
export function browserLaunchDetail(error) {
  const message = typeof error?.message === 'string' ? error.message : '';
  if (message.includes('Host system is missing dependencies to run browsers')) return 'missing host dependencies';
  const status = message.match(/<process did exit: exitCode=(-?\d{1,10}|null), signal=(SIG[A-Z]{2,8}|null)>/);
  if (status) {
    const code = Number(status[1]);
    if (code >= -0x80000000 && code <= 0xffffffff) return 'exitCode=' + code;
    if (status[1] === 'null' && status[2] !== 'null') return 'terminated by signal';
  }
  return 'check browser installation and dependencies';
}

function moqEndpoint(base, moq) {
  assert.ok(moq?.enabled && moq.cert_sha256_hashes?.length, 'MoQ endpoint and certificate pins required');
  assert.ok(moq.cert_sha256_hashes.every(pin => /^[0-9a-f]{64}$/i.test(pin)), 'Invalid MoQ certificate pin');
  const endpoint = new URL(moq.webtransport_path, base);
  endpoint.protocol = 'https:';
  endpoint.port = String(moq.port);
  return endpoint;
}

// The native ready/closed promises reveal neither QUIC close details nor an
// HTTP error status. Use only the selected protocol or a fixed failure label.
export async function probeMoqHandshake(page, base, moq, protocols = ['moqt-23']) {
  const endpoint = moqEndpoint(base, moq);
  return page.evaluate(async ({ url, hashes, protocols }) => {
    if (!globalThis.isSecureContext) return 'insecure context';
    if (typeof globalThis.WebTransport !== 'function') return 'missing WebTransport constructor';
    if (!WebTransport.prototype || !('protocol' in WebTransport.prototype)) return 'missing WebTransport.protocol';
    const serverCertificateHashes = hashes.map(hex => ({
      algorithm: 'sha-256', value: Uint8Array.from(hex.match(/../g), pair => parseInt(pair, 16)),
    }));
    let transport;
    try {
      transport = new WebTransport(url, { serverCertificateHashes, protocols, requireUnreliable: true });
    } catch {
      return 'construction failed';
    }
    try {
      return await Promise.race([
        transport.ready.then(() => transport.protocol === 'moqt-23' ? 'moqt-23' : 'mismatch', () => 'rejected'),
        transport.closed.then(() => 'rejected', () => 'rejected'),
        new Promise(resolve => setTimeout(() => resolve('CONNECT timeout'), 10000)),
      ]);
    } finally {
      transport.close();
    }
  }, { url: endpoint.href, hashes: moq.cert_sha256_hashes, protocols });
}

async function checkMobileLayout(page) {
  const original = page.viewportSize();
  for (const width of [320, 390]) {
    await page.setViewportSize({ width, height: 844 });
    const layout = await page.evaluate(async () => {
      document.querySelector('#server').scrollIntoView({ behavior: 'instant' });
      await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      const boxes = selector => [...document.querySelectorAll(selector)].map(node => node.getBoundingClientRect());
      const links = boxes('.tool-links a, #probe-tui .text-link, #analyzer-film .text-link');
      const buttons = boxes('#egress button');
      const dots = boxes('.circuit .outgoing .terminal-dot');
      const center = box => box.y + box.height / 2;
      return {
        fits: document.documentElement.scrollWidth <= innerWidth,
        linkCount: links.length,
        links: links.every(box => box.height >= 44),
        spaced: buttons.length > 0 && buttons.every((box, i) =>
          box.height >= 24 && (i === 0 || box.top >= buttons[i - 1].bottom)),
        aligned: dots.length === buttons.length && buttons.every((box, i) => Math.abs(center(box) - center(dots[i])) < 1),
      };
    });
    assert.deepEqual(layout, { fits: true, linkCount: 6, links: true, spaced: true, aligned: true },
      `Mobile layout at ${width}px`);
  }
  await page.setViewportSize(original);
}

const site = pagesOrigin + '/media-server/';

function servePage(route) {
  const path = new URL(route.request().url()).pathname.slice('/media-server/'.length);
  return route.fulfill({ path: join('dist/pages', path, path.endsWith('/') || path === '' ? 'index.html' : '') });
}

// Separate browser contexts keep the publisher's local preview and its audio
// graph out of the measurements. Only the built Pages assets are intercepted.
async function connectStudio(page, base, hash, localOrigin) {
  if (!localOrigin) {
    await page.context().grantPermissions(['local-network-access'], { origin: pagesOrigin });
    await page.route(site + '**', servePage);
  }
  await page.goto((localOrigin ? localOrigin + '/' : site) + 'studio/' + hash);
  const missing = await page.evaluate(() => {
    const missing = ['WebTransport', 'AudioContext', 'AudioEncoder', 'AudioDecoder', 'VideoEncoder', 'VideoDecoder']
      .filter(name => typeof globalThis[name] !== 'function');
    if (typeof MediaStreamTrackProcessor !== 'function' && !(typeof AudioWorkletNode === 'function' &&
        typeof AudioData === 'function' && typeof AudioContext === 'function' && 'audioWorklet' in AudioContext.prototype)) {
      missing.push('audio track capture');
    }
    return missing;
  });
  assert.deepEqual(missing, [], 'Browser must support live MoQ capture and decoding');
  await page.locator('#server-origin').fill(base);
  await page.getByRole('button', { name: '连接服务器' }).click();
  await page.locator('#server-origin').waitFor({ state: 'hidden' });
}

const moqFailures = Object.entries(messages).filter(([key]) =>
  /^(moq|track|webTransport|audioEncoding|videoEncoding|publish$|playback$|autoplay$)/.test(key));

async function liveTracks(page) {
  return page.waitForFunction(failures => {
    for (const video of document.querySelectorAll('video')) {
      const stream = video.srcObject;
      if (stream instanceof MediaStream && stream.getAudioTracks().length && stream.getVideoTracks().length &&
          stream.getTracks().every(track => track.readyState === 'live')) {
        // Keep the original tracks to check stop even after srcObject is cleared.
        return stream.getTracks();
      }
    }
    const text = document.body.textContent;
    const failure = failures.find(([, message]) => text.includes(message));
    if (failure) throw new Error('Studio MoQ failure: ' + failure[0]);
    return false;
  }, moqFailures, { polling: 100 });
}

// The player creates an initially black canvas and an audio destination even
// before the first decoded samples. Look for the test source's actual bars and
// 1 kHz sync tone on the received stream, with no connection to the speakers.
async function measureMoqOutput(tracks) {
  return tracks.evaluate(async tracks => {
    const video = [...document.querySelectorAll('video')].find(v => v.srcObject?.getTracks().includes(tracks[0]));
    if (!video) throw new Error('Studio MoQ player detached before the decoded media check');
    const audio = new AudioContext({ sampleRate: 48000 });
    const source = audio.createMediaStreamSource(video.srcObject);
    const analyser = audio.createAnalyser();
    analyser.smoothingTimeConstant = 0;
    analyser.fftSize = 4096;
    source.connect(analyser);
    const spectrum = new Float32Array(analyser.frequencyBinCount);
    const canvas = document.createElement('canvas');
    canvas.width = 70;
    canvas.height = 2;
    const ctx = canvas.getContext('2d', { willReadFrequently: true });
    const start = video.currentTime;
    const sample = { frames: 0, elapsed: 0, bars: false, motion: false, tone: false, playing: false };
    let firstSweep;
    let callback;
    const presented = () => {
      sample.frames++;
      callback = video.requestVideoFrameCallback(presented);
    };
    const end = performance.now() + 12000;
    try {
      callback = video.requestVideoFrameCallback(presented);
      void audio.resume().catch(() => {});
      while (performance.now() < end && tracks.every(track => track.readyState === 'live')) {
        if (video.error || !video.srcObject) break;
        sample.elapsed = video.currentTime - start;
        sample.playing = !video.paused && video.readyState >= 2 && video.videoWidth === 640 && video.videoHeight === 360;
        if (sample.playing && !sample.bars) {
          ctx.drawImage(video, 0, 54, 640, 1, 0, 0, 7, 1);
          const pixels = ctx.getImageData(0, 0, 7, 1).data;
          sample.bars = pixels[4] > 150 && pixels[5] > 125 && pixels[6] < 100 &&
            pixels[8] < 130 && pixels[9] > 125 && pixels[10] > 140;
        }
        if (sample.playing && !sample.motion) {
          // The cyan strip sweeps across the dark lower band of the 360p
          // source. Re-presenting a single decoded frame cannot move it.
          ctx.drawImage(video, 0, 278, 640, 1, 0, 1, canvas.width, 1);
          const pixels = ctx.getImageData(0, 1, canvas.width, 1).data;
          for (let i = 0; i < pixels.length; i += 4) {
            if (pixels[i] < 120 && pixels[i + 1] > 120 && pixels[i + 2] > 150) {
              firstSweep ??= i / 4;
              sample.motion = Math.abs(i / 4 - firstSweep) >= 4;
              break;
            }
          }
        }
        if (!sample.tone && audio.state === 'running') {
          analyser.getFloatFrequencyData(spectrum);
          const peak = spectrum.reduce((best, value, i) => value > spectrum[best] ? i : best, 0);
          const hz = peak * audio.sampleRate / analyser.fftSize;
          sample.tone = spectrum[peak] > -55 && Math.abs(hz - 1000) < 60;
        }
        if (sample.playing && sample.bars && sample.motion && sample.tone && sample.frames > 5 && sample.elapsed > .4) break;
        await new Promise(resolve => setTimeout(resolve, 20));
      }
      return sample;
    } finally {
      if (callback !== undefined) video.cancelVideoFrameCallback(callback);
      source.disconnect();
      await audio.close();
    }
  });
}

// STUDIO_CHROME_CHANNEL=chrome npm --prefix studio run test:browser -- --moq
export async function testHostedMoq(browser, base, api, sleepUntil, localOrigin) {
  // The bundled Firefox advertises H.264 encoding but its encoder can
  // reject the first frame. Exercise a fixed, explicit codec per engine.
  const videoCodec = browser.browserType().name() === 'firefox' ? 'vp8' : 'h264';
  const videoFormat = videoCodec === 'vp8' ? /^vp8$/ : /^avc1\.[0-9a-f]{6}$/;
  const key = 'live/moq_browser';
  const stream = async () => (await api('streams')).find(n =>
    n.meta.key === key && n.lifecycle.state === 'active')?.snapshot;
  const sessions = async () => (await api('sessions')).filter(n =>
    n.meta.kind === 'moq_session' && n.lifecycle.state === 'active' && n.snapshot.stream_id === key
  ).map(n => n.snapshot);
  const ready = (s, role) => s.role === role && s.control.setup_completed &&
    s.transport.underlay === 'webtransport' && s.transport.alpn === 'h3' &&
    s.transport.negotiated_version === 'draft-ietf-moq-transport-23' &&
    ['catalog', 'video', 'audio'].every(name => s.tracks.some(t =>
      t.name === name && t.direction === (role === 'publish' ? 'inbound' : 'outbound') &&
      t.objects_total > 0 && t.bytes_total > 0)) &&
    (role !== 'publish' || (s.tracks.some(t => t.name === 'video' && videoFormat.test(t.codec)) &&
      s.tracks.some(t => t.name === 'audio' && t.codec === 'opus')));
  const stopped = tracks => tracks.evaluate(list => list.every(track => track.readyState === 'ended'));
  const publisher = await browser.newPage({ viewport: { width: 1440, height: 940 } });
  const subscriber = await browser.newPage({ viewport: { width: 1440, height: 940 } });
  let lastProgress;
  let errors = 0;
  for (const page of [publisher, subscriber]) page.on('pageerror', () => { errors++; });
  try {
    await Promise.all([
      connectStudio(publisher, base, '#/', localOrigin),
      connectStudio(subscriber, base, '#/streams/' + key, localOrigin),
    ]);
    await publisher.bringToFront();
    await publisher.getByRole('button', { name: '推流 / 拉流', exact: true }).click();
    const dialog = publisher.getByRole('dialog');
    await dialog.getByRole('button', { name: 'MoQ 推流', exact: true }).click();
    await dialog.getByRole('button', { name: /测试源/ }).click();
    await dialog.getByRole('textbox').nth(1).fill('moq_browser');
    await dialog.locator('select:has(option[value="360p15"])').selectOption('360p15');
    const start = dialog.getByRole('button', { name: '开始 MoQ 推流', exact: true });
    await start.waitFor();
    const video = dialog.locator('select:has(option[value="h264"])');
    const defaultVideo = await video.inputValue();
    const avcAvailable = await video.locator('option[value="h264"]').isEnabled();
    assert.equal(defaultVideo, avcAvailable ? 'h264' : 'vp8', 'Use the first available encoder');
    assert.ok(await video.locator('option[value="' + videoCodec + '"]').isEnabled(), 'Required ' + videoCodec + ' encoder');
    // A bitrate change starts a fresh probe. A hand-picked codec must
    // survive the result even if the preferred H.264 encoder also works.
    const manual = await video.locator('option[value="vp8"]').isEnabled() ? 'vp8' : videoCodec;
    await video.selectOption(manual);
    await dialog.locator('select:has(option[value="6000"])').selectOption('1000');
    await start.waitFor();
    assert.equal(await video.inputValue(), manual, 'Preserve an explicit video selection');
    if (manual !== videoCodec) await video.selectOption(videoCodec);
    assert.equal(await dialog.locator('select:has(option[value="opus"])').inputValue(), 'opus');
    await start.click();
    const local = await liveTracks(publisher);
    await sleepUntil(async () => {
      const [snapshot, active] = await Promise.all([stream(), sessions()]);
      if (snapshot) lastProgress = {
        video: snapshot.video_frames_total,
        audio: snapshot.audio_frames_total,
        keyframe: Number.isFinite(snapshot.first_keyframe_ms),
        tracks: active.find(s => s.role === 'publish')?.tracks.map(t => ({
          name: ['catalog', 'video', 'audio'].includes(t.name) ? t.name : 'other',
          codec: t.codec === 'opus' || videoFormat.test(t.codec) ? t.codec : undefined,
          objects: t.objects_total,
        })),
      };
      return snapshot?.video_frames_total > 5 && snapshot.audio_frames_total > 5 &&
        Number.isFinite(snapshot.first_keyframe_ms) && active.some(s => ready(s, 'publish'));
    }, 'MOQT-23 publication, catalog, ' + videoCodec + ' and Opus');

    await checkOtherPublishTab(dialog, 'MoQ', 'WHIP');
    await dialog.getByRole('button', { name: 'MoQ 推流', exact: true }).click();
    await subscriber.bringToFront();
    await subscriber.getByRole('button', { name: '播放 MoQ', exact: true }).click();
    const remote = await liveTracks(subscriber);
    const output = await measureMoqOutput(remote);
    assert.ok(output.playing && output.bars && output.motion && output.tone && output.frames > 5 && output.elapsed > .4,
      'Expected moving color bars and decoded Opus sync tone: ' + JSON.stringify(output));
    await sleepUntil(async () => {
      const active = await sessions();
      return active.length === 2 && active.some(s => ready(s, 'publish')) && active.some(s => ready(s, 'play'));
    }, 'simultaneous MOQT-23 publisher and player');

    await subscriber.getByTitle('停止该路播放').click();
    await sleepUntil(async () => {
      const active = await sessions();
      return active.length === 1 && ready(active[0], 'publish') && await stopped(remote) &&
        (await stream())?.topology.subscribers.length === 0;
    }, 'subscriber tracks and server subscription released before publisher');
    await dialog.getByRole('button', { name: '停止 MoQ 推流' }).click();
    await sleepUntil(async () => await stopped(local) && !(await stream()) && !(await sessions()).length,
      'publisher tracks, publication and MOQT sessions released');
    assert.equal(errors, 0, 'unexpected page errors');
    console.log(browser.browserType().name(), browser.version(), 'Studio moqt-23 publish/play/stop passed',
      { defaultVideo, videoCodec, ...output });
  } catch (error) {
    // Emit known issue names only. Browser errors and DOM text can contain URLs.
    const issue = page => page.evaluate(failures =>
      failures.find(([, text]) => document.body.textContent.includes(text))?.[0], moqFailures).catch(() => 'unavailable');
    const [publish, play] = await Promise.all([issue(publisher), issue(subscriber)]);
    console.error('Studio MoQ failure', JSON.stringify({ errors, publish, play, lastProgress }));
    throw error;
  } finally {
    await Promise.all([subscriber.close(), publisher.close()]);
  }
}

// The media checks can run before all native installers have landed. Run the
// same navigation checks again against the final, non-empty release catalog.
if (process.argv.includes('--downloads')) {
  const browser = await chromium.launch({ executablePath: process.env.STUDIO_CHROME, channel: process.env.STUDIO_CHROME_CHANNEL });
  try {
    const page = await browser.newPage();
    await page.route('**/*', route => route.request().url().startsWith(site) ? servePage(route) : route.abort());
    await checkToolSelection(page, true);
    await checkAnalyzerPage(page);
  } finally {
    await browser.close();
  }
}

async function checkAnalyzerPage(page) {
  await page.goto(site);
  await page.locator('.trace-sample').click();
  await page.waitForURL(site + '#analyzer');
  await page.locator('.languages summary').click();
  await page.locator('.languages a[hreflang="en"]').click();
  await page.waitForURL(site + 'en/#analyzer');
  const video = page.locator('#analyzer-film video');
  const recording = page.locator('#analyzer-three-platforms video');
  assert.equal(await video.evaluate(v => v.readyState), 0);
  assert.equal(await recording.evaluate(v => v.readyState), 0);
  const tabs = page.locator('#analyzer').getByRole('tab');
  assert.equal(await tabs.count(), 7);
  await video.evaluate(v => { v.muted = true; });
  await page.locator('#analyzer-film .play').click();
  await page.waitForFunction(() => document.querySelector('#analyzer-film video').currentTime > 0);
  assert.deepEqual(await video.evaluate(v => [v.duration, v.videoWidth, v.controls]), [36, 1440, true]);
  await page.locator('#analyzer-film a[href="#analyzer-reference"]').click();
  await page.locator('#analyzer-reference').waitFor();
  assert.equal(await video.evaluate(v => v.paused), true);
  await page.locator('#tab-reference').focus();
  await page.keyboard.press('ArrowLeft');
  await page.waitForURL(site + 'en/#analyzer-three-platforms');
  await recording.evaluate(v => { v.muted = true; });
  await page.locator('#analyzer-three-platforms .play').click();
  await page.waitForFunction(() => document.querySelector('#analyzer-three-platforms video').currentTime > 0);
  assert.deepEqual(await recording.evaluate(v => [v.duration, v.videoWidth, v.controls]), [48, 2560, true]);
  await page.locator('#tab-three-platforms').focus();
  await page.keyboard.press('Home');
  assert.equal(await recording.evaluate(v => v.paused), true);
  assert.equal(await page.locator('#analyzer figure:visible').getAttribute('id'), 'analyzer-film');
  await page.keyboard.press('ArrowLeft');
  assert.equal(await page.locator('#analyzer figure:visible').getAttribute('id'), 'analyzer-export');
  for (const tab of (await tabs.all()).slice(2)) {
    await tab.click();
    const id = await tab.getAttribute('aria-controls');
    const panel = page.locator('#analyzer figure:visible');
    assert.equal(await panel.getAttribute('id'), id);
    assert.equal(page.url(), site + 'en/#' + id);
    await panel.locator('img').evaluate(img => img.decode());
  }
  await page.locator('.languages summary').click();
  await page.locator('.languages [lang="zh-CN"]').click();
  await page.waitForURL(site + '#analyzer-export');
  await page.locator('#analyzer-export').waitFor();
  for (const [oldURL, target] of [['analyzer/', '#analyzer'], ['analyzer/#explore', '#analyzer-reference'],
    ['analyzer/#three-platforms', '#analyzer-three-platforms'],
    ['en/analyzer/#audio', 'en/#analyzer-audio'], ['en/analyzer/#press', 'en/#analyzer-press']]) {
    await page.goto(site + oldURL);
    await page.waitForURL(site + target);
    await page.locator(target.slice(target.indexOf('#'))).waitFor();
  }
  await page.locator('#analyzer-press[open] a[download]').first().waitFor();
  await page.locator('#analyzer a.primary[href="#download-analyzer"]').click();
  await page.waitForURL(site + 'en/#download-analyzer');
  await page.locator('#analyzer-start').waitFor();
  assert.equal(await page.locator('#analyzer-start a[download]').evaluate(a => a.href),
    site + 'media/analyzer/train-passage.mp4');
}

async function checkProbeGuide(page) {
  await page.goto(site + '#probe');
  await page.locator('#probe a[href="#probe-tui"]').click();
  await page.waitForURL(site + '#probe-tui');
  const guide = page.locator('#probe-tui');
  const tabs = guide.getByRole('tab');
  assert.equal(await tabs.count(), 3);
  await tabs.first().focus();
  for (const view of ['bitstream', 'video', 'audio']) {
    if (view !== 'bitstream') await page.keyboard.press('ArrowRight');
    const panel = guide.locator('figure:visible');
    assert.equal(await panel.getAttribute('id'), 'probe-' + view);
    const record = view === 'audio' ? 452 : 453;
    assert.equal(await panel.locator('.command code').textContent(),
      `./yams-probe tui train-passage.mp4 --record ${record} --view ${view}`);
    await panel.locator('img').evaluate(img => img.decode());
    assert.equal(await panel.locator('a').evaluate(a => a.href), site + 'media/analyzer/tui-' + view + '.webp');
  }
  await page.locator('.languages summary').click();
  await page.locator('.languages a[hreflang="en"]').click();
  await page.waitForURL(site + 'en/#probe-audio');
  await page.locator('#probe-audio').waitFor();
  assert.equal(await page.locator('#analyzer figure:visible').getAttribute('id'), 'analyzer-film');
}

async function checkToolSelection(page, requireDownloads = false) {
  await checkProbeGuide(page);
  await page.locator('#navigation a[href="#server"]').click();
  await page.waitForURL(site + 'en/#server');
  assert.equal(await page.locator('#navigation a[href="#studio"]').count(), 0);
  const activeServer = page.locator('#navigation a[href="#server"][aria-current="location"]');
  await activeServer.waitFor({ state: 'attached' });
  // A locator click can scroll the sticky story into its next chapter and
  // make the intro inert. Click the link where the browser can hit it.
  const point = await page.waitForFunction(() => {
    const link = document.querySelector('#server a[href="#studio"]');
    const { left, top, width, height } = link.getBoundingClientRect();
    const x = left + width / 2, y = top + height / 2;
    return link.contains(document.elementFromPoint(x, y)) && { x, y };
  });
  const { x, y } = await point.jsonValue();
  await page.mouse.click(x, y);
  await page.waitForURL(site + 'en/#studio');
  await page.locator('#server #studio .launch').click();
  await activeServer.waitFor({ state: 'attached' });
  const consoleDialog = page.getByRole('dialog', { name: 'YAMS Server · Studio console' });
  await consoleDialog.frameLocator('iframe').getByRole('heading', { name: 'Connect to YAMS Server' }).waitFor();
  await consoleDialog.getByRole('button', { name: 'Close' }).click();
  await page.locator('#online-studio iframe').waitFor({ state: 'detached' });

  await page.goto(site + 'en/#client');
  await checkMobileLayout(page);
  await page.locator('#client a[href="#download-client"]').click();
  await page.locator('[data-product="yam_client"][aria-current]').waitFor();
  assert.match(await page.locator('#agent-text').textContent(), /synthetic -o stats --max-frames 60/);
  assert.equal(await page.locator('#studio-start').isVisible(), false);

  await page.locator('[data-product="yams-analyzer"]').click();
  await page.locator('[data-product="yams-analyzer"][aria-current]').waitFor();
  assert.match(await page.locator('#source-start code').textContent(), /--bin yams-analyzer/);
  if (requireDownloads) await page.locator('#platform').waitFor();
  if (await page.locator('#platform').isVisible()) {
    const catalog = JSON.parse(await page.locator('#packages').textContent());
    const label = catalog.preview ? 'Preview' : catalog.version.includes('-alpha.') ? 'Alpha' : 'Release';
    assert.equal(await page.locator('#package-version').textContent(), `${label} · v${catalog.version}`);
    for (const platform of ['macos-aarch64', 'macos-x86_64', 'linux-x86_64']) {
      await page.locator('#platform').selectOption(platform);
      const mac = platform.startsWith('macos-');
      const pkg = catalog.entries['yams-analyzer'][platform];
      const url = new URL(await page.locator('#download').getAttribute('href'));
      assert.ok(url.pathname.endsWith('/' + pkg.file));
      assert.ok(url.pathname.endsWith(platform + (mac ? '.dmg' : '.deb')));
      assert.equal(await page.locator('#download span').textContent(), mac ? 'Download DMG' : 'Download DEB');
      assert.equal(await page.locator('#mac-install').isVisible(), mac);
      assert.equal(await page.locator('#deb-install').isVisible(), !mac);
      assert.equal(await page.locator('#mac-preview').isVisible(), mac && catalog.preview);
      assert.equal(await page.locator('#binary-start').isVisible(), false);
      const check = await page.locator('#installer-check').textContent();
      assert.ok(check.includes(pkg.file) && check.includes(pkg.sha256));
      assert.doesNotMatch(check, /unzip|sudo/);
      const portable = await page.locator('#portable-download').getAttribute('href');
      const instructions = await page.locator('#agent-text').textContent();
      assert.ok(instructions.includes(portable) && instructions.includes(pkg.portable.sha256));
      assert.ok(!instructions.includes(pkg.file));
      assert.match(instructions, mac ? /shasum -a 256 -c -/ : /sha256sum -c -/);
      assert.match(instructions, /unzip -q/);
    }
    await page.locator('#platform').selectOption('linux-aarch64');
    assert.equal(await page.locator('#download').isVisible(), false);
    assert.equal(await page.locator('#download').getAttribute('href'), null);
    assert.equal(await page.locator('#portable-download').getAttribute('href'), null);
    assert.equal(await page.locator('#installer-start').isVisible(), false);
    assert.equal(await page.locator('#copy-agent').isVisible(), false);
    await page.locator('#no-desktop a').click();
  } else {
    await page.locator('[data-product="yams-probe"]').click();
  }
  await page.locator('[data-product="yams-probe"][aria-current]').waitFor();
  assert.equal(await page.locator('#portable-option').isVisible(), false);
  assert.match(await page.locator('#agent-text').textContent(), /doctor --demo --format json/);
  assert.doesNotMatch(await page.locator('#agent-text').textContent(), /server-info|yam_server/);
  await page.locator('.languages summary').click();
  await page.locator('.languages [lang="zh-CN"]').click();
  await page.waitForURL(site + '#download-probe');
  await page.locator('[data-product="yams-probe"][aria-current]').waitFor();
  assert.equal(await page.locator('html').getAttribute('lang'), 'zh-CN');
  assert.equal(await page.locator('iframe').count(), 0);
  await page.locator('[data-product="yam_server"]').click();
  await page.locator('#studio-start').waitFor();
}

// A created resource can already have closed by the time decoding times out.
// This fixture runs one WHIP/WHEP pair. Never include IDs, candidates or SDP.
async function sessionProgress(api) {
  const rows = await api('sessions?include_closed=true&kind=webrtc_session', AbortSignal.timeout(1500));
  const known = (value, options) => options.includes(value) ? value : 'other';
  const count = value => Number.isSafeInteger(value) && value >= 0 ? value : undefined;
  return rows.slice(0, 2).map(({ lifecycle, snapshot }) => {
    const { ice, dtls, media } = snapshot;
    return {
      mode: known(media.mode, ['whip_publish', 'whep_play']),
      state: lifecycle.state === 'active' ? 'active' : known(lifecycle.reason, [
        'stream_error', 'stream_closed', 'client_delete', 'ice_connect_timeout', 'dtls_fingerprint_mismatch',
        'dtls_timeout', 'consent_expired', 'close_notify', 'write_timeout',
      ]),
      ice: known(ice.state, ['new', 'checking', 'connected', 'completed', 'failed', 'disconnected']),
      nominated: ice.nominated === true, stunRx: count(ice.stun_rx), stunTx: count(ice.stun_tx),
      dtls: known(dtls.stage, ['new', 'handshaking', 'connected', 'closed']),
      tracks: media.tracks.slice(0, 4).map(t => ({
        codec: known(t.codec, ['H264', 'VP8', 'VP9', 'AV1', 'opus']),
        rx: count(t.packets_rx), tx: count(t.packets_tx),
      })),
    };
  });
}

// The stream name alone must never grant the other tab a stop action.
async function checkOtherPublishTab(dialog, owner, target) {
  await dialog.getByRole('button', { name: target + ' 推流', exact: true }).click();
  await dialog.getByRole('status').filter({ hasText: '请先停止同名的 ' + owner + ' 推流' }).waitFor();
  const wrongStop = target === 'WHIP' ? '停止推流 (DELETE)' : '停止 MoQ 推流';
  const start = target === 'WHIP' ? '开始推流' : '开始 MoQ 推流';
  assert.equal(await dialog.getByRole('button', { name: wrongStop, exact: true }).count(), 0);
  assert.ok(await dialog.getByRole('button', { name: start, exact: true }).isDisabled());
  assert.ok(await dialog.getByRole('button', { name: '停止推流', exact: true }).isEnabled());
}

// Exercise the drawer while a real synthetic WHIP source is still running.
// Only this frame lacks WebTransport. The next WHEP check uses the same stream.
async function checkMissingMoqTransport(studio) {
  const dialog = studio.getByRole('dialog');
  const stream = dialog.getByRole('textbox').nth(1);
  const original = await stream.inputValue();
  const restore = await stream.evaluateHandle(() => {
    const descriptor = Object.getOwnPropertyDescriptor(globalThis, 'WebTransport');
    Object.defineProperty(globalThis, 'WebTransport', { configurable: true, value: undefined });
    return () => {
      if (descriptor) Object.defineProperty(globalThis, 'WebTransport', descriptor);
      else delete globalThis.WebTransport;
    };
  });
  try {
    await checkOtherPublishTab(dialog, 'WHIP', 'MoQ');
    const notice = dialog.getByRole('status').filter({ hasText: messages.webTransportUnsupported });
    await notice.waitFor();
    await stream.fill('other_moq_target');
    await notice.waitFor();
    assert.ok(await dialog.getByRole('button', { name: '开始 MoQ 推流', exact: true }).isDisabled());
    assert.ok(await dialog.getByRole('button', { name: '停止推流', exact: true }).isEnabled());
  } finally {
    await restore.evaluate(restoreTransport => restoreTransport());
    await restore.dispose();
    await stream.fill(original);
  }
}

export async function testHostedStudio(browser, base, api, sleepUntil) {
  const page = await browser.newPage({ viewport: { width: 1440, height: 940 } });
  const thirdParty = 'https://other.example/embed';
  const errors = [];
  const traffic = [];
  const deletions = [];
  let whipSession;
  let whepResource;
  let deleteRequests = 0;
  const signaling = { whip: null, whep: null };
  let lastVideo = [];
  page.on('response', res => {
    if (res.request().method() === 'POST') {
      if (res.url().startsWith(base + '/webrtc/v1/whip/')) {
        signaling.whip = res.status();
        if (res.status() === 201) whipSession = res.headers().location?.split('/').pop();
      }
      if (res.url().startsWith(base + '/webrtc/v1/whep/')) signaling.whep = res.status();
    }
    if (res.status() === 201 && res.url().startsWith(base + '/webrtc/v1/whep/')) {
      whepResource = new URL(res.headers().location, res.url()).href;
    }
    if (res.request().method() === 'DELETE' && res.url().startsWith(base + '/webrtc/v1/resource/')) {
      deletions.push(res.status());
    }
  });
  page.on('pageerror', () => errors.push('page error'));
  if (process.env.STUDIO_PLAYBACK_TRACE) {
    page.on('requestfailed', req => console.log('Hosted request failed', req.resourceType()));
    page.on('response', res => {
      if (res.status() >= 400) console.log('Hosted HTTP error', res.status(), res.request().resourceType());
    });
  }
  await page.addInitScript(() => {
    localStorage.setItem('yams_studio_targets_v1', JSON.stringify({
      activeId: 'old', targets: [{ id: 'old', name: 'Old', httpBaseUrl: 'http://127.0.0.1:1' }],
    }));
  });
  await page.route('**/*', async route => {
    const url = route.request().url();
    if (url === thirdParty) {
      return route.fulfill({ contentType: 'text/html', body: `<iframe src="${site}studio/"></iframe>` });
    }
    if (url.startsWith(site)) return servePage(route);
    if (url.startsWith(base + '/')) {
      traffic.push(url);
      // A delayed subscriber DELETE must still finish before WHIP teardown.
      if (route.request().method() === 'DELETE' && url.startsWith(base + '/webrtc/v1/resource/')) {
        deleteRequests++;
        if (url === whepResource) await delay(200);
      }
      return route.continue();
    }
    errors.push('Unexpected destination');
    return route.abort();
  });
  try {
    await page.goto(thirdParty);
    const foreign = page.frameLocator('iframe');
    await foreign.getByRole('link', { name: '请在独立标签页打开 Studio' }).waitFor();
    assert.equal(await foreign.locator('input').count(), 0);
    assert.deepEqual(traffic, []);
    await checkToolSelection(page);
    assert.deepEqual(traffic, []);
    // Clipboard access is optional. The complete prompt must remain copyable.
    await page.evaluate(() => { Object.defineProperty(navigator, 'clipboard', { value: undefined }); });
    await page.getByRole('button', { name: '复制给 Agent' }).click();
    await page.locator('#agent-preview[open]').waitFor();
    assert.equal(await page.evaluate(() => window.getSelection().toString()), await page.locator('#agent-text').innerText());
    assert.match(await page.locator('#agent-text').innerText(), /127\.0\.0\.1:8000/);
    assert.match(await page.locator('#agent-text').innerText(), /\/media-server\/studio\//);
    await page.locator('#studio-start .launch').click();
    const studio = page.frameLocator('#online-studio iframe');
    await studio.locator('#server-origin').waitFor();
    assert.equal(await studio.locator('#server-origin').inputValue(), 'http://127.0.0.1:8000');
    await studio.getByRole('link', { name: /下载和运行/ }).click();
    await page.locator('#online-studio iframe').waitFor({ state: 'detached' });
    await page.locator('#studio-start .launch').click();
    await studio.locator('#server-origin').fill('http://127.0.0.1:8000/?token=secret');
    await studio.getByRole('button', { name: '连接服务器' }).click();
    await studio.getByRole('alert').waitFor();
    assert.deepEqual(traffic, []);
    await studio.locator('#server-origin').fill(base);
    await page.context().grantPermissions([], { origin: pagesOrigin });
    await studio.getByRole('button', { name: '连接服务器' }).click();
    await studio.getByRole('alert').filter({ hasText: '本地网络' }).waitFor();
    assert.ok(traffic.every(url => url.endsWith('/rest/v1/server-info')));
    // Only this isolated test context grants the permission a visitor would
    // confirm in the browser. Keep origin checks and mixed-content rules on.
    await page.context().grantPermissions(['local-network-access'], { origin: pagesOrigin });
    const discovery = page.waitForResponse(base + '/rest/v1/server-info');
    await studio.getByRole('button', { name: '连接服务器' }).click();
    const response = await discovery;
    assert.equal(response.status(), 200);
    assert.equal(await response.headerValue('access-control-allow-origin'), pagesOrigin);
    await studio.getByRole('button', { name: '推流 / 拉流', exact: true }).click();
    await studio.getByRole('dialog').press('Escape');
    await studio.getByRole('dialog').waitFor({ state: 'hidden' });
    await studio.getByRole('button', { name: '推流 / 拉流', exact: true }).click();
    await studio.getByRole('button', { name: '开始推流', exact: true }).click();
    await studio.getByText('停止推流', { exact: true }).first().waitFor();
    // The stop control is available during capture setup. A 201 only confirms
    // signaling. Start the playback check once this publisher has sent video.
    await sleepUntil(async () => {
      if (!whipSession) return false;
      return (await api('streams')).some(({ lifecycle, snapshot }) =>
        lifecycle.state === 'active' && snapshot?.topology?.publisher?.session_id === whipSession &&
        Number.isFinite(snapshot.first_keyframe_ms));
    }, 'first keyframe from the hosted WHIP publisher');
    await checkMissingMoqTransport(studio);
    assert.equal(deleteRequests, 0, 'An unavailable transport must preserve the active publisher');
    await studio.getByRole('button', { name: '浏览器拉流', exact: true }).click();
    await studio.getByRole('button', { name: '在流详情页播放' }).click();
    // Keep the last attached sample even if teardown clears the video on timeout.
    await sleepUntil(async () => {
      const sample = await studio.locator('video').evaluateAll(videos =>
        videos.filter(v => v.srcObject).map(v => ({
          width: v.videoWidth, time: v.currentTime, frames: v.getVideoPlaybackQuality().totalVideoFrames,
          ready: v.readyState, paused: v.paused, error: v.error?.code,
        })));
      if (sample.length) lastVideo = sample;
      return sample.some(v => v.width > 0 && v.time > .4 && v.frames > 4);
    }, 'hosted WHEP decode', 30000);
    if (process.env.STUDIO_PLAYBACK_TRACE) console.log('Hosted WHEP decoded', signaling, lastVideo);
    assert.ok(traffic.some(url => url.includes('/webrtc/v1/whep/')));
    assert.ok(whepResource?.startsWith(base + '/webrtc/v1/resource/'));
    assert.ok(traffic.some(url => url.includes('/rest/v1/events/stream')));
    await sleepUntil(async () => (await api('sessions')).filter(n =>
      n.meta.kind === 'webrtc_session' && n.lifecycle.state === 'active'
    ).length >= 2, 'both hosted WebRTC sessions');
    await studio.getByRole('button', { name: /断开连接/ }).click();
    await studio.locator('#server-origin').waitFor();
    await sleepUntil(() => deletions.length >= 2, 'WebRTC DELETE responses');
    assert.deepEqual(deletions, [200, 200]);
    await sleepUntil(async () => !(await api('sessions')).some(n =>
      n.meta.kind.includes('webrtc') && n.lifecycle.state === 'active'
    ), 'hosted WebRTC session cleanup');
    await studio.locator('#server-origin').press('Escape');
    await page.locator('#online-studio iframe').waitFor({ state: 'detached' });
    const previous = traffic.length;
    // A deep link cannot bypass the connection gate, even on reload.
    await page.goto(site + 'studio/?server=' + encodeURIComponent(base) + '#/history?tab=otel');
    await page.reload();
    await page.locator('#server-origin').waitFor();
    await delay(600);
    assert.equal(traffic.length, previous);
    await page.locator('#server-origin').fill(base);
    await page.getByRole('button', { name: '连接服务器' }).click();
    await page.getByText('本机服务指标与会话归档').waitFor();
    assert.deepEqual(errors, []);
    console.log('Hosted Studio: explicit connect, HTTPS to loopback, WHIP/WHEP, disconnect and deep links passed');
  } catch (error) {
    // Never dump DOM text, session URLs, request bodies or browser exceptions.
    console.error('Hosted Studio failure', JSON.stringify({
      errors: errors.slice(0, 6), signaling,
      sessions: await sessionProgress(api).catch(() => 'unavailable'),
      whepRequested: traffic.some(url => url.startsWith(base + '/webrtc/v1/whep/')),
      resourceCreated: Boolean(whepResource), deleteRequests, deletions: deletions.slice(-2),
      lastVideo: lastVideo.slice(0, 4),
    }));
    throw error;
  } finally {
    await page.close();
  }
}
