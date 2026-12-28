import test from 'node:test';
import assert from 'node:assert/strict';
import { BoxParser, createFile } from 'mp4box';
import { YamsApiClient } from '../src/core/api-client.ts';
import { useStudioStore } from '../src/core/store.ts';
import { browserPublishTarget, publishFromBrowser, useBrowserPublishStore } from '../src/components/drawer/browser-publish-store.ts';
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
  assert.deepEqual(compareRequest(new URLSearchParams('protocol=dash-isoff&tracks=video&layer=Base&replayGops=4')),
    { protocol: 'dash-isoff', options: { tracks: 'video', layer: 'Base' } });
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

test('fMP4 diagnoses the actual initialization codecs only after MediaSource rejects the combination', async t => {
  const previous = globalThis.MediaSource;
  const probes = [];
  globalThis.MediaSource = class extends EventTarget {
    static isTypeSupported(mime) { probes.push(mime); return false; }
  };
  t.after(() => {
    if (previous === undefined) delete globalThis.MediaSource;
    else globalThis.MediaSource = previous;
  });
  let source, init;
  t.mock.method(URL, 'createObjectURL', value => { source = value; return 'blob:media'; });
  t.mock.method(globalThis, 'fetch', async () => new Response(init));
  for (const [type, codec, issue] of [
    ['ac-3', 'ac-3', 'mp4Ac3Codecs'], ['ec-3', 'ec-3', 'mp4Eac3Codecs'],
    ['mp4a', 'mp4a.6b', 'mp4MpegAudioCodecs'],
    ['mp4a', 'mp4a.69', 'mp4MpegAudioCodecs'], ['Opus', 'opus', 'mp4Codecs'],
  ]) {
    const file = createFile();
    const description = type === 'mp4a' ? new BoxParser.box.esds() : undefined;
    // MPEG-1/2 Audio DecoderConfigDescriptor, without AAC decoder-specific bytes.
    if (description) description.data = Uint8Array.of(3, 21, 0, 1, 0, 4, 13, codec.endsWith('.69') ? 0x69 : 0x6b, 0x15,
      0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 1, 2);
    file.addTrack({ type, hdlr: 'soun', timescale: 48000, samplerate: 48000 * 65536, description });
    init = file.getBuffer().buffer;
    const result = Promise.withResolvers();
    const handle = startFmp4(target.httpBaseUrl, {
      video: { set src(_) { source.dispatchEvent(new Event('sourceopen')); } },
      signal: new AbortController().signal, onError: result.resolve,
    });
    t.after(handle.stop);
    const error = await result.promise;
    assert.equal(probes.shift(), `audio/mp4; codecs="${codec}"`);
    assert.equal(error.code, issue);
    assert.equal(MediaFailure.text(error), messages[issue]);
  }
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

test('a standard FLV 406 explains track selection without displaying foreign response text', async t => {
  let status = 406;
  t.mock.method(globalThis, 'fetch', async () => new Response('PRIVATE_BODY', { status }));
  const run = hint => readLiveBody(target.httpBaseUrl, new AbortController().signal, assert.fail, assert.fail, hint);
  await assert.rejects(run('standardFlvRejected'), error => {
    const message = MediaFailure.text(error);
    for (const field of ['406', 'tracks=video', 'flv=enhanced']) assert.ok(message.includes(field));
    assert.doesNotMatch(message, /PRIVATE_BODY/);
    return true;
  });
  await assert.rejects(run(), { code: 'liveRequest' });
  status = 403;
  await assert.rejects(run('standardFlvRejected'), { code: 'liveRequest' });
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
  assert.deepEqual(httpPlaybackCommands.map(c => c.protocol).sort(), ['dash', 'dash-isoff', 'hls', 'hls-ts', 'httpflv', 'httpfmp4']);
  for (const { id, protocol } of httpPlaybackCommands) {
    const cmd = buildMediaCommand({ ...options, cliKind: id });
    assert.equal(cmd, 'ffplay ' + shellQuote(mediaUrl(protocol, target, options.playback)));
  }
});

test('FFmpeg examples enforce muxer restrictions and let AC-3 packets populate dac3 before moov', () => {
  const options = {
    ...target, endpoints: { httpBaseUrl: target.httpBaseUrl, host: 'localhost', rtmpPort: 1935, rtspPort: 8554 },
    cliVideoCodec: 'h264', cliSource: 'lavfi', cliRes: '640x360', cliFps: 30, cliKbps: 1000,
    cliProfile: 'main', cliGopSec: 1,
  };
  const command = (cliKind, cliAudio) => buildMediaCommand({ ...options, cliKind, cliAudio });
  for (const kind of ['rtmp_pub', 'rtsp_tcp', 'rtsp_udp']) {
    const mp3 = command(kind, 'mp3_128k');
    assert.match(mp3, /-c:a libmp3lame -ar 44100 -ac 2 -b:a 128k/);
    assert.match(mp3, kind === 'rtmp_pub' ? /-f flv/ : /-f rtsp/);
    assert.doesNotMatch(mp3, /-c:a aac/);
  }
  const ac3 = command('cmaf_pub', 'ac3_192k');
  assert.match(ac3, /-c:a ac3 -ar 48000 -ac 2 -b:a 192k/);
  assert.match(ac3, /-movflags \+delay_moov\+default_base_moof\+frag_keyframe -f mp4 -method POST/);
  assert.match(command('rtmp_pub', 'ac3_192k'), /-c:a ac3.*\n.*-f flv -rtmp_enhanced_codecs ac-3/);
  const play = (cliKind, tracks) => buildMediaCommand({
    ...options, cliKind, cliAudio: 'none', media: { audioCodec: 'AC3' }, playback: { tracks, flv: 'standard' },
  });
  assert.match(play('rtmp_play', 'auto'), /ffplay -rtmp_enhanced_codecs ac-3 /);
  assert.doesNotMatch(play('rtmp_play', 'video'), /enhanced_codecs/);
  const eac3 = tracks => buildMediaCommand({
    ...options, cliKind: 'rtmp_play', cliAudio: 'none', media: { audioCodec: 'EAC3' }, playback: { tracks },
  });
  assert.match(eac3('auto'), /ffplay -rtmp_enhanced_codecs ec-3 /);
  assert.doesNotMatch(eac3('video'), /enhanced_codecs/);
  assert.throws(() => play('httpflv_play', 'audio'), { code: 'standardFlvAc3' });
  const dashMp3 = (cliKind, audioSampleRate) => buildMediaCommand({
    ...options, cliKind, cliAudio: 'none', media: { audioCodec: 'MP3', audioSampleRate }, playback: { tracks: 'audio' },
  });
  assert.match(dashMp3('dash-isoff_play', 44100), /manifest-isoff\.mpd\?tracks=audio'/);
  assert.match(dashMp3('dash-isoff_play', 22050), /manifest-isoff\.mpd\?tracks=audio'/);
  assert.throws(() => dashMp3('dash-isoff_play', 8000), { code: 'mp4Mpeg25' });
  assert.throws(() => dashMp3('dash_play', 44100), { code: 'cmafMp3' });
  assert.match(play('httpflv_play', 'video'), /tracks=video/);
  const flvPlay = (playback, videoCodec = 'HEVC') => buildMediaCommand({
    ...options, cliKind: 'httpflv_play', cliAudio: 'none', media: { audioCodec: 'MP3', videoCodec }, playback,
  });
  assert.match(flvPlay(), /flv=enhanced/);
  assert.match(flvPlay({}, 'AVC'), /flv=standard/);
  assert.match(flvPlay({ tracks: 'audio' }), /tracks=audio.*flv=standard/);
  assert.throws(() => flvPlay({ flv: 'standard' }), { code: 'standardFlvVideo' });
  const playVideo = (cliKind, videoCodec, tracks = 'auto') => buildMediaCommand({
    ...options, cliKind, cliAudio: 'none', media: { videoCodec, audioCodec: 'AAC' }, playback: { tracks },
  });
  assert.match(playVideo('hls-ts_play', 'VVC', 'video'), /index-ts\.m3u8\?tracks=video/);
  for (const codec of ['VP8', 'VP9', 'AV1']) {
    assert.throws(() => playVideo('hls-ts_play', codec), { code: 'tsVideo' });
    assert.match(playVideo('hls-ts_play', codec, 'audio'), /tracks=audio/);
  }
  assert.throws(() => playVideo('hls-ts_play', 'AV2'), { code: 'playbackAv2' });
  for (const kind of ['rtmp_play', 'rtsp_play', 'httpflv_play', 'httpfmp4_play', 'hls_play', 'dash_play', 'dash-isoff_play']) {
    assert.throws(() => playVideo(kind, 'AV2'), { code: 'playbackAv2' });
    if (kind === 'rtsp_play') assert.match(playVideo(kind, 'VVC'), /-rtsp_transport tcp/);
    else assert.throws(() => playVideo(kind, 'VVC', 'video'), { code: 'playbackVvc' });
    for (const codec of ['VVC', 'AV2']) assert.match(playVideo(kind, codec, 'audio'), /tracks=audio/);
    assert.match(playVideo(kind, undefined), /ffplay/);
  }
  assert.throws(() => command('cmaf_pub', 'mp3_128k'), { code: 'cmafMp3' });
  for (const kind of ['rtsp_tcp', 'rtsp_udp']) {
    assert.throws(() => command(kind, 'ac3_192k'), { code: 'ffmpegRtpAc3' });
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

for (const [protocol, other] of [['whip', 'moq'], ['moq', 'whip']]) {
  test(`a same-name ${other} start preserves the pending and active ${protocol} publisher`, async t => {
    const state = useBrowserPublishStore.getState;
    t.after(() => state().stopCurrent());
    const stop = t.mock.fn(async () => {});
    const release = t.mock.fn();
    fakeCamera(t, release);
    const capture = t.mock.method(navigator.mediaDevices, 'getUserMedia');
    const input = { ...target, protocol, sourceKind: 'camera', label: 'live', width: 640, height: 360, fps: 30 };
    const ready = Promise.withResolvers();
    const opening = publishFromBrowser(input, () => ready.promise);
    const pending = state();
    const connect = t.mock.fn(async () => ({ stop }));
    const blocked = async () => {
      const before = state();
      const { app, stream } = input;
      assert.equal(browserPublishTarget(before, protocol, app, stream).publisher, before);
      assert.deepEqual(browserPublishTarget(before, other, app, stream), { publisher: null, blockedBy: protocol });
      assert.deepEqual(browserPublishTarget(before, other, app.toLowerCase(), stream), { publisher: null, blockedBy: null });
      assert.equal(await publishFromBrowser({ ...input, protocol: other }, connect), false);
      assert.equal(state(), before);
      assert.equal(connect.mock.callCount(), 0);
      assert.equal(release.mock.callCount(), 0);
      assert.equal(stop.mock.callCount(), 0);
    };
    assert.equal(pending.connecting, true);
    assert.equal(pending.protocol, protocol);
    assert.notEqual(pending.attemptId, null);
    await blocked();
    ready.resolve({ stop });
    assert.equal(await opening, true);
    assert.equal(state().active, true);
    assert.equal(state().attemptId, pending.attemptId);
    await blocked();
    assert.equal(capture.mock.callCount(), 1);

    // A button rendered during setup still owns this exact attempt after it connects.
    await pending.finishCurrent();
    assert.equal(state().protocol, null);
    assert.equal(state().attemptId, null);
    assert.equal(release.mock.callCount(), 1);
    assert.equal(stop.mock.callCount(), 1);
    assert.equal(await publishFromBrowser({ ...input, protocol: other }, connect), true);
    assert.equal(state().protocol, other);
    await pending.finishCurrent();
    assert.equal(state().active, true);
    await state().finishCurrent();
    assert.equal(release.mock.callCount(), 2);
    assert.equal(stop.mock.callCount(), 2);
  });
}

test('buttons and callbacks from a retired attempt cannot stop an identical republish', async t => {
  const state = useBrowserPublishStore.getState;
  t.after(() => state().stopCurrent());
  const log = [];
  fakeCamera(t, () => log.push('capture'));
  const input = { ...target, protocol: 'whip', sourceKind: 'camera', label: 'live', width: 640, height: 360, fps: 30 };
  const first = Promise.withResolvers();
  const ready = Promise.withResolvers();
  const opening = publishFromBrowser(input, async (_, status, signal, fail) => {
    first.resolve({ status, signal, fail });
    await ready.promise;
    return { stop: async () => { log.push('late'); } };
  });
  const { status, signal, fail } = await first.promise;
  const pending = state();
  await pending.finishCurrent();
  assert.equal(signal.aborted, true);
  const start = name => publishFromBrowser(input, async () => ({
    sessionId: 'same-id', stop: async () => { log.push(name); },
  }));
  assert.equal(await start('one'), true);
  const old = state();
  assert.equal(await start('two'), true);
  const current = state();
  assert.notEqual(current.attemptId, old.attemptId);
  ready.resolve();
  assert.equal(await opening, false);
  status('late');
  fail('late');
  await pending.finishCurrent();
  await old.finishCurrent();
  await old.stopCurrent();
  assert.equal(state(), current);
  assert.deepEqual(log, ['capture', 'capture', 'one', 'late']);
  await current.finishCurrent();
  await current.finishCurrent();
  assert.deepEqual(log, ['capture', 'capture', 'one', 'late', 'capture', 'two']);
});

test('a different stream can switch protocols while a cancelled capture settles', async t => {
  const state = useBrowserPublishStore.getState;
  t.after(() => state().stopCurrent());
  const release = t.mock.fn();
  fakeCamera(t, release);
  const requested = Promise.withResolvers();
  const capture = Promise.withResolvers();
  t.mock.method(navigator.mediaDevices, 'getUserMedia', () => {
    requested.resolve();
    return capture.promise;
  }, { times: 1 });
  const input = { ...target, protocol: 'whip', sourceKind: 'camera', label: 'live', width: 640, height: 360, fps: 30 };
  const pending = publishFromBrowser(input, () => assert.fail('cancelled camera must not connect'));
  await requested.promise;
  const old = state();
  const stop = t.mock.fn(async () => {});
  assert.equal(await publishFromBrowser({ ...input, protocol: 'moq', stream: 'new' }, async () => ({ stop })), true);
  const current = state();
  await old.finishCurrent();
  const lateStop = t.mock.fn();
  capture.resolve({ getTracks: () => [{ stop: lateStop }] });
  assert.equal(await pending, false);
  assert.equal(lateStop.mock.callCount(), 1);
  assert.equal(state(), current);
  assert.equal(stop.mock.callCount(), 0);
  assert.equal(release.mock.callCount(), 0);
  await current.finishCurrent();
  assert.equal(stop.mock.callCount(), 1);
  assert.equal(release.mock.callCount(), 1);
});

test('disconnect stops capture immediately and closes only the old publisher after readers settle', async (t) => {
  const log = [];
  fakeCamera(t, () => log.push('capture'));
  const start = label => publishFromBrowser({
    ...target, protocol: 'whip', sourceKind: 'camera', label, width: 640, height: 360, fps: 30,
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
  await useBrowserPublishStore.getState().finishCurrent();
  assert.deepEqual(log, ['capture', 'old', 'capture', 'new']);
});

test('stop during a pending publish releases capture immediately and retires late handles', async (t) => {
  let released = 0;
  let stopped = 0;
  fakeCamera(t, () => ++released);
  const started = Promise.withResolvers();
  const ready = Promise.withResolvers();
  const pending = publishFromBrowser({
    ...target, protocol: 'whip', sourceKind: 'camera', label: 'pending', width: 640, height: 360, fps: 30,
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
