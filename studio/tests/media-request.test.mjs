import assert from 'node:assert/strict';
import test from 'node:test';
import { useStudioStore } from '../src/core/store.ts';
import { isLocalServerInfo, localServerOrigin } from '../src/core/hosted.ts';
import { PLAYBACK, availablePlayback, availablePublish, mediaUrl, moqNamespace, moqTransportUrl, resolveMoqEndpoint, playbackQuery, streamPath } from '../src/core/media/media-request.ts';
import { openWebRtcResource } from '../src/core/media/webrtc-utils.ts';
import { MediaFailure } from '../src/core/media/media-error.ts';
import { flvMode, frameAudioCodec, playbackIssue, playbackMedia } from '../src/core/media/audio-codec.ts';
import messages from '../src/core/media/media-error.zh-CN.json' with { type: 'json' };

const target = { httpBaseUrl: 'https://media.example/prefix/', app: '中文 +', stream: '%2F.flv' };

test('hosted Studio accepts only explicit loopback origins and a YAMS discovery response', () => {
  assert.equal(localServerOrigin(' http://127.0.0.1:8000/ '), 'http://127.0.0.1:8000');
  assert.equal(localServerOrigin('https://[::1]:443'), 'https://[::1]');
  assert.equal(localServerOrigin('http://localhost:9999'), 'http://localhost:9999');
  for (const value of [
    'http://127.0.0.1:0', 'http://localhost:65536', 'http://0.0.0.0', 'http://192.168.0.1',
    'http://user:pass@localhost:8000', 'http://localhost.evil.example', 'http://localhost/?token=abc',
    'http://0x7f000001', 'http://127.1', 'ftp://localhost', 'http://localhost#', 'http://localhost/abc',
  ]) assert.equal(localServerOrigin(value), null, value);
  const endpoint = { enabled: true, port: 8000 };
  const info = { version: '0.1.0', http: endpoint, rtmp: endpoint, rtsp: endpoint, webrtc_udp: endpoint };
  assert.equal(isLocalServerInfo(info), true);
  assert.equal(isLocalServerInfo({ ...info, rtsp: { enabled: false, port: 0 } }), true);
  assert.equal(isLocalServerInfo({ ...info, http_media: { playback: ['hls'], publish: [] } }), true);
  for (const other of [
    null, {}, { version: '1.0' }, { ...info, http: { enabled: false } }, { ...info, rtmp: null },
    { ...info, http: { enabled: true, port: 65536 } }, { ...info, http_media: { playback: 'hls' } },
    { ...info, http_media: { playback: [], publish: [true] } },
  ]) {
    assert.equal(isLocalServerInfo(other), false);
  }
});

test('each protocol encodes the same stream and playback intent exactly once', () => {
  const path = '%E4%B8%AD%E6%96%87%20%2B/%252F.flv';
  const options = { tracks: 'video', replayGops: 0, layer: 'Auto+%2F', flv: 'enhanced-modex' };
  const query = 'tracks=video&replayGops=0&layer=Auto%2B%252F';
  assert.deepEqual(moqNamespace(target), ['yams', '中文 +', '%2F.flv']);
  assert.equal(playbackQuery(options).toString(), query);
  assert.equal(mediaUrl('whip', target), target.httpBaseUrl + 'webrtc/v1/whip/' + path);
  assert.equal(mediaUrl('whep', target, options), target.httpBaseUrl + 'webrtc/v1/whep/' + path + '?' + query);
  assert.equal(mediaUrl('httpflv', target, options),
    target.httpBaseUrl + 'live_stream/v1/' + path + '.flv?' + query + '&flv=enhanced-modex');
  assert.equal(playbackQuery().toString(), 'tracks=auto&replayGops=1');
  assert.equal(playbackQuery({ replayGops: 100, layer: 'auto' }).get('layer'), 'auto');
});

