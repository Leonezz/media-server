import assert from 'node:assert/strict';
import { setImmediate } from 'node:timers/promises';
import test from 'node:test';
import { useStudioStore } from '../src/core/store.ts';
import { AccessError } from '../src/core/api-client.ts';
import { HttpError } from '../src/core/request-error.ts';
import { startMoqPlay } from '../src/core/media/moq-play-client.ts';
import { startMoqPublish } from '../src/core/media/moq-publish-client.ts';
import { MediaFailure } from '../src/core/media/media-error.ts';
import messages from '../src/core/media/media-error.zh-CN.json' with { type: 'json' };
import {
  encodeFramedControlMessage, encodeSubgroupHeader, encodeSubgroupObject, encodeUtf8,
  encodeSetupMessage, encodeSubscribeRequest, encodeFullTrackName, MoqStreamReader, encodeVi64, tryDecodeVi64,
  MSG_SETUP, MSG_SUBSCRIBE_OK, MSG_PUBLISH_OK, MSG_REQUEST_ERROR, tryDecodeVarInt,
} from '../src/core/media/moq-wire.ts';

test('vi64 accepts all prefix widths and waits for every required octet', () => {
  for (const [value, raw] of [
    [37n, [0x25]], [15_293n, [0xbb, 0xbd]], [226_442_877n, [0xed, 0x7f, 0x3e, 0x7d]],
    [2_893_212_287_960n, [0xfa, 0xa1, 0xa0, 0xe4, 3, 0xd8]], [(1n << 64n) - 1n, Array(9).fill(0xff)],
  ]) {
    assert.deepEqual([...encodeVi64(value)], raw);
    assert.deepEqual(tryDecodeVi64(Uint8Array.from(raw)), { value, bytesRead: raw.length });
  }
  assert.deepEqual(tryDecodeVi64(Uint8Array.of(0x80, 37)), { value: 37n, bytesRead: 2 });
  for (let width = 1; width <= 9; width++) {
    const value = 1n << BigInt(7 * (width - 1));
    const bytes = encodeVi64(value);
    assert.equal(bytes.length, width);
    for (let cut = 0; cut < width; cut++) assert.equal(tryDecodeVi64(bytes.subarray(0, cut)), null);
    assert.deepEqual(tryDecodeVi64(bytes), { value, bytesRead: width });
  }
  assert.throws(() => encodeVi64(-1), RangeError);
  assert.throws(() => encodeVi64(1n << 64n), RangeError);
});

test('MoQ keeps QUIC request fields separate from vi64 setup and track names', () => {
  const setup = encodeSetupMessage('/moq');
  assert.deepEqual([...setup.slice(0, 2)], [0x6f, 0x00]);
  assert.deepEqual([...setup.slice(4, 13)], [1, 4, 47, 109, 111, 113, 1, 0x80, 0x80]);
  const name = encodeFullTrackName(['x'.repeat(64)], 'y'.repeat(128));
  assert.deepEqual([...name.slice(0, 2)], [1, 64]);
  assert.deepEqual([...name.slice(66, 68)], [0x80, 0x80]);
  assert.throws(() => encodeFullTrackName(['a', ''], 'video'), RangeError);
  assert.throws(() => encodeFullTrackName(['é'.repeat(2048)], 'v'), RangeError);
  const request = encodeSubscribeRequest({ requestId: 128, namespace: ['a'], trackName: 'b', priority: 128 });
  assert.deepEqual([...request.slice(3)], [0x40, 0x80, 1, 1, 97, 1, 98, 2, 0x20, 0x40, 0x80, 1, 1, 2]);
});

function subgroupReader(bytes) {
  return new MoqStreamReader(new ReadableStream({ start(controller) {
    for (const byte of bytes) controller.enqueue(Uint8Array.of(byte));
    controller.close();
  } }));
}

