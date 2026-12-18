// Serve the actual Pages artifact under the production HTTPS origin in an
// isolated browser. Only static assets are intercepted. The API and live media
// go over the network to the real, separately bound, loopback yam_server.
import assert from 'node:assert/strict';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

export const pagesOrigin = 'https://yams.zhuwenq.cc';

// WebTransport uses an HTTP/3 CONNECT with an Origin header, not an HTTP
// preflight. Keep the endpoint, pin and browser permission identical for both
// origins so the second handshake exercises the server's origin policy.
async function checkWebTransport(browser, base, moq) {
  assert.ok(moq.enabled && moq.cert_sha256_hashes.length);
  const endpoint = new URL(moq.webtransport_path, base);
  endpoint.protocol = 'https:';
  endpoint.port = String(moq.port);
  for (const origin of [pagesOrigin, 'https://other.example']) {
    const page = await browser.newPage();
    try {
      await page.context().grantPermissions(['local-network-access'], { origin });
      await page.route(origin + '/**', route => route.fulfill({ contentType: 'text/html', body: '<title>MoQ</title>' }));
      await page.goto(origin + '/');
      const connected = await page.evaluate(async ({ url, hashes }) => {
        const serverCertificateHashes = hashes.map(hex => ({
          algorithm: 'sha-256', value: Uint8Array.from(hex.match(/../g), pair => parseInt(pair, 16)),
        }));
        const transport = new WebTransport(url, { serverCertificateHashes });
        void transport.closed.catch(() => {});
        try {
          return await Promise.race([
            transport.ready.then(() => true, () => false),
            new Promise((_, reject) => setTimeout(() => reject(new Error('CONNECT timeout')), 10000)),
          ]);
        } finally {
          transport.close();
        }
      }, { url: endpoint.href, hashes: moq.cert_sha256_hashes });
      assert.equal(connected, origin === pagesOrigin, origin);
    } finally {
      await page.close();
    }
  }
}

async function checkMobileDiagram(page) {
  const original = page.viewportSize();
  for (const width of [320, 390]) {
    await page.setViewportSize({ width, height: 844 });
    const layout = await page.evaluate(async () => {
      document.querySelector('#server').scrollIntoView({ behavior: 'instant' });
      await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      const boxes = selector => [...document.querySelectorAll(selector)].map(node => node.getBoundingClientRect());
      const buttons = boxes('#egress button');
      const dots = boxes('.circuit .outgoing .terminal-dot');
      const center = box => box.y + box.height / 2;
      return {
        fits: document.documentElement.scrollWidth <= innerWidth,
        spaced: buttons.length > 0 && buttons.every((box, i) =>
          box.height >= 24 && (i === 0 || box.top >= buttons[i - 1].bottom)),
        aligned: dots.length === buttons.length && buttons.every((box, i) => Math.abs(center(box) - center(dots[i])) < 1),
      };
    });
    assert.deepEqual(layout, { fits: true, spaced: true, aligned: true }, `Server diagram at ${width}px`);
  }
  await page.setViewportSize(original);
}