test('manifest, continuous MP4 and CMAF ingest share the encoded path but not their query parameters', () => {
  const path = streamPath(target.app, target.stream);
  const opts = { tracks: 'video', replayGops: 0, layer: 'Auto+%2F', flv: 'standard' };
  for (const [proto, expected] of [
    ['cmaf', `cmaf/v1/${path}`],
    ['httpfmp4', `fmp4/v1/${path}.mp4?tracks=video&replayGops=0&layer=Auto%2B%252F`],
    ['hls', `hls/v1/${path}/master.m3u8?tracks=video&layer=Auto%2B%252F`],
    ['hls-ts', `hls/v1/${path}/index-ts.m3u8?tracks=video&layer=Auto%2B%252F`],
    ['dash', `dash/v1/${path}/manifest.mpd?tracks=video&layer=Auto%2B%252F`],
    ['dash-isoff', `dash/v1/${path}/manifest-isoff.mpd?tracks=video&layer=Auto%2B%252F`],
  ]) {
    assert.equal(mediaUrl(proto, target, opts), target.httpBaseUrl + expected);
    assert.throws(() => mediaUrl(proto, { ...target, httpBaseUrl: 'https://x?token=PRIVATE' }));
  }
  for (const proto of ['dash', 'dash-isoff', 'hls', 'hls-ts']) {
    assert.equal(new URL(mediaUrl(proto, target, { replayGops: NaN })).search, '?tracks=auto');
    assert.throws(() => mediaUrl(proto, target, { layer: 'low', tracks: 'audio' }));
  }
  assert.throws(() => mediaUrl('httpfmp4', target, { replayGops: 200 }),
    error => MediaFailure.text(error) === messages.invalidReplay.replace('{max}', '100'));
  assert.throws(() => mediaUrl('unknown', target));
});

test('discovery controls advertised players independently from HTTP and MoQ transport', () => {
  const info = { http_media: { playback: ['hls', 'httpfmp4'], publish: ['cmaf'] }, moq: { enabled: false } };
  assert.deepEqual(Object.keys(PLAYBACK).filter((k) => availablePlayback(k, info)).sort(), ['hls', 'httpfmp4']);
  assert.equal(availablePlayback('dash', null), true);
  assert.equal(availablePlayback('dash-isoff', { http_media: { playback: ['dash'] } }), false);
  assert.equal(availablePlayback('dash-isoff', { http_media: { playback: ['dash-isoff'] } }), true);
  assert.equal(availablePlayback('hls-ts', info), false);
  assert.equal(availablePlayback('hls-ts', { http_media: { playback: ['hls-ts'] } }), true);
  assert.equal(availablePlayback('moq', { ...info, moq: { enabled: true } }), true);
});

test('DASH ISO BMFF probes the declared MP3 sample entry, not TS or generic MPEG playback', t => {
  const original = Object.getOwnPropertyDescriptor(globalThis, 'MediaSource');
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'MediaSource', original);
    else delete globalThis.MediaSource;
  });
  let supported = 'audio/mpeg';
  Object.defineProperty(globalThis, 'MediaSource', {
    value: { isTypeSupported: mime => mime === supported }, configurable: true,
  });
  const media = { audioCodec: 'MP3', videoCodec: 'VP9' };
  const check = overrides => playbackIssue('dash-isoff', { ...media, ...overrides });
  assert.equal(check(), 'dashIsoffBrowser');
  assert.match(messages.dashIsoffBrowser, /MP3.*HLS-TS/);
  assert.equal(playbackIssue('dash-isoff', media, { tracks: 'video' }), undefined);
  assert.equal(playbackIssue('dash-isoff', media, { tracks: 'audio' }, 'ffplay'), undefined);
  for (const [codec, available, unavailable] of [
    ['mp4a.6b', [32000, 44100, 48000], [16000, 22050, 24000]],
    ['mp4a.69', [16000, 22050, 24000], [32000, 44100, 48000]],
  ]) {
    supported = `audio/mp4; codecs="${codec}"`;
    assert.equal(check(), undefined, 'let the manifest resolve an unknown sample rate');
    assert.equal(check({ audioCodec: codec.toUpperCase() }), undefined);
    for (const audioSampleRate of available) assert.equal(check({ audioSampleRate }), undefined);
    for (const audioSampleRate of unavailable) assert.equal(check({ audioSampleRate }), 'dashIsoffBrowser');
    assert.equal(playbackIssue('dash', media), 'cmafMp3');
  }
  for (const audioCodec of ['EAC3', 'ec-3', 'G711', 'PCMA', 'G711ALowLogarithmicPCM', 'G711MULawLogarithmicPCM']) {
    assert.equal(playbackIssue('dash-isoff', { audioCodec }, {}, 'ffplay'), 'dashIsoffAudio');
    assert.equal(playbackIssue('hls-ts', { audioCodec }, {}, 'ffplay'), 'tsAudio');
    assert.equal(playbackIssue('dash-isoff', { audioCodec }, { tracks: 'video' }), undefined);
  }
});