test('MoQ reads the Rust subgroup vectors one byte at a time and writes matching LOC properties', async () => {
  // Same independent bytes as formats/moq/src/tests.rs, including the First Object bit.
  const reader = subgroupReader([0x70, 64, 0x80, 0x80]);
  assert.deepEqual(await reader.readSubgroupHeader(), { trackAlias: 64, groupId: 128, hasProperties: false });
  const record = [0, 5, 8, 64, 8, 0x80, 0x80, 1, 120];
  assert.deepEqual([...encodeSubgroupObject({
    objectIdDelta: 0, hasProperties: true,
    properties: [{ key: 8, varint: 64 }, { key: 16, varint: 128 }], payload: Uint8Array.of(120),
  })], record);
  const obj = await subgroupReader(record).readSubgroupObject(true);
  assert.equal(obj.timestampUs, 2_000_000);
  assert.equal(obj.timescale, 64);
  assert.deepEqual([...obj.payload], [120]);
});

test('MoQ rejects invalid or incomplete objects instead of consuming the next record', async () => {
  for (const bytes of [
    [0, 0, 0, 1], // FETCH-only status
    [0, 2, 16, 1, 0, 3], // properties on EndOfGroup
    [0, 2, 8, 0, 1, 120], // zero timescale
    [0, 2, 16, 0x80, 1, 120], // truncated LOC value inside a bounded block
    [0, 0, 0x81], // truncated vi64
    [0, 0, 2, 120], // truncated payload
    [0, 0, 0xe1, 0, 0, 0], // 16 MiB plus framing
  ]) {
    await assert.rejects(subgroupReader(bytes).readSubgroupObject(true), RangeError);
  }
});

test('MoQ preserves payload boundaries, frame marking and timestamps across adjacent objects', async () => {
  const header = [0x59, 1, 0x80, 0x80, 32];
  const payload = new Uint8Array(256).fill(0xaa);
  const bytes = [0, 10, 8, 0xcf, 0x42, 0x40, 1, 1, 0xe8, 7, 0x80, 0x80, 0x81, 0, ...payload];
  assert.deepEqual([...encodeSubgroupHeader({
    trackAlias: 1, groupId: 128, hasProperties: true, endOfGroupOnFin: true, priority: 32,
  })], header);
  assert.deepEqual([...encodeSubgroupObject({
    objectIdDelta: 0, hasProperties: true,
    properties: [{ key: 8, varint: 1_000_000 }, { key: 9, bytes: Uint8Array.of(0xe8) }, { key: 16, varint: 128 }],
    payload,
  })], bytes);
  const reader = subgroupReader([...header, ...bytes, 0, 0, 0, 3]);
  assert.deepEqual(await reader.readSubgroupHeader(), { trackAlias: 1, groupId: 128, hasProperties: true });
  const obj = await reader.readSubgroupObject(true);
  assert.equal(obj.timestampUs, 128);
  assert.ok(obj.isKeyFrame);
  assert.deepEqual(obj.payload, payload);
  assert.equal((await reader.readSubgroupObject(true)).payload.length, 0);
  assert.equal(await reader.readSubgroupObject(true), null);
});

const target = { httpBaseUrl: useStudioStore.getState().targets[0].httpBaseUrl, app: 'live', stream: 'cam' };
const publish = {
  ...target, width: 320, height: 180, fps: 25, maxBitrateKbps: 500, audioCodec: 'none',
  mediaStream: { getVideoTracks: () => [{}], getAudioTracks: () => [] },
};

