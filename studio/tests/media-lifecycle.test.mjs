import test from 'node:test';
import assert from 'node:assert/strict';
import { YamsApiClient } from '../src/core/api-client.ts';
import { useStudioStore } from '../src/core/store.ts';
import { publishFromBrowser, useBrowserPublishStore } from '../src/components/drawer/browser-publish-store.ts';
import { uploadCmaf } from '../src/core/media/cmaf-publish.ts';
import { buildMediaCommand, httpPlaybackCommands, shellQuote, cmafLiveCommand } from '../src/core/media/commands.ts';
import { nextPlayableTime, startFmp4 } from '../src/core/media/fmp4-client.ts';
import { readLiveBody } from '../src/core/media/live-body.ts';
import { MediaFailure } from '../src/core/media/media-error.ts';
import messages from '../src/core/media/media-error.zh-CN.json' with { type: 'json' };
import { checkAssetUrl, mediaUrl, compareRequest, currentStreamRoute, streamHref } from '../src/core/media/media-request.ts';
import { openWebRtcResource } from '../src/core/media/webrtc-utils.ts';

const target = { httpBaseUrl: 'https://media.example/proxy', app: 'Live', stream: 'Cam+1' };

test('stream routes preserve case and literal escapes exactly once', () => {
  const stream = '%2F(100%)中 cam+';
  assert.deepEqual(currentStreamRoute(streamHref('Live', stream)), { app: 'Live', stream });
  for (const path of ['/streams/x/%2f', '/streams/x/%', '/streams/x/..', '/streams/x/a/b']) {
    assert.equal(currentStreamRoute(path), null);
  }
  const options = compareRequest(new URLSearchParams('protocol=dash&tracks=video&layer=Base&flv=standard&replayGops=4'));
  assert.deepEqual(options, { protocol: 'dash', options: { tracks: 'video', layer: 'Base' } });
  assert.equal(compareRequest(new URLSearchParams('protocol=constructor')), null);
});

test('a delayed or already consumed play request cannot restart the viewport', () => {
  const state = useStudioStore.getState;
  const request = { app: 'live', stream: 'one', protocol: 'dash', options: { tracks: 'audio' } };
  state().requestStreamPlay(request);
  const old = state().activePlayerRequest.nonce;
  state().requestStreamPlay(request);
  const nonce = state().activePlayerRequest.nonce;
  assert.equal(state().takePlayRequest(old), false);
  assert.equal(state().takePlayRequest(nonce), true);
  assert.equal(state().takePlayRequest(nonce), false);
  assert.deepEqual(state().activePlayerRequest.options, request.options);
  state().setManagementToken('new scope');
  assert.equal(state().activePlayerRequest, null);
});