test('HLS-TS checks selected tracks against both the muxer and browser', t => {
  const media = { videoCodec: 'AVC', audioCodec: 'MP3' };
  const original = Object.getOwnPropertyDescriptor(globalThis, 'MediaSource');
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'MediaSource', original);
    else delete globalThis.MediaSource;
  });
  let supported;
  Object.defineProperty(globalThis, 'MediaSource', {
    value: { isTypeSupported: mime => mime === supported }, configurable: true,
  });
  assert.equal(playbackIssue('hls-ts', media), 'tsMp3Browser');
  assert.equal(playbackIssue('hls-ts', media, { tracks: 'video' }), undefined);
  assert.equal(playbackIssue('hls-ts', media, {}, 'ffplay'), undefined);
  for (supported of ['audio/mpeg', 'audio/mp4; codecs="mp3"']) {
    assert.equal(playbackIssue('hls-ts', media), undefined);
    assert.equal(playbackIssue('hls-ts', { ...media, videoCodec: 'VP9' }), 'tsVideo');
    assert.equal(playbackIssue('hls-ts', { ...media, videoCodec: 'VP9' }, { tracks: 'audio' }), undefined);
  }
  assert.equal(playbackIssue('hls-ts', { audioCodec: 'Opus' }), 'tsOpusBrowser');
  assert.equal(playbackIssue('hls-ts', { audioCodec: 'Opus' }, {}, 'ffplay'), undefined);
  assert.equal(playbackIssue('hls-ts', { audioCodec: 'EAC3' }, {}, 'ffplay'), 'tsAudio');
  const vvc = { videoCodec: 'VVC', audioCodec: 'EAC3' };
  assert.equal(playbackIssue('hls-ts', vvc), 'tsVvcBrowser');
  assert.equal(playbackIssue('hls-ts', vvc, {}, 'ffplay'), 'tsAudio');
  assert.equal(playbackIssue('hls-ts', vvc, { tracks: 'video' }, 'ffplay'), undefined);
  assert.equal(playbackIssue('hls-ts', vvc, { tracks: 'audio' }), 'tsAudio');
});

test('audio eligibility separates server packaging, Studio demuxing and explicit video-only requests', () => {
  const audioPlaybackIssue = (protocol, audioCodec, options, player) =>
    playbackIssue(protocol, { audioCodec }, options, player);
  for (const codec of ['MP3', 'AC3', 'ac-3']) {
    for (const proto of ['whep', 'moq']) {
      for (const tracks of ['audio', 'auto']) {
        const issue = audioPlaybackIssue(proto, codec, { tracks });
        assert.match(messages[issue], proto === 'moq' ? /MoQ/ : /WebRTC/);
        assert.match(messages[issue], codec === 'MP3' ? /MP3/ : /AC-3/);
      }
    }
    for (const proto of Object.keys(PLAYBACK)) {
      assert.equal(audioPlaybackIssue(proto, codec, { tracks: 'video', flv: 'standard' }), undefined);
      for (const allowed of [undefined, 'AAC', 'OPUS', 'PRIVATE']) {
        const issue = proto === 'hls-ts' && allowed === 'OPUS' ? 'tsOpusBrowser' : undefined;
        assert.equal(audioPlaybackIssue(proto, allowed), issue);
      }
    }
    assert.equal(audioPlaybackIssue('httpfmp4', codec), undefined);
  }
  for (const proto of ['hls', 'dash']) {
    assert.equal(audioPlaybackIssue(proto, 'MP3'), 'cmafMp3');
    assert.equal(audioPlaybackIssue(proto, 'AC3'), undefined);
  }
  assert.equal(flvMode({ audioCodec: 'MP3' }), 'standard');
  assert.equal(flvMode({ audioCodec: 'mp3' }, { tracks: 'audio' }), 'standard');
  assert.equal(flvMode({ audioCodec: 'mp3' }, { tracks: 'video' }), 'enhanced');
  assert.equal(flvMode({ audioCodec: 'AC3' }), 'enhanced');
  assert.equal(flvMode(), 'enhanced');
  for (const flv of ['standard', 'enhanced', 'enhanced-modex']) {
    assert.equal(audioPlaybackIssue('httpflv', 'MP3', { flv }), flv === 'standard' ? undefined : 'flvMp3Demux');
    assert.equal(audioPlaybackIssue('httpflv', 'AC3', { flv }), flv === 'standard' ? 'standardFlvAc3' : 'flvAc3Demux');
    assert.equal(audioPlaybackIssue('httpflv', 'AC3', { flv }, 'ffplay'), flv === 'standard' ? 'standardFlvAc3' : undefined);
  }
});