// Browser doubles deliberately leave outstanding reads pending on WT.close().
// Teardown must not depend on a network reply or on a decoder flushing its queue.
function fixture(t, { publishing = false, stall, reject, mismatch, refusalCode = 4, configureFails = false } = {}) {
  const entered = Promise.withResolvers();
  const remote = Promise.withResolvers();
  const audioReady = Promise.withResolvers();
  const videoReady = Promise.withResolvers();
  const calls = { closes: 0, requests: 0, tracks: 0, audioCloses: 0, encoders: 0, errors: [] };
  class Stream {
    constructor(kind) { this.tracks = kind ? [{ kind, stop() { calls.tracks++; } }] : []; }
    getTracks() { return this.tracks; }
    getAudioTracks() { return this.tracks.filter(t => t.kind === 'audio'); }
    getVideoTracks() { return this.tracks.filter(t => t.kind === 'video'); }
    addTrack(track) { this.tracks.push(track); }
    removeTrack(track) { this.tracks = this.tracks.filter(t => t !== track); }
  }
  let incoming;
  const profile = {
    ...target, tracks: 'video', onError: message => calls.errors.push(message),
  };
  function install(key, value) {
    const prior = globalThis[key];
    globalThis[key] = value;
    t.after(() => { if (prior === undefined) delete globalThis[key]; else globalThis[key] = prior; });
  }
  t.mock.method(globalThis, 'fetch', async () => Response.json({
    enabled: true, port: 4433, webtransport_path: '/moq', cert_sha256_hashes: [],
  }));
  install('WebTransport', class {
    ready = Promise.resolve();
    closed = remote.promise;
    incomingUnidirectionalStreams = new ReadableStream({ start(c) { incoming = c; } });
    close() { calls.closes++; remote.resolve(); }
    async createBidirectionalStream() {
      const i = calls.requests++;
      const refused = Array.isArray(reject) ? reject.includes(i) : i === reject;
      const response = i === 0 ? MSG_SETUP : refused ? MSG_REQUEST_ERROR :
        publishing ? MSG_PUBLISH_OK : MSG_SUBSCRIBE_OK;
      let reply;
      const readable = new ReadableStream({ start(c) { reply = c; } });
      const writable = new WritableStream({ write(data) {
        if (i === stall) { entered.resolve(reply); return; }
        const id = i === 0 ? 0 : Number(tryDecodeVarInt(data, tryDecodeVarInt(data).bytesRead + 2).value);
        const payload = new Uint8Array([i === mismatch ? id + 2 : id, refused ? refusalCode : i]);
        reply.enqueue(encodeFramedControlMessage(response, payload));
      } });
      return { readable, writable };
    }
  });
  install('document', { createElement: () => ({
    getContext: () => ({ fillRect() {}, drawImage() {} }), captureStream: () => new Stream('video'),
  }) });
  install('MediaStream', Stream);
  install('AudioContext', class {
    createMediaStreamDestination() { return { stream: new Stream('audio') }; }
    createBuffer() { return { copyToChannel() {}, duration: 0.02 }; }
    createBufferSource() { return { connect() {}, start() {} }; }
    async close() { calls.audioCloses++; }
  });
  for (const [name, ready] of [['AudioDecoder', audioReady], ['VideoDecoder', videoReady]]) {
    install(name, class {
      constructor({ output }) { this.output = output; }
      configure() { this.state = 'configured'; ready.resolve(this); }
      close() { this.state = 'closed'; }
    });
  }
  install('VideoEncoder', class {
    constructor({ output }) { calls.output = output; }
    configure() { if (configureFails) throw new Error('encoder unavailable'); }
    close() { calls.encoders++; }
  });
  install('MediaStreamTrackProcessor', class { readable = new ReadableStream(); });
  function catalog(names = ['video', 'audio'], isComplete = true, groupId = 0) {
    const props = { hasProperties: true, trackAlias: 1, groupId, priority: 0, endOfGroupOnFin: true };
    const tracks = names.map(name => typeof name === 'string'
      ? { name, codec: name === 'video' ? 'vp8' : 'opus' } : name);
    const payload = encodeUtf8(JSON.stringify({ isComplete, tracks }));
    incoming.enqueue(new ReadableStream({ start(c) {
      c.enqueue(encodeSubgroupHeader(props));
      c.enqueue(encodeSubgroupObject({ ...props, objectIdDelta: 0, payload, properties: [] }));
      c.close();
    } }));
  }
  return { calls, profile, entered, remote, catalog, audioReady, videoReady };
}

