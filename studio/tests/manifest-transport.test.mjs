import assert from 'node:assert/strict';
import test from 'node:test';
import { dashTransport, directClock } from '../src/core/media/dash-transport.ts';
import { assetRequest } from '../src/core/media/media-request.ts';

import { classifyDashError, dashStartupRecovery, startDash } from '../src/core/media/manifest-client.ts';
import { createPlayerSession, startPersistentSession, stopPersistentSession } from '../src/components/player/player-registry.ts';
import { MediaFailure } from '../src/core/media/media-error.ts';
import messages from '../src/core/media/media-error.zh-CN.json' with { type: 'json' };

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

test('classifyDashError maps dash.js errors to reviewed messages without leaking URLs or secrets', () => {
  assert.equal(classifyDashError({ error: { code: 25, data: { response: { status: 404 } } } }, true), null);
  assert.equal(classifyDashError({ error: { code: 1 } }, false), null);

  const manifest404 = classifyDashError({ error: { code: 25, data: { response: { status: 404 } } } }, false);
  assert.equal(manifest404.code, 'dashManifest');
  assert.equal(MediaFailure.text(manifest404), `${messages.dashManifest} (HTTP 404)`);

  const manifestReq404 = classifyDashError({ error: { code: 11 }, request: { status: 404 } }, false);
  assert.equal(manifestReq404.code, 'dashManifest');
  assert.equal(MediaFailure.text(manifestReq404), `${messages.dashManifest} (HTTP 404)`);

  for (const event of [
    { error: { code: 2 } },
  ]) {
    const failure = classifyDashError(event, false);
    assert.equal(failure.code, 'dashTransport');
    assert.equal(MediaFailure.text(failure), messages.dashTransport);
  }

  for (const event of [
    { error: { code: 2, data: { response: { status: 502 } } } },
  ]) {
    const failure = classifyDashError(event, false);
    assert.equal(failure.code, 'dashTransport');
    assert.equal(MediaFailure.text(failure), `${messages.dashTransport} (HTTP 502)`);
  }

  for (const event of [
    { error: { code: 27, data: { response: { status: 404 } } } },
    { error: { code: 28 }, request: { status: 404 } },
    { error: 'download', request: { status: 404 } },
    { error: 'download', event: { request: { status: 404 } } },
  ]) {
    const failure = classifyDashError(event, false);
    assert.equal(failure.code, 'dashTransport');
    assert.equal(MediaFailure.text(failure), `${messages.dashTransport} (HTTP 404)`);
  }

  for (const event of [
    { error: { code: 22 } },
    { error: { code: 31 } },
    { error: { code: 32 } },
    { error: 'manifestError' },
  ]) {
    const failure = classifyDashError(event, false);
    assert.equal(failure.code, 'dashManifest');
    assert.equal(MediaFailure.text(failure), messages.dashManifest);
  }

  for (const event of [
    { error: { code: 4 } },
    { error: { code: 5 } },
    { error: { code: 23 } },
    { error: { code: 24 } },
    { error: { code: 36 } },
    { error: 'capability' },
  ]) {
    const failure = classifyDashError(event, false);
    assert.equal(failure.code, 'dashUnsupported');
    assert.equal(MediaFailure.text(failure), messages.dashUnsupported);
  }

  for (const event of [
    { error: { code: 3 } },
    { error: { code: 20 } },
    { error: { code: 35 } },
    { error: 'mediasource' },
  ]) {
    const failure = classifyDashError(event, false);
    assert.equal(failure.code, 'dashDecode');
    assert.equal(MediaFailure.text(failure), messages.dashDecode);
  }

  const fallback503 = classifyDashError({ error: { code: 999 }, request: { status: 503 } }, false);
  assert.equal(fallback503.code, 'dashPlayback');
  assert.equal(MediaFailure.text(fallback503), `${messages.dashPlayback} (HTTP 503)`);

  for (const status of [0, 99, 600, Number.NaN, '404']) {
    const failure = classifyDashError({ error: { code: 999 }, request: { status } }, false);
    assert.equal(failure.code, 'dashPlayback');
    assert.equal(MediaFailure.text(failure), messages.dashPlayback);
  }

  const secret = 'https://user:PRIVATE@media.example/dash?token=PRIVATE';
  const leaky = classifyDashError({
    error: { code: 27, message: secret, data: { url: secret, response: { status: 404 } } },
    request: { url: secret, status: 404 },
  }, false);
  assert.equal(leaky.code, 'dashTransport');
  assert.doesNotMatch(MediaFailure.text(leaky), /PRIVATE/);
  assert.doesNotMatch(leaky.message, /PRIVATE/);
});