test('known unsupported video blocks only requests selecting that video', () => {
  for (const protocol of Object.keys(PLAYBACK)) {
    for (const player of ['studio', 'ffplay']) {
      const vvc = protocol === 'hls-ts'
        ? (player === 'studio' ? 'tsVvcBrowser' : undefined)
        : 'playbackVvc';
      for (const [codec, issue] of [['VVC', vvc], ['AV2', 'playbackAv2']]) {
        const media = playbackMedia({ video_config: { codec }, audio_config: { codec: 'AAC' } });
        if (issue) assert.match(messages[issue], new RegExp(codec));
        assert.equal(playbackIssue(protocol, media, {}, player), issue);
        assert.equal(playbackIssue(protocol, media, { tracks: 'video' }, player), issue);
        assert.equal(playbackIssue(protocol, media, { tracks: 'audio' }, player), undefined);
        const fallback = playbackMedia({ metadata: { video_codec: codec.toLowerCase() } });
        assert.equal(playbackIssue(protocol, fallback, { tracks: 'auto' }, player), issue);
      }
      assert.equal(playbackIssue(protocol, { videoCodec: 'AV1' }, {}, player),
        protocol === 'hls-ts' ? 'tsVideo' : undefined);
      for (const videoCodec of [undefined, 'PRIVATE', 'H264', 'HEVC']) {
        assert.equal(playbackIssue(protocol, { videoCodec }, {}, player), undefined);
      }
    }
  }
  assert.equal(playbackIssue('moq', { videoCodec: 'VVC', audioCodec: 'MP3' }, { tracks: 'audio' }), 'realtimeMp3');
  const active = playbackMedia({ video_config: { codec: 'H264' }, metadata: { video_codec: 'AV2' } });
  assert.equal(playbackIssue('httpflv', active), undefined);
});

test('FLV negotiation preserves selected tracks in Studio and ffplay', () => {
  for (const [audioCodec, issue, demux] of [
    ['Opus', 'standardFlvOpus', undefined],
    ['AC3', 'standardFlvAc3', 'flvAc3Demux'],
    ['ec-3', 'standardFlvEac3', 'flvEac3Demux'],
  ]) {
    for (const option of ['tracks=auto', 'tracks=video', 'flv=enhanced']) assert.ok(messages[issue].includes(option));
    const media = { videoCodec: 'AVC', audioCodec };
    for (const player of ['studio', 'ffplay']) {
      for (const tracks of [undefined, 'auto', 'audio']) {
        assert.equal(playbackIssue('httpflv', media, { flv: 'standard', tracks }, player), issue);
        assert.equal(playbackIssue('httpflv', { audioCodec }, { flv: 'standard', tracks }, player), issue);
        for (const flv of ['enhanced', 'enhanced-modex']) {
          assert.equal(playbackIssue('httpflv', media, { flv, tracks }, player), player === 'studio' ? demux : undefined);
        }
      }
      assert.equal(playbackIssue('httpflv', media, { flv: 'standard', tracks: 'video' }, player), undefined);
      assert.equal(playbackIssue('httpflv', { ...media, audioCodec: 'AAC' }, { flv: 'standard' }, player), undefined);
      assert.equal(playbackIssue('httpflv', { ...media, videoCodec: 'VP8' }, { flv: 'standard' }, player), issue);
    }
  }
  for (const videoCodec of ['HEVC', 'AV1', 'VP8', 'VP9']) {
    const media = playbackMedia({ audio_config: { codec: 'MP3', sample_rate: 48000 }, metadata: { video_codec: videoCodec } });
    assert.equal(flvMode(media), 'enhanced');
    assert.equal(playbackIssue('httpflv', media), 'flvMp3Video');
    assert.equal(playbackIssue('httpflv', media, {}, 'ffplay'), undefined);
    for (const player of ['studio', 'ffplay']) {
      assert.equal(playbackIssue('httpflv', media, { flv: 'standard' }, player), 'standardFlvVideo');
      assert.equal(flvMode(media, { tracks: 'audio' }), 'standard');
      assert.equal(playbackIssue('httpflv', media, { tracks: 'audio' }, player), undefined);
      assert.equal(flvMode(media, { tracks: 'video' }), 'enhanced');
      assert.equal(playbackIssue('httpflv', media, { tracks: 'video' }, player),
        player === 'studio' && videoCodec.startsWith('VP') ? 'flvVp' : undefined);
    }
  }
  const avc = playbackMedia({ video_config: { codec: 'AVC' }, audio_config: { codec: 'MP3', sample_rate: 48000 },
    metadata: { video_codec: 'HEVC', audio_codec: 'AC3', audio_sample_rate: 8000 } });
  assert.equal(flvMode(avc), 'standard');
  assert.equal(playbackIssue('httpflv', avc), undefined);
  assert.equal(playbackIssue('httpflv', { audioCodec: 'OPUS' }, { flv: 'standard' }), 'standardFlvOpus');
});