test('audio-only SUBSCRIBE refusal fails setup and releases its synthetic audio stream', async t => {
  const { calls, profile } = fixture(t, { reject: 2 });
  await assert.rejects(startMoqPlay({ ...profile, tracks: 'audio' }), error => {
    assert.equal(MediaFailure.text(error), `SUBSCRIBE 'audio' ${messages.trackRefused} (code=4)`);
    return error.code === 'trackRefused';
  });
  assert.equal(calls.audioCloses, 1);
  assert.equal(calls.tracks, 1);
  assert.equal(calls.closes, 1);
  assert.deepEqual(calls.errors, []);
});

for (const publishing of [false, true]) {
  const action = publishing ? 'PUBLISH' : 'SUBSCRIBE';
  const start = publishing ? startMoqPublish : startMoqPlay;
  test(`cancelling pending ${action} ends setup before a late server reply`, async t => {
    const { entered, calls, profile } = fixture(t, { publishing, stall: 1 });
    const controller = new AbortController();
    const opening = start({ ...profile, ...(publishing ? publish : {}), signal: controller.signal });
    const reply = await entered.promise;
    const cancelled = assert.rejects(opening, { name: 'AbortError' });
    controller.abort();
    assert.equal(calls.closes, 1);
    await cancelled;
    if (reply.desiredSize !== 0) {
      reply.enqueue(encodeFramedControlMessage(publishing ? MSG_PUBLISH_OK : MSG_SUBSCRIBE_OK, new Uint8Array([0, 1])));
    }
    await setImmediate();
    assert.equal(calls.requests, 2);
    assert.deepEqual(calls.errors, []);
  });

  test(`setup deadline also covers ${action} after SETUP succeeded`, async t => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { entered, calls, profile } = fixture(t, { publishing, stall: 2 });
    const opening = start({ ...profile, ...(publishing ? publish : {}) });
    await entered.promise;
    t.mock.timers.tick(12001);
    assert.equal(calls.closes, 1);
    await assert.rejects(opening, { code: 'moqSetupTimeout' });
  });
}

test('a post-PUBLISH encoder error releases all acquired resources', async t => {
  const { calls } = fixture(t, { publishing: true, configureFails: true });
  await assert.rejects(startMoqPublish(publish), error => {
    assert.match(error.cause.message, /encoder unavailable/);
    return MediaFailure.text(error, 'publish') === messages.moqVideoEncode;
  });
  assert.equal(calls.closes, 1);
  assert.equal(calls.encoders, 1);
});

test('MoQ discovery preserves the HTTP cause and exposes only its status', async t => {
  const { calls, profile } = fixture(t);
  for (const status of [401, 403, 429, 503]) {
    globalThis.fetch.mock.mockImplementation(async () => new Response('PRIVATE', { status }));
    await assert.rejects(startMoqPlay(profile), error => {
      assert.ok(error.cause instanceof HttpError);
      assert.equal(error.cause instanceof AccessError, status === 401 || status === 403);
      assert.equal(error.cause.status, status);
      return MediaFailure.text(error) === messages.moqUnavailable + ` (HTTP ${status})`;
    });
  }
  assert.equal(calls.requests, 0);
});

test('peer track and decoder details never reach a live MoQ hint', async t => {
  const { calls, profile, catalog } = fixture(t);
  const cause = new DOMException('PRIVATE codec rejected', 'NotSupportedError');
  t.mock.method(globalThis.VideoDecoder.prototype, 'configure', ({ codec }) => {
    assert.equal(codec, 'PRIVATE codec');
    throw cause;
  });
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  catalog([{ role: 'video', name: 'PRIVATE track', codec: 'PRIVATE codec' }]);
  await setImmediate();
  assert.equal(calls.errors.length, 1);
  assert.equal(calls.errors[0].cause, cause);
  assert.equal(MediaFailure.text(calls.errors[0]), messages.moqVideoConfig);
  assert.equal(calls.closes, 1);
});