async function checkToolSelection(page, site) {
  await page.goto(site + 'en/#client');
  await checkMobileDiagram(page);
  await page.locator('#client a[href="#download-client"]').click();
  await page.locator('[data-product="yam_client"][aria-current]').waitFor();
  assert.match(await page.locator('#agent-text').textContent(), /synthetic -o stats --max-frames 60/);
  assert.equal(await page.locator('#studio-start').isVisible(), false);

  await page.locator('[data-product="yams-analyzer"]').click();
  await page.locator('[data-product="yams-analyzer"][aria-current]').waitFor();
  assert.match(await page.locator('#source-start code').textContent(), /--bin yams-analyzer/);
  if (await page.locator('#platform').isVisible()) {
    await page.locator('#platform').selectOption('macos-aarch64');
    const url = await page.locator('#download').getAttribute('href');
    const instructions = await page.locator('#agent-text').textContent();
    assert.match(url, /yams-analyzer-v\d+\.\d+\.\d+-macos-aarch64\.zip/);
    assert.ok(instructions.includes(url));
    assert.match(instructions, /hash=[a-f0-9]{64} &&\n.*shasum -a 256 -c -/);
    await page.locator('#platform').selectOption('linux-aarch64');
    assert.equal(await page.locator('#download').isVisible(), false);
    assert.equal(await page.locator('#download').getAttribute('href'), null);
    assert.equal(await page.locator('#copy-agent').isVisible(), false);
    await page.locator('#no-desktop a').click();
  } else {
    await page.locator('[data-product="yams-probe"]').click();
  }
  await page.locator('[data-product="yams-probe"][aria-current]').waitFor();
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

export async function testHostedStudio(browser, base, api, sleepUntil) {
  await checkWebTransport(browser, base, (await api('server-info')).moq);
  const page = await browser.newPage({ viewport: { width: 1440, height: 940 } });
  const site = pagesOrigin + '/media-server/';
  const thirdParty = 'https://other.example/embed';
  const errors = [];
  const traffic = [];
  const deletions = [];
  let whepResource;
  page.on('response', res => {
    if (res.status() === 201 && res.url().startsWith(base + '/webrtc/v1/whep/')) {
      whepResource = new URL(res.headers().location, res.url()).href;
    }
    if (res.request().method() === 'DELETE' && res.url().startsWith(base + '/webrtc/v1/resource/')) {
      deletions.push(res.status());
    }
  });
  page.on('pageerror', error => errors.push(error.message.slice(0, 140)));
  if (process.env.STUDIO_PLAYBACK_TRACE) {
    page.on('console', message => console.log('Studio', message.text().slice(0, 200)));
    page.on('requestfailed', req => console.log('Network', req.failure()?.errorText, new URL(req.url()).pathname));
    page.on('response', res => {
      if (res.status() >= 400) console.log('HTTP', res.status(), res.request().method(), new URL(res.url()).pathname);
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
    if (url.startsWith(site)) {
      const path = new URL(url).pathname.slice('/media-server/'.length);
      return route.fulfill({ path: join('dist/pages', path, path.endsWith('/') || path === '' ? 'index.html' : '') });
    }
    if (url.startsWith(base + '/')) {
      traffic.push(url);
      // A delayed subscriber DELETE must still finish before WHIP teardown.
      if (url === whepResource && route.request().method() === 'DELETE') await delay(200);
      return route.continue();
    }
    errors.push('Unexpected destination ' + new URL(url).origin);
    return route.abort();
  });
  try {
    await page.goto(thirdParty);
    const foreign = page.frameLocator('iframe');
    await foreign.getByRole('link', { name: '请在独立标签页打开 Studio' }).waitFor();
    assert.equal(await foreign.locator('input').count(), 0);
    assert.deepEqual(traffic, []);
    await checkToolSelection(page, site);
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
    await studio.getByRole('button', { name: '连接并进入 Studio' }).click();
    await studio.getByRole('alert').waitFor();
    assert.deepEqual(traffic, []);
    await studio.locator('#server-origin').fill(base);
    await page.context().grantPermissions([], { origin: pagesOrigin });
    await studio.getByRole('button', { name: '连接并进入 Studio' }).click();
    await studio.getByRole('alert').filter({ hasText: '本地网络' }).waitFor();
    assert.ok(traffic.every(url => url.endsWith('/rest/v1/server-info')));
    // Only this isolated test context grants the permission a visitor would
    // confirm in the browser. Keep origin checks and mixed-content rules on.
    await page.context().grantPermissions(['local-network-access'], { origin: pagesOrigin });
    const discovery = page.waitForResponse(base + '/rest/v1/server-info');
    await studio.getByRole('button', { name: '连接并进入 Studio' }).click();
    const response = await discovery;
    assert.equal(response.status(), 200);
    assert.equal(await response.headerValue('access-control-allow-origin'), pagesOrigin);
    await studio.getByRole('button', { name: '推流 / 拉流', exact: true }).click();
    await studio.getByRole('dialog').press('Escape');
    await studio.getByRole('dialog').waitFor({ state: 'hidden' });
    await studio.getByRole('button', { name: '推流 / 拉流', exact: true }).click();
    await studio.getByRole('button', { name: '开始推流', exact: true }).click();
    await studio.getByText('停止推流', { exact: true }).first().waitFor();
    await studio.getByRole('button', { name: '浏览器拉流', exact: true }).click();
    await studio.getByRole('button', { name: '在流详情页播放' }).click();
    await sleepUntil(async () => studio.locator('video').evaluateAll(videos => videos.some(v =>
      v.srcObject && v.videoWidth > 0 && v.currentTime > .4 && v.getVideoPlaybackQuality().totalVideoFrames > 4
    )), 'hosted WHEP decode', 30000);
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
    await page.getByRole('button', { name: '连接并进入 Studio' }).click();
    await page.getByText('本机服务指标与会话归档').waitFor();
    assert.deepEqual(errors, []);
    console.log('Hosted Studio: WebTransport origins, explicit connect, HTTPS to loopback, WHIP/WHEP, disconnect and deep links passed');
  } catch (error) {
    console.error('Hosted errors', errors.slice(0, 6));
    for (const frame of page.frames()) {
      console.error((await frame.locator('body').innerText({ timeout: 1500 }).catch(() => '')).slice(-650));
    }
    throw error;
  } finally {
    await page.close();
  }
}
