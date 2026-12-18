import assert from 'node:assert/strict';
import test from 'node:test';
import { dashTransport, directClock } from '../src/core/media/dash-transport.ts';
import { assetRequest } from '../src/core/media/media-request.ts';

import { dashStartupRecovery } from '../src/core/media/manifest-client.ts';

test('DASH recovers a pending initial seek only when both sides of a gap are buffered', () => {
  const lifetime = new AbortController();
  const video = Object.assign(new EventTarget(), {
    currentTime: 33.092, paused: false, readyState: 1, seeking: true,
    buffered: { length: 1, start: i => [32, 34][i], end: i => [33, 36][i] },
  });
  const recover = dashStartupRecovery(video, lifetime.signal);
  recover();
  assert.equal(video.currentTime, 33.092);
  video.buffered.length = 2;
  recover();
  assert.equal(video.currentTime, 34);
  for (const position of [31, 32.1, 34.3, 37]) {
    video.currentTime = position;
    recover();
    assert.equal(video.currentTime, position);
  }
  video.currentTime = 32.969;
  video.paused = true;
  recover();
  assert.equal(video.currentTime, 32.969);
  video.paused = false;
  video.readyState = 3;
  recover();
  assert.equal(video.currentTime, 32.969);
  video.readyState = 2;
  video.dispatchEvent(new Event('waiting'));
  assert.equal(video.currentTime, 34);
  video.dispatchEvent(new Event('playing'));
  video.currentTime = 33.5;
  recover();
  assert.equal(video.currentTime, 33.5, 'defer later seeks to dash.js');
  const aborting = dashStartupRecovery(video, lifetime.signal);
  lifetime.abort();
  aborting();
  assert.equal(video.currentTime, 33.5);
});

const manifest = 'https://media.example/dash/v1/live/cam/manifest.mpd?tracks=auto';
const part = 'instances/abc/seg_10.m4s';

function request(overrides = {}) {
  const events = [];
  return {
    url: part, method: 'GET', responseType: 'arraybuffer', events,
    customData: {
      onprogress: event => events.push(event),
      onabort: () => events.push('abort'),
      onloadend: () => events.push('end'),
      ontimeout: () => events.push('timeout'),
    },
    ...overrides,
  };
}

test('manifest loaders enforce stream scope, omit credentials and refuse redirects', async (t) => {
  const safe = assetRequest(manifest, part, { credentials: 'include', redirect: 'follow' });
  assert.equal(safe.credentials, 'omit');
  assert.equal(safe.redirect, 'error');
  assert.equal(safe.referrerPolicy, 'no-referrer');
  const calls = [];
  t.mock.method(globalThis, 'fetch', async req => {
    calls.push(req);
    return new Response('<MPD/>');
  });
  const driver = dashTransport(manifest, new AbortController().signal)();
  const req = request({ url: manifest, responseType: 'text', headers: {
    Range: 'bytes=0-5', Authorization: 'private', 'X-Private': 'private',
  } });
  const res = {};
  await driver.load(req, res);
  assert.equal(res.status, 200);
  assert.equal(res.data, '<MPD/>');
  assert.equal(req.events.at(-1), 'end');
  for (const url of ['../other/manifest.mpd', 'https://other.example/segment', 'init.mp4?token=abc']) {
    const denied = request({ url });
    const error = {};
    await driver.load(denied, error);
    assert.equal(error.status, 0);
    assert.deepEqual(denied.events, ['end']);
  }
  assert.equal(calls.length, 1);
  assert.deepEqual([...calls[0].headers], [['range', 'bytes=0-5']]);
  assert.equal(calls[0].redirect, 'error');
  assert.equal(calls[0].credentials, 'omit');
  const direct = { schemeIdUri: 'urn:mpeg:dash:utc:direct:2014', value: '2026-12-01T00:00:00Z' };
  const external = { schemeIdUri: 'urn:mpeg:dash:utc:http-iso:2014', value: 'https://other.example/time' };
  const clock = directClock.call({ parent: { getUTCTimingSources: () => [external, direct] } });
  assert.deepEqual(clock.getUTCTimingSources(), [direct]);
});

test('DASH forwards complete low-latency chunks while retaining only the unconsumed tail', async (t) => {
  const req = request();
  const res = {};
  let stream;
  t.mock.method(globalThis, 'fetch', async () => new Response(
    new ReadableStream({ start(c) { stream = c; } }),
  ));
  const driver = dashTransport(manifest, new AbortController().signal)();
  driver.setConfig({ boxParser: {
    findLastTopIsoBoxCompleted(kinds, bytes) {
      assert.deepEqual(kinds, ['moov', 'mdat']);
      return { found: bytes.length >= 3, startOffsetOfLastFoundTargetBox: 1, sizeOfLastFoundTargetBox: 2 };
    },
  } });
  const loading = driver.load(req, res);
  stream.enqueue(Uint8Array.of(1));
  stream.enqueue(Uint8Array.of(2, 3, 4));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(req.events.length, 1);
  assert.deepEqual([...new Uint8Array(req.events[0].data)], [1, 2, 3]);
  stream.enqueue(Uint8Array.of(5));
  stream.close();
  await loading;
  assert.deepEqual([...new Uint8Array(res.data)], [4, 5]);
  assert.deepEqual(req.events.slice(1), [{ lengthComputable: true, loaded: 5, total: 5 }, 'end']);
});

test('DASH pending transfers terminate once on reset, individual abort or player cancellation', async (t) => {
  t.mock.method(globalThis, 'fetch', req => new Promise((_, reject) => {
    req.signal.addEventListener('abort', () => reject(req.signal.reason), { once: true });
  }));
  for (const mode of ['player', 'request', 'reset']) {
    const stop = new AbortController();
    const driver = dashTransport(manifest, stop.signal)();
    const req = request();
    const loading = driver.load(req, {});
    if (mode === 'player') stop.abort();
    if (mode === 'request') driver.abort(req);
    if (mode === 'reset') driver.reset();
    await loading;
    driver.reset();
    assert.deepEqual(req.events, ['abort']);
  }
});