test('manifest children are confined to the requested stream and origin', () => {
  const manifest = 'https://media.example/p/hls/v1/Live/Cam/master.m3u8?tracks=auto';
  const part = 'layers/q/instances/id/part_1_0.m4s?tracks=video';
  assert.equal(checkAssetUrl(manifest, part), new URL(part, manifest).href);
  assert.match(checkAssetUrl(manifest, 'layers/a%2Fb/instances/id/init.mp4'), /layers\/a%2Fb\//);
  for (const url of ['//foreign.example/a', 'http://media.example/a', '../Other/index.m3u8',
    'https://USER@media.example/p/hls/v1/Live/Cam/x', 'data:text/plain,test', '#secret',
    'index.m3u8?token=secret', 'instances/a%2fb/init.mp4', 's.m4s?tracks=auto&Authorization=private']) {
    assert.throws(() => checkAssetUrl(manifest, url), { code: 'assetScope' });
  }
});

test('a long replay begins at the first playable timestamp and only skips real gaps', () => {
  const ranges = { length: 2, start: i => [3, 31][i], end: i => [29, 50][i] };
  assert.equal(nextPlayableTime(ranges, 0), 3);
  assert.equal(nextPlayableTime(ranges, 4), 4);
  assert.equal(nextPlayableTime(ranges, 29), 31);
  assert.equal(nextPlayableTime(ranges, 32), 32);
  assert.equal(nextPlayableTime(ranges, 51), 51);
});

test('the asynchronous fMP4 pump preserves a browser error without displaying its text', async t => {
  const previous = globalThis.MediaSource;
  globalThis.MediaSource = class extends EventTarget {};
  t.after(() => {
    if (previous === undefined) delete globalThis.MediaSource;
    else globalThis.MediaSource = previous;
  });
  t.mock.method(URL, 'createObjectURL', () => 'blob:PRIVATE');
  const cause = new Error('rtsp://PRIVATE@media.example');
  const result = Promise.withResolvers();
  const handle = startFmp4(target.httpBaseUrl, {
    video: { set src(_) { throw cause; } },
    signal: new AbortController().signal, onError: result.resolve,
  });
  t.after(handle.stop);
  const error = await result.promise;
  assert.equal(error.cause, cause);
  assert.equal(MediaFailure.text(error), messages.mp4Playback);
});

test('MP4 initialization keeps distinct parser failures behind the same reviewed hint', async t => {
  const previous = globalThis.MediaSource;
  globalThis.MediaSource = class extends EventTarget {};
  t.after(() => {
    if (previous === undefined) delete globalThis.MediaSource;
    else globalThis.MediaSource = previous;
  });
  let source;
  t.mock.method(URL, 'createObjectURL', value => { source = value; return 'blob:media'; });
  const headers = [0, 0x82];
  t.mock.method(globalThis, 'fetch', async () =>
    new Response(Uint8Array.of(0, 0, 0, 12, 0x61, 0x76, 0x31, 0x43, headers.shift(), 0, 0, 0)));
  for (const expected of [/marker/, /version 2/]) {
    const result = Promise.withResolvers();
    const handle = startFmp4(target.httpBaseUrl, {
      video: { set src(_) { source.dispatchEvent(new Event('sourceopen')); } },
      signal: new AbortController().signal, onError: result.resolve,
    });
    t.after(handle.stop);
    const error = await result.promise;
    assert.equal(MediaFailure.text(error), messages.mp4Init);
    assert.equal(error.cause.module, 'BoxParser');
    assert.match(error.cause.message, expected);
  }
});

test('a live reader binds its own response ID and cancels on decoder failure, without attaching credentials', async (t) => {
  const ids = [];
  let cancelled = false;
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    assert.equal(init.credentials, 'omit');
    assert.equal(init.redirect, 'error');
    assert.equal(init.headers, undefined);
    return new Response(new ReadableStream({
      start(c) { c.enqueue(new Uint8Array()); c.enqueue(Uint8Array.of(7)); },
      cancel() { cancelled = true; },
    }), { headers: { 'X-Yams-Session-Id': 'own-session' } });
  });
  await assert.rejects(readLiveBody(target.httpBaseUrl, new AbortController().signal,
    id => ids.push(id), data => { assert.equal(data[0], 7); throw Error('decode'); }), /decode/);
  assert.deepEqual(ids, ['own-session']);
  assert.equal(cancelled, true);
});

test('CMAF submits the Blob once and requires the endpoint acknowledgement', async (t) => {
  const file = new Blob(['fragment']);
  let calls = 0;
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    assert.equal(url, 'https://media.example/proxy/cmaf/v1/Live/Cam%2B1');
    assert.equal(init.method, ++calls === 1 ? 'POST' : 'PUT');
    assert.equal(init.body, file);
    assert.equal(init.redirect, 'error');
    assert.equal(init.credentials, 'omit');
    assert.deepEqual(init.headers, { 'Content-Type': 'video/mp4' });
    return new Response('PRIVATE response', { status: calls === 1 ? 200 : 409, statusText: 'PRIVATE' });
  });
  const stop = new AbortController();
  await uploadCmaf(target, file, 'POST', stop.signal);
  await assert.rejects(uploadCmaf(target, file, 'PUT', stop.signal), error => {
    assert.match(MediaFailure.text(error, 'upload'), /HTTP 409/);
    assert.doesNotMatch(MediaFailure.text(error, 'upload'), /PRIVATE/);
    return error.code === 'uploadUnconfirmed';
  });
  await assert.rejects(uploadCmaf(target, new Blob(), 'POST', stop.signal),
    error => MediaFailure.text(error, 'upload') === messages.emptyUpload);
  stop.abort();
  await assert.rejects(uploadCmaf(target, file, 'PUT', stop.signal), { name: 'AbortError' });
  assert.equal(calls, 2);
  assert.match(cmafLiveCommand(target), /--out-protocol cmaf/);
  assert.equal(shellQuote("live/cam'X"), "'live/cam'\\''X'");
});

test('HTTP playback commands and the launch controls use the same protocols and options', () => {
  const options = {
    ...target, endpoints: { httpBaseUrl: target.httpBaseUrl },
    cliVideoCodec: 'h264', cliSource: 'mp4', cliFilePath: "a'b $.mp4", cliRes: '640x360',
    cliFps: 30, cliKbps: 1000, cliProfile: 'main', cliGopSec: 1, cliAudio: 'none',
    playback: { tracks: 'video', replayGops: 3, layer: 'Cam+1', flv: 'standard' },
  };
  const command = buildMediaCommand({ ...options, cliKind: 'cmaf_pub' });
  assert.ok(command.includes(shellQuote(options.cliFilePath)));
  assert.match(command, /-an[\s\\]+-movflags \+empty_moov\+default_base_moof\+frag_keyframe -f mp4 -method POST/);
  assert.ok(command.endsWith("'" + target.httpBaseUrl + "/cmaf/v1/Live/Cam%2B1'"));
  assert.throws(() => buildMediaCommand({ ...options, cliKind: 'cmaf_pub', cliVideoCodec: 'vp8' }), /VP8/);
  assert.deepEqual(httpPlaybackCommands.map(c => c.protocol).sort(), ['dash', 'hls', 'httpflv', 'httpfmp4']);
  for (const { id, protocol } of httpPlaybackCommands) {
    const cmd = buildMediaCommand({ ...options, cliKind: id });
    assert.equal(cmd, 'ffplay ' + shellQuote(mediaUrl(protocol, target, options.playback)));
  }
});