test('E-AC-3 spelling and track filtering agree across HTTP-fMP4 and unsupported outputs', () => {
  for (const audioCodec of ['EAC3', 'e-ac-3', 'ec-3']) {
    assert.equal(frameAudioCodec(audioCodec), 'E-AC-3');
    assert.equal(playbackIssue('httpfmp4', { audioCodec }), undefined);
    for (const protocol of ['moq', 'whep', 'hls', 'dash', 'hls-ts']) {
      const issue = playbackIssue(protocol, { audioCodec });
      assert.equal(issue, protocol === 'hls-ts' ? 'tsAudio' :
        ['moq', 'whep'].includes(protocol) ? 'realtimeEac3' : 'cmafEac3');
      assert.equal(playbackIssue(protocol, { audioCodec }, { tracks: 'video' }), undefined);
    }
  }
});

test('MPEG-2.5 rates are rejected only when packaging or playback requires it', () => {
  for (const audioSampleRate of [8000, 11025, 12000]) {
    const media = { audioCodec: 'MP3', audioSampleRate };
    for (const player of ['studio', 'ffplay']) {
      assert.equal(playbackIssue('httpfmp4', media, {}, player), 'mp4Mpeg25');
      assert.equal(playbackIssue('dash-isoff', media, {}, player), 'mp4Mpeg25');
      assert.equal(playbackIssue('httpflv', media, {}, player),
        player === 'studio' && audioSampleRate === 8000 ? 'flvMp38k' : undefined);
      for (const protocol of ['httpflv', 'httpfmp4']) {
        assert.equal(playbackIssue(protocol, media, { tracks: 'video' }, player), undefined);
      }
    }
  }
  for (const audioCodec of ['mp4a.69', 'mp4a.6B']) {
    assert.equal(frameAudioCodec(audioCodec), 'MPEG Audio');
    assert.equal(playbackIssue('moq', { audioCodec }), 'realtimeMpegAudio');
    assert.equal(playbackIssue('httpfmp4', { audioCodec }), undefined);
    assert.equal(playbackIssue('hls', { audioCodec }), 'cmafMpegAudio');
  }
});

test('reject invalid path segments, credentials, conflicting tracks and invalid replay', () => {
  for (const name of ['', '.', '..', 'a/b', 'a\\b', 'a?b', 'a#b', 'a\u0000b']) {
    assert.throws(() => streamPath('live', name));
    assert.throws(() => streamPath(name, 'cam'));
    assert.throws(() => moqNamespace({ ...target, stream: name }));
  }
  for (const httpBaseUrl of ['https://user:PRIVATE@example.org', 'https://host?token=PRIVATE']) {
    assert.throws(() => mediaUrl('whip', { ...target, httpBaseUrl }), (error) => !String(error).includes('PRIVATE'));
  }
  for (const replayGops of [-1, 1.1, 101, NaN]) assert.throws(() => playbackQuery({ replayGops }));
  for (const layer of ['', '.', '..', ' low', 'high\u007f', '流'.repeat(86)]) assert.throws(() => playbackQuery({ layer }));
  assert.throws(() => playbackQuery({ tracks: 'audio', layer: 'l' }));
});