for (const [tracks, codec, code] of [
  ['video', 'vp8', 'moqVideoConfig'],
  ['audio', 'opus', 'moqAudioConfig'],
]) {
  test(`invalid Base64 on the selected ${tracks} track fails configuration immediately`, async t => {
    const { calls, profile, catalog } = fixture(t);
    const player = await startMoqPlay({ ...profile, tracks });
    t.after(player.stop);
    catalog([{ role: tracks, codec, initData: 'PRIVATE!' }]);
    await setImmediate();
    assert.equal(calls.errors.length, 1);
    const [error] = calls.errors;
    assert.equal(error.code, code);
    assert.equal(error.cause.name, 'InvalidCharacterError');
    assert.equal(MediaFailure.text(error), messages[code]);
    assert.equal(calls.closes, 1);
    await player.stop();
    assert.equal(calls.closes, 1);
    assert.equal(calls.errors.length, 1);
  });
}

for (const codec of ['mp3', 'mp4a.6B', 'mp4a.69', 'ac-3', 'AC3']) {
  test(`MoQ rejects selected ${codec} from the catalog before configuring a decoder`, async t => {
    const { calls, profile, catalog } = fixture(t);
    const configure = t.mock.method(globalThis.AudioDecoder.prototype, 'configure');
    const player = await startMoqPlay({ ...profile, tracks: 'auto' });
    t.after(player.stop);
    catalog(['video', { role: 'audio', codec }]);
    await setImmediate();
    assert.equal(configure.mock.callCount(), 0);
    assert.equal(calls.errors.length, 1);
    assert.match(MediaFailure.text(calls.errors[0]), codec.startsWith('mp4a.') ? /MoQ.*MPEG Audio/ : /MoQ.*(MP3|AC-3)/);
    assert.equal(calls.closes, 1);
    assert.equal(calls.audioCloses, 1);
  });
}

test('video-only MoQ does not reject an unselected AC-3 track', async t => {
  const { calls, profile, catalog, videoReady } = fixture(t);
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  catalog(['video', { role: 'audio', codec: 'ac-3' }]);
  await videoReady.promise;
  assert.deepEqual(calls.errors, []);
  assert.equal(calls.closes, 0);
});

test('invalid Base64 on optional audio leaves video active and cancellation silent', async t => {
  const { calls, profile, catalog, videoReady } = fixture(t);
  const decoded = [];
  const controller = new AbortController();
  const player = await startMoqPlay({ ...profile, tracks: 'auto', signal: controller.signal,
    onDecoded: kind => decoded.push(kind) });
  t.after(player.stop);
  catalog(['video', { role: 'audio', codec: 'opus', initData: 'PRIVATE!' }]);
  const video = await videoReady.promise;
  await setImmediate();
  video.output({ displayWidth: 320, displayHeight: 180, close() {} });
  assert.deepEqual(decoded, ['video']);
  assert.equal(calls.closes, 0);
  controller.abort();
  assert.equal(calls.closes, 1);
  assert.deepEqual(calls.errors, []);
});

test('auto waits for decoded video even if audio starts first, and ignores stale callbacks', async t => {
  const { calls, profile, catalog, audioReady, videoReady } = fixture(t);
  const decoded = [];
  const controller = new AbortController();
  const player = await startMoqPlay({ ...profile, tracks: 'auto', signal: controller.signal,
    onDecoded: kind => decoded.push(kind) });
  t.after(player.stop);
  catalog();
  const video = await videoReady.promise;
  const audio = await audioReady.promise;
  assert.deepEqual(decoded, []);
  const frame = { displayWidth: 320, displayHeight: 180, close() {} };
  const samples = { numberOfChannels: 1, numberOfFrames: 960, sampleRate: 48000, copyTo() {}, close() {} };
  audio.output(samples);
  assert.deepEqual(decoded, []);
  video.output(frame);
  video.output(frame);
  audio.output(samples);
  assert.deepEqual(decoded, ['video']);
  controller.abort();
  assert.equal(calls.closes, 1);
  assert.equal(video.state, 'closed');
  assert.equal(audio.state, 'closed');
  let released = 0;
  video.output({ close() { released++; } });
  assert.equal(released, 1);
  await player.stop();
  assert.equal(calls.closes, 1);
  assert.deepEqual(calls.errors, []);
});