test('the subscriber page budget is per poll, with registration de-duplication across pages', async (t) => {
  let count = 0;
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    const q = new URL(url).searchParams;
    assert.equal(q.get('kind'), 'cmaf_packager_session');
    assert.equal(q.get('include_closed'), 'true');
    assert.equal(q.get('limit'), '200');
    assert.equal(q.get('offset'), String(count * 200));
    assert.equal(init.redirect, 'error');
    const page = count++;
    return Response.json(Array.from({ length: 200 }, (_, i) => ({
      meta: { instance_id: String(page * 199 + i) }, snapshot: { page },
    })));
  });
  const rows = await new YamsApiClient(target.httpBaseUrl).fetchSessions(true, 'cmaf_packager_session');
  assert.equal(count, 5);
  assert.equal(rows.length, 996);
  assert.equal(rows[199].snapshot.page, 1);
});

function fakeCamera(t, stop) {
  const old = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  const capture = { getTracks: () => [{ stop }] };
  Object.defineProperty(globalThis, 'navigator', { configurable: true,
    value: { mediaDevices: { getUserMedia: async () => capture } } });
  t.after(() => {
    if (old) Object.defineProperty(globalThis, 'navigator', old);
    else delete globalThis.navigator;
  });
}

test('disconnect stops capture immediately and closes only the old publisher after readers settle', async (t) => {
  const log = [];
  fakeCamera(t, () => log.push('capture'));
  const start = label => publishFromBrowser({
    ...target, sourceKind: 'camera', label, width: 640, height: 360, fps: 30,
  }, async () => ({ stop: async () => { log.push(label); } }));
  const readers = Promise.withResolvers();
  await start('old');
  const closing = useBrowserPublishStore.getState().stopCurrent(readers.promise);
  assert.deepEqual(log, ['capture']);
  assert.equal(useBrowserPublishStore.getState().active, false);
  await start('new');
  readers.resolve();
  await closing;
  assert.deepEqual(log, ['capture', 'old']);
  assert.equal(useBrowserPublishStore.getState().active, true);
  await useBrowserPublishStore.getState().stopCurrent();
  assert.deepEqual(log, ['capture', 'old', 'capture', 'new']);
});

test('stop during a pending publish releases capture immediately and retires late handles', async (t) => {
  let released = 0;
  let stopped = 0;
  fakeCamera(t, () => ++released);
  const started = Promise.withResolvers();
  const ready = Promise.withResolvers();
  const pending = publishFromBrowser({
    ...target, sourceKind: 'camera', label: 'pending', width: 640, height: 360, fps: 30,
  }, async (stream, status, signal) => {
    started.resolve({ signal, status });
    await ready.promise;
    return { stop: async () => { ++stopped; } };
  });
  const { signal, status } = await started.promise;
  useStudioStore.getState().setManagementToken('another scope');
  assert.equal(signal.aborted, true);
  assert.equal(released, 1);
  status('late');
  ready.resolve();
  assert.equal(await pending, false);
  assert.equal(stopped, 1);
  assert.equal(released, 1);
  const pub = useBrowserPublishStore.getState();
  assert.equal(pub.active, false);
  assert.equal(pub.ownerGeneration, null);
  assert.equal(pub.stateLabel, '待命');
});

test('cancellation after receiving a WHEP resource still performs authenticated cleanup', async (t) => {
  const stop = new AbortController();
  const requests = [];
  const proof = 'B'.repeat(43);
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    requests.push([init.method, new Headers(init.headers).get('authorization')]);
    if (init.method === 'POST') stop.abort();
    else assert.equal(init.signal.aborted, false);
    return new Response('answer', { status: 201,
      headers: { Location: '/resource/id', 'WHEP-Resource-Token': proof } });
  });
  await assert.rejects(openWebRtcResource({ close() {} }, 'https://media.example/whep',
    async () => 'offer', 'whep', stop.signal));
  assert.deepEqual(requests, [['POST', null], ['DELETE', 'Bearer ' + proof]]);
});