const endpoint = 'https://media.example/webrtc/v1/whep/live/cam?tracks=video';

test('MoQ uses only a transport path on the configured server', () => {
  assert.equal(moqTransportUrl('media.example', 4443, '/moq').href, 'https://media.example:4443/moq');
  for (const path of ['@peer.example/stream', '//peer.example', '/moq?token=PRIVATE', '/moq#unused']) {
    assert.equal(moqTransportUrl('media.example', 4443, path), null);
  }
});

const layerLink = (url) => `<${url}>; rel="urn:ietf:params:whep:ext:core:layer"`;

test('media hints accept only reviewed failures, never browser or library text', () => {
  const secret = 'rtmps://user:PRIVATE@media.example/publish?signature=PRIVATE';
  for (const value of [
    new Error(secret), new DOMException(secret, 'NotAllowedError'), secret,
    { code: 'invalidLayer', message: secret, toString() { assert.fail('unexpected conversion'); } },
    { get message() { assert.fail('unexpected message access'); } },
  ]) {
    assert.equal(MediaFailure.text(value), messages.playback);
    assert.equal(MediaFailure.text(value, 'upload'), messages.upload);
  }
  const cause = new Error(secret);
  const error = new MediaFailure('hlsPlayback', { cause });
  error.message = secret;
  assert.equal(error.cause, cause);
  assert.equal(MediaFailure.text(error), messages.hlsPlayback);
  assert.equal(MediaFailure.text(MediaFailure.http('signaling', secret)), messages.signaling);
  assert.equal(MediaFailure.text(MediaFailure.http('signaling', 403)), messages.signaling + ' (HTTP 403)');
  assert.doesNotMatch(MediaFailure.text(MediaFailure.track('PUBLISH', secret, 'trackRefused', 1n)), /PRIVATE/);
});

function signal(t, headers, setRemoteDescription = async () => {}) {
  const requests = [];
  const authorization = [];
  const pc = { close() {}, setRemoteDescription };
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    requests.push([init.method, url.href]);
    authorization.push(new Headers(init.headers).get('Authorization'));
    assert.equal(init.redirect, 'error');
    assert.equal(init.credentials, 'omit');
    assert.equal(init.referrerPolicy, 'no-referrer');
    assert.ok(init.signal instanceof AbortSignal);
    return new Response('answer', { status: 201, headers });
  });
  return {
    requests, authorization,
    open: () => openWebRtcResource(pc, endpoint, async () => 'offer', 'whep'),
  };
}

test('relative resources use the response base, concurrent stops delete only once', async (t) => {
  const { open, requests } = signal(t, {
    Location: '../../resource/id',
    Link: layerLink('../../resource/id/layer'),
  });
  const resource = await open();
  assert.equal(resource.sessionId, 'id');
  assert.equal(resource.layerUrl.href, 'https://media.example/webrtc/v1/resource/id/layer');
  await Promise.all([resource.close(), resource.close()]);
  assert.deepEqual(requests, [['POST', endpoint], ['DELETE', 'https://media.example/webrtc/v1/resource/id']]);
});

test('end WebRTC signaling before closing DTLS, even for concurrent or failed deletes', async (t) => {
  const log = [];
  let reject;
  const pc = { close() { log.push('close'); }, async setRemoteDescription() {} };
  t.mock.method(globalThis, 'fetch', async (_, init) => {
    if (init.method === 'POST') return new Response('answer', { status: 201, headers: { Location: '/resource/x' } });
    log.push(init.method);
    return new Promise((_, fail) => { reject = fail; });
  });
  const resource = await openWebRtcResource(pc, endpoint, async () => 'offer', 'whep');
  const first = resource.close();
  const second = resource.close();
  assert.deepEqual(log, ['DELETE']);
  reject(new Error('network failure'));
  await Promise.all([first, second]);
  assert.deepEqual(log, ['DELETE', 'close']);
});