for (const reject of [undefined, 2]) {
  test(`auto uses decoded audio when video is absent from ${reject ? 'SUBSCRIBE' : 'a complete catalog'}`, async t => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    let now = 0;
    t.mock.method(performance, 'now', () => now);
    const { calls, profile, catalog, audioReady } = fixture(t, { reject });
    const decoded = [];
    const player = await startMoqPlay({ ...profile, tracks: reject ? 'auto' : undefined,
      onDecoded: kind => decoded.push(kind) });
    t.after(player.stop);
    catalog(['audio'], !reject);
    const audio = await audioReady.promise;
    assert.equal(player.stream.getVideoTracks().length, 0);
    assert.equal(player.stream.getAudioTracks().length, 1);
    assert.deepEqual(decoded, []);
    for (let i = 0; i < 2; i++) {
      now += 24000;
      t.mock.timers.tick(24000);
      audio.output({ numberOfChannels: 1, numberOfFrames: 960, sampleRate: 48000, copyTo() {}, close() {} });
    }
    assert.deepEqual(decoded, ['audio']);
    assert.deepEqual(calls.errors, []);
    assert.equal(calls.closes, 0);
  });
}

for (const [tracks, reject, refusalCode, message] of [
  ['video', 2, 4, /video.*code=4/],
  ['auto', 2, 1, /video.*code=1/],
  ['auto', [2, 3], 4, /audio.*code=4/],
]) {
  test(`${tracks} refuses missing or denied required tracks (${reject}, code=${refusalCode})`, async t => {
    const { calls, profile } = fixture(t, { reject, refusalCode });
    await assert.rejects(startMoqPlay({ ...profile, tracks }), message);
    assert.equal(calls.requests, Array.isArray(reject) ? 4 : 3);
    assert.equal(calls.closes, 1);
  });
}

test('partial and stale catalogs cannot demote a declared video track', async t => {
  const { profile, catalog, audioReady, videoReady } = fixture(t);
  const decoded = [];
  const player = await startMoqPlay({ ...profile, tracks: 'auto', onDecoded: kind => decoded.push(kind) });
  t.after(player.stop);
  catalog(['audio'], false);
  const audio = await audioReady.promise;
  const samples = { numberOfChannels: 1, numberOfFrames: 960, sampleRate: 48000, copyTo() {}, close() {} };
  audio.output(samples);
  assert.deepEqual(decoded, []);
  catalog(['video', 'audio'], true, 2);
  const video = await videoReady.promise;
  catalog(['audio'], true, 1);
  await setImmediate();
  audio.output(samples);
  assert.deepEqual(decoded, []);
  video.output({ displayWidth: 320, displayHeight: 180, close() {} });
  assert.deepEqual(decoded, ['video']);
});

test('an early audio-only catalog cannot turn a pending video authorization failure into playback', async t => {
  const { calls, profile, catalog, audioReady, entered } = fixture(t, { stall: 2 });
  const decoded = [];
  const opening = startMoqPlay({ ...profile, tracks: 'auto', onDecoded: kind => decoded.push(kind) });
  const reply = await entered.promise;
  catalog(['audio']);
  const audio = await audioReady.promise;
  audio.output({ numberOfChannels: 1, numberOfFrames: 960, sampleRate: 48000, copyTo() {}, close() {} });
  reply.enqueue(encodeFramedControlMessage(MSG_REQUEST_ERROR, new Uint8Array([2, 1])));
  await assert.rejects(opening, /video.*code=1/);
  assert.deepEqual(decoded, []);
  assert.equal(calls.requests, 3);
  assert.equal(calls.closes, 1);
});

test('a complete catalog without playable tracks fails even if both subscriptions succeeded', async t => {
  const { calls, profile, catalog } = fixture(t);
  const player = await startMoqPlay({ ...profile, tracks: 'auto' });
  t.after(player.stop);
  catalog([]);
  await setImmediate();
  assert.equal(calls.closes, 1);
  assert.equal(MediaFailure.text(calls.errors[0]), messages.moqNoTracks);
});