test('startDash configures SegmentTimeline timeShiftBuffer and routes non-aborted errors', async (t) => {
  const prevMediaSource = globalThis.MediaSource;
  globalThis.MediaSource = class {};
  t.after(() => {
    if (prevMediaSource === undefined) delete globalThis.MediaSource;
    else globalThis.MediaSource = prevMediaSource;
  });

  const calls = [];
  const listeners = new Map();
  let destroyed = 0;
  const mockPlayer = {
    updateSettings(settings) { calls.push(['updateSettings', settings]); },
    extend(name) { calls.push(['extend', name]); },
    on(event, handler) { listeners.set(event, handler); },
    initialize() { calls.push(['initialize']); },
    clearDefaultUTCTimingSources() { calls.push(['clearDefaultUTCTimingSources']); },
    attachSource(src) { calls.push(['attachSource', src]); },
    destroy() { destroyed += 1; },
  };
  const MediaPlayer = Object.assign(
    () => ({ create: () => mockPlayer }),
    { events: {
      ERROR: 'error', BUFFER_LEVEL_UPDATED: 'bufferLevelUpdated',
      ADAPTATION_SET_REMOVED_NO_CAPABILITIES: 'removed',
    } },
  );

  const controller = new AbortController();
  const seen = [];
  const handle = await startDash(
    manifest,
    {
      video: new EventTarget(),
      signal: controller.signal,
      onError: error => seen.push(error),
      onSession: () => {},
      onDecoded: () => {},
    },
    'dash-isoff', async () => ({ MediaPlayer }),
  );

  assert.deepEqual(calls[0], ['updateSettings', {
    debug: { logLevel: 0 },
    streaming: {
      timeShiftBuffer: {
        calcFromSegmentTimeline: true,
        fallbackToSegmentTimeline: true,
      },
    },
  }]);

  const onError = listeners.get(MediaPlayer.events.ERROR);
  assert.equal(typeof onError, 'function');
  onError({ error: { code: 27, data: { response: { status: 404 } } } });
  assert.equal(seen.length, 1);
  assert.equal(seen[0].code, 'dashTransport');
  assert.equal(MediaFailure.text(seen[0]), `${messages.dashTransport} (HTTP 404)`);

  const removed = listeners.get(MediaPlayer.events.ADAPTATION_SET_REMOVED_NO_CAPABILITIES);
  const audio = { adaptationSet: { contentType: 'audio', private: 'PRIVATE' }, remainingAdaptationSets: [] };
  removed({ ...audio, remainingAdaptationSets: [{}] });
  removed({ adaptationSet: { contentType: 'video' }, remainingAdaptationSets: [] });
  assert.equal(seen.length, 1);
  removed(audio);
  assert.equal(seen[1].code, 'dashIsoffBrowser');
  assert.doesNotMatch(MediaFailure.text(seen[1]), /PRIVATE/);
  controller.abort();
  removed(audio);
  onError({ error: { code: 25, data: { response: { status: 404 } } } });
  assert.equal(seen.length, 2);

  handle.stop();
  assert.equal(destroyed, 1);
});