for (const Location of ['https://peer.example/id', 'http://media.example/id', 'rtmps://PRIVATE@peer.example/id',
  'https://media.example:8443/id', 'https://user@media.example/id', '?token=PRIVATE', '/']) {
  test(`reject untrusted or unusable Location (${Location}) before cleanup`, async (t) => {
    const { open, requests } = signal(t, { Location });
    await assert.rejects(open(), (error) => {
      assert.doesNotMatch(MediaFailure.text(error), /PRIVATE/);
      return !String(error).includes('PRIVATE');
    });
    assert.deepEqual(requests, [['POST', endpoint]]);
  });
}

test('an invalid WHEP proof is never reflected or used for cleanup', async t => {
  const { open, requests, authorization } = signal(t, { Location: '/resource/owned', 'WHEP-Resource-Token': 'PRIVATE!' });
  await assert.rejects(open(), error => {
    assert.equal(MediaFailure.text(error), messages.invalidProof);
    assert.doesNotMatch(String(error), /PRIVATE/);
    return true;
  });
  assert.deepEqual(requests, [['POST', endpoint], ['DELETE', 'https://media.example/resource/owned']]);
  assert.deepEqual(authorization, [null, null]);
});

for (const badLink of [true, false]) {
  test(`clean up the validated resource after ${badLink ? 'cross-origin Link' : 'SDP rejection'}`, async (t) => {
    const headers = { Location: '/resource/owned' };
    if (badLink) headers.Link = layerLink('https://peer.example/layer');
    const cause = new Error('WebRTC invalid a=ice-pwd:PRIVATE');
    const { open, requests } = signal(t, headers, badLink ? undefined : async () => { throw cause; });
    await assert.rejects(open(), error => {
      if (!badLink) assert.equal(error.cause, cause);
      assert.equal(MediaFailure.text(error), badLink ? messages.invalidResource : messages.negotiation);
      return !String(error).includes('PRIVATE');
    });
    assert.deepEqual(requests, [['POST', endpoint], ['DELETE', 'https://media.example/resource/owned']]);
  });
}

test('MoQ discovery rejects missing endpoints and malformed pins, and preserves the complete rotation set', () => {
  const host = 'media.example';
  const pins = ['ab'.repeat(32), '3c'.repeat(32)];
  const info = { enabled: true, port: 9043, webtransport_path: '/stream', cert_sha256_hashes: pins };
  assert.equal(resolveMoqEndpoint(host), null);
  assert.equal(resolveMoqEndpoint(host, { ...info, enabled: false }), null);
  assert.equal(resolveMoqEndpoint(host, { ...info, port: 0 }), null);
  assert.equal(resolveMoqEndpoint(host, { ...info, cert_sha256_hashes: ['abc'] }), null);
  assert.equal(resolveMoqEndpoint(host, { ...info, cert_sha256_hashes: undefined }), null);
  const active = resolveMoqEndpoint(host, info);
  assert.equal(active.url.href, 'https://media.example:9043/stream');
  assert.deepEqual(active.hashes, pins);
  assert.deepEqual(resolveMoqEndpoint(host, { ...info, cert_sha256_hashes: [] }).hashes, []);
});

import { moqDiscovery, resolveEndpoints, YamsApiClient } from '../src/core/api-client.ts';

test('discovery never assumes published protocols and uses the configured transport host', () => {
  const server = { ...target, hostOverride: 'edge.example' };
  const missing = resolveEndpoints(server, null);
  assert.deepEqual([missing.rtmpPort, missing.rtspPort, missing.webrtcUdpPort], [0, 0, 0]);
  assert.equal(missing.rtmpEnabled || missing.rtspEnabled || missing.webrtcEnabled, false);
  const resolved = resolveEndpoints(server, {
    http: { enabled: true, port: 8080 }, rtmp: { enabled: false, port: 1935 },
    rtsp: { enabled: true, port: 0 }, webrtc_udp: { enabled: false, port: 0 },
    moq: { enabled: true, port: 4433, webtransport_path: '/moq', cert_sha256_hashes: [] },
  });
  assert.equal(resolved.moqWebTransportUrl, 'https://edge.example:4433/moq');
  assert.equal(resolved.rtmpEnabled || resolved.rtspEnabled, false);
});