test('remote termination reports one error and tears down a live publisher', async t => {
  const { calls, profile, remote } = fixture(t, { publishing: true });
  const handle = await startMoqPublish({ ...publish, onError: profile.onError });
  const cause = new Error('unexpected disconnect wt://PRIVATE@media.example/path');
  remote.reject(cause);
  await setImmediate();
  assert.equal(calls.errors.length, 1);
  assert.equal(calls.errors[0].cause, cause);
  assert.equal(MediaFailure.text(calls.errors[0]), messages.moqClosed);
  assert.equal(calls.encoders, 1);
  await handle.stop();
  assert.equal(calls.closes, 1);
});

test('media deadline is not a session lifetime and audio cannot keep stalled video alive', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let now = 0;
  t.mock.method(performance, 'now', () => now);
  const advance = ms => { now += ms; t.mock.timers.tick(ms); };
  const { calls, profile, catalog, audioReady, videoReady } = fixture(t);
  const player = await startMoqPlay({ ...profile, tracks: 'auto' });
  catalog();
  const video = await videoReady.promise;
  const audio = await audioReady.promise;
  advance(24000);
  video.output({ displayWidth: 320, displayHeight: 180, close() {} });
  advance(24000);
  assert.equal(calls.closes, 0);
  audio.output({ numberOfChannels: 1, numberOfFrames: 960, sampleRate: 48000, copyTo() {}, close() {} });
  advance(6001);
  assert.equal(calls.closes, 1);
  assert.equal(MediaFailure.text(calls.errors[0]), messages.moqMediaTimeout);
  await player.stop();
  assert.equal(calls.errors.length, 1);
});

test('optional audio rejection still allows video, and explicit stop never reports remote failure', async t => {
  const { calls, profile } = fixture(t, { reject: 3 });
  const player = await startMoqPlay({ ...profile, tracks: 'auto' });
  await Promise.all([player.stop(), player.stop()]);
  assert.equal(calls.closes, 1);
  assert.deepEqual(calls.errors, []);
});

test('only an absent optional audio track permits video-only fallback, never a denied request', async t => {
  const { calls, profile } = fixture(t, { reject: 3, refusalCode: 1 });
  await assert.rejects(startMoqPlay({ ...profile, tracks: 'auto' }), /audio.*code=1/);
  assert.equal(calls.closes, 1);
});

test('a delayed response for a different request cannot install a track alias', async t => {
  const { calls, profile } = fixture(t, { mismatch: 2 });
  await assert.rejects(startMoqPlay(profile), { code: 'moqRequestId' });
  assert.equal(calls.closes, 1);
});

test('reject an oversized encoder output before copying it, and ignore any later output', async t => {
  const { calls, profile } = fixture(t, { publishing: true });
  const handle = await startMoqPublish({ ...publish, onError: profile.onError });
  const chunk = { byteLength: 8 * 1024 * 1024 + 1, copyTo() { assert.fail('unexpected copy'); } };
  calls.output(chunk);
  calls.output(chunk);
  assert.equal(calls.errors.length, 1);
  assert.equal(MediaFailure.text(calls.errors[0]), messages.moqBacklog);
  assert.equal(calls.closes, 1);
  await handle.stop();
});

test('cancelling capability detection before discovery prevents late publish attempts', async t => {
  const { calls } = fixture(t, { publishing: true });
  const controller = new AbortController();
  const codec = Promise.withResolvers();
  globalThis.VideoEncoder.isConfigSupported = () => codec.promise;
  const opening = startMoqPublish({ ...publish, signal: controller.signal });
  controller.abort();
  await assert.rejects(opening, { name: 'AbortError' });
  codec.resolve({ supported: true, config: { codec: 'vp8' } });
  await setImmediate();
  assert.equal(calls.requests, 0);
  assert.equal(calls.closes, 0);
});