test('startPersistentSession lets dash.js recover or classify native video MediaErrors while keeping non-DASH decode fallback', async (t) => {
  const prevMediaSource = globalThis.MediaSource;
  globalThis.MediaSource = class {};
  t.after(() => {
    if (prevMediaSource === undefined) delete globalThis.MediaSource;
    else globalThis.MediaSource = prevMediaSource;
  });

  const fakeVideo = () => Object.assign(new EventTarget(), {
    autoplay: false, playsInline: false, muted: false, paused: true,
    videoWidth: 320, videoHeight: 180, currentTime: 0, readyState: 0,
    buffered: { length: 0, start: () => 0, end: () => 0 },
    srcObject: null, error: null,
    pause() {}, removeAttribute() {}, load() {},
  });

  const makeDashPlayer = (onVideoError) => {
    const listeners = new Map();
    const mockPlayer = {
      updateSettings() {},
      extend() {},
      on(event, handler) { listeners.set(event, handler); },
      initialize(video) {
        video.addEventListener('error', () => onVideoError(video.error, listeners.get('error')));
      },
      clearDefaultUTCTimingSources() {},
      attachSource() {},
      destroy() {},
    };
    return Object.assign(
      () => ({ create: () => mockPlayer }),
      { events: { ERROR: 'error', BUFFER_LEVEL_UPDATED: 'bufferLevelUpdated' } },
    );
  };

  let decodeAttempts = 0;
  const dashVideo1 = fakeVideo();
  const dashSess1 = createPlayerSession('https://media.example', 'dash', 'live', 'cam', dashVideo1);
  const MediaPlayer1 = makeDashPlayer((err, emitError) => {
    if (err.code === 3 && ++decodeAttempts === 1) return;
    emitError({ error: { code: err.code } });
  });
  await startPersistentSession(dashSess1, {}, (_, ctx) => startDash(manifest, ctx, 'dash', async () => ({ MediaPlayer: MediaPlayer1 })));

  dashVideo1.error = { code: 3 };
  dashVideo1.dispatchEvent(new Event('error'));
  assert.notEqual(dashSess1.attempt, null, 'dash.js must get to recover the first MEDIA_ERR_DECODE');
  assert.equal(dashSess1.state.error, null);

  dashVideo1.error = { code: 1 };
  dashVideo1.dispatchEvent(new Event('error'));
  assert.notEqual(dashSess1.attempt, null, 'MEDIA_ERR_ABORTED must be suppressed');
  assert.equal(dashSess1.state.error, null);

  dashVideo1.error = { code: 3 };
  dashVideo1.dispatchEvent(new Event('error'));
  assert.equal(dashSess1.state.error, messages.dashDecode);
  assert.equal(dashSess1.attempt, null);
  await stopPersistentSession(dashSess1);

  const dashVideo2 = fakeVideo();
  const dashSess2 = createPlayerSession('https://media.example', 'dash-isoff', 'live', 'cam', dashVideo2);
  const MediaPlayer2 = makeDashPlayer((err, emitError) => emitError({ error: { code: err.code } }));
  await startPersistentSession(dashSess2, {}, (_, ctx) => startDash(manifest, ctx, 'dash-isoff', async () => ({ MediaPlayer: MediaPlayer2 })));
  dashVideo2.error = { code: 4 };
  dashVideo2.dispatchEvent(new Event('error'));
  assert.equal(dashSess2.state.error, messages.dashUnsupported);
  assert.equal(dashSess2.attempt, null);
  await stopPersistentSession(dashSess2);

  const fmp4Video = fakeVideo();
  const fmp4Sess = createPlayerSession('https://media.example', 'httpfmp4', 'live', 'cam', fmp4Video);
  await startPersistentSession(fmp4Sess, {}, async () => ({ stop() {} }));
  fmp4Video.error = { code: 3 };
  fmp4Video.dispatchEvent(new Event('error'));
  assert.equal(fmp4Sess.state.error, messages.decode);
  assert.equal(fmp4Sess.attempt, null);
  await stopPersistentSession(fmp4Sess);
});