test('scoped overview is optional and MoQ credentials stay on the active discovery target', async (t) => {
  const server = { ...target, hostOverride: 'edge.example' };
  const discovery = moqDiscovery(target.httpBaseUrl, server, 'scoped');
  assert.equal(discovery.host, 'edge.example');
  assert.throws(() => moqDiscovery('https://different.example', server, 'private'));
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    assert.ok([target.httpBaseUrl + 'rest/v1/moq-endpoint', target.httpBaseUrl + 'rest/v1/overview'].includes(url));
    assert.equal(init.headers.Authorization, 'Bearer scoped');
    return new Response('{}', { status: url.endsWith('overview') ? 403 : 200 });
  });
  await discovery.api.fetchMoqEndpoint();
  assert.equal(await new YamsApiClient(target.httpBaseUrl, 'scoped').fetchOverview(), null);
});

test('discovery and snapshot errors have independent lifetimes', () => {
  const state = useStudioStore.getState;
  const info = { moq: { enabled: true, port: 4443 } };
  state().setServerInfo(info);
  state().setSnapshotError('offline');
  assert.equal(state().serverInfo, info);
  state().setServerInfo({ ...info });
  assert.equal(state().lastError, 'offline');
  assert.equal(state().serverReachable, false);
  state().setServerInfo(null);
  assert.equal(state().lastError, 'offline');
  state().ingestSnapshotBatch({ overview: null, streams: [], sessions: [] });
  assert.equal(state().lastError, null);
  assert.equal(state().serverReachable, true);
});

test('anonymous WHEP binds the proof to the validated layer and cleanup requests', async (t) => {
  const proof = 'A'.repeat(43);
  const seen = [];
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    assert.equal(url.origin, new URL(endpoint).origin);
    seen.push([url.pathname, init.method, new Headers(init.headers).get('Authorization')]);
    return new Response('answer', { status: 201, headers: {
      Location: '/resource/one', Link: layerLink('/resource/one/layer'), 'WHEP-Resource-Token': proof,
    } });
  });
  const pc = { close() {}, async setRemoteDescription() {} };
  const resource = await openWebRtcResource(pc, endpoint, async () => 'offer', 'whep');
  resource.layerUrl.host = 'other.example';
  await resource.requestLayer({ method: 'PATCH' });
  await resource.close();
  await assert.rejects(resource.requestLayer({ method: 'DELETE' }));
  assert.deepEqual(seen, [
    [new URL(endpoint).pathname, 'POST', null],
    ['/resource/one/layer', 'PATCH', 'Bearer ' + proof],
    ['/resource/one', 'DELETE', 'Bearer ' + proof],
  ]);
});

test('HTTPS and HTTP/3 discovery preserves the proxy origin and honors explicit media capabilities', () => {
  const off = { enabled: false, port: 8000 };
  const on = { enabled: true, port: 8443 };
  const info = { version: '1', http: off, https: on, http3: on, rtsp: off, rtmp: off, webrtc_udp: on, gb28181: on };
  assert.equal(isLocalServerInfo(info), true);
  assert.equal(isLocalServerInfo({ ...info, https: off }), true);
  assert.equal(isLocalServerInfo({ ...info, https: off, http3: off }), false);
  assert.equal(isLocalServerInfo({ ...info, http3: { enabled: true, port: 0 } }), false);
  assert.equal(availablePlayback('dash', info), true);
  assert.equal(availablePublish('whip', info), true);
  const restricted = { ...info, http_media: { playback: ['hls'], publish: [] } };
  assert.equal(availablePlayback('whep', restricted), false);
  assert.equal(availablePublish('whip', restricted), false);
  assert.equal(availablePublish('cmaf', restricted), false);
  assert.equal(availablePublish('cmaf', null), true);
  const resolved = resolveEndpoints({ httpBaseUrl: 'https://[::1]/proxy/', hostOverride: 'media.example' }, info);
  assert.equal(resolved.httpPort, 443);
  assert.equal(resolved.httpOrigin, 'https://[::1]');
  assert.equal(resolved.httpBaseUrl, 'https://[::1]/proxy');
  assert.deepEqual(resolved.listeners.map(item => item.label), ['HTTPS', 'HTTP/3', 'WebRTC UDP', 'GB28181 SIP']);
  assert.equal(resolveEndpoints({ httpBaseUrl: 'https://localhost:9443/' }, info).httpPort, 9443);
});
