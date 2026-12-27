import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import { MAX_AUDIO_BLOCKS, prepareAudioWorklet } from '../src/core/media/moq-audio-capture.ts';
import { probeSupportedMoqCodecs, startMoqPublish } from '../src/core/media/moq-publish-client.ts';

const moduleUrl = new URL('../src/core/media/moq-audio-worklet.js', import.meta.url);
const moduleSource = await readFile(moduleUrl, 'utf8');

// Run the actual render-thread code, including ArrayBuffer transfer/detachment.
function processor(capacity = 2) {
  const sent = [];
  let Capture;
  const scope = {
    currentFrame: 0,
    AudioWorkletProcessor: class {
      port = { postMessage: (message, transfer) => sent.push(structuredClone(message, { transfer })) };
    },
    registerProcessor(name, ctor) { assert.equal(name, 'yams-moq-audio'); Capture = ctor; },
  };
  runInNewContext(moduleSource, scope);
  const node = new Capture({ processorOptions: { frames: 960, capacity } });
  return {
    sent,
    start() { node.port.onmessage({ data: 'start' }); },
    render(frame, ...channels) { scope.currentFrame = frame; return node.process([channels]); },
    recycle(pcm) { node.port.onmessage({ data: structuredClone(pcm, { transfer: [pcm.buffer] }) }); },
  };
}

test('MoQ worklet slices variable quanta into planar stereo blocks with exact first-sample indices', () => {
  const { sent, render, recycle, start } = processor();
  const samples = Float32Array.from({ length: 1920 }, (_, i) => i / 2048);
  const right = samples.map(x => -x);
  render(0, samples.subarray(0, 40));
  assert.equal(sent.length, 0);
  start();
  render(1024, samples.subarray(0, 128), right.subarray(0, 128));
  render(1152, samples.subarray(128, 1184), right.subarray(128, 1184));
  assert.equal(sent.length, 1);
  assert.equal(sent[0].frame, 1024);
  assert.deepEqual(sent[0].pcm, new Float32Array([...samples.slice(0, 960), ...right.slice(0, 960)]));
  recycle(sent.shift().pcm);
  render(2208, samples.subarray(1184), right.subarray(1184));
  render(2944, samples.subarray(0, 960));
  assert.deepEqual(sent.map(m => m.frame), [1984, 2944]);
  assert.deepEqual(sent[0].pcm, new Float32Array([...samples.slice(960), ...right.slice(960)]));
  assert.deepEqual(sent[1].pcm.slice(0, 960), sent[1].pcm.slice(960));
});

test('empty startup quanta never backfill silence before the first samples', () => {
  const { sent, render, start } = processor(MAX_AUDIO_BLOCKS);
  start();
  assert.equal(render(0), true);
  assert.equal(render(128, new Float32Array()), true);
  assert.equal(sent.length, 0);
  // The audio graph can take longer to connect than the entire PCM budget.
  // Real zero-valued samples still establish the clock.
  assert.equal(render(48_000, new Float32Array(960)), true);
  assert.deepEqual(sent.map(m => m.frame), [48_000]);
});

test('a muted source retains silence and the original sample clock across empty input quanta', () => {
  const { sent, render, start } = processor();
  start();
  const tone = new Float32Array(480).fill(0.5);
  render(100, tone);
  render(580);
  render(708);
  render(1540, tone);
  assert.deepEqual(sent.map(m => m.frame), [100, 1060]);
  for (const offset of [0, 960]) {
    assert.deepEqual(sent[0].pcm.slice(offset, offset + 480), tone);
    assert.deepEqual(sent[0].pcm.slice(offset + 480, offset + 960), new Float32Array(480));
    assert.deepEqual(sent[1].pcm.slice(offset, offset + 480), new Float32Array(480));
    assert.deepEqual(sent[1].pcm.slice(offset + 480, offset + 960), tone);
  }
});

test('recycling the PCM pool keeps capture continuous beyond one second', () => {
  const { sent, render, recycle, start } = processor(MAX_AUDIO_BLOCKS);
  start();
  const input = new Float32Array(128).fill(0.25);
  let blocks = 0;
  for (let frame = 0; frame < 60_000; frame += input.length) {
    assert.equal(render(frame, input), true);
    if (sent.length) {
      const block = sent.shift();
      assert.equal(block.frame, blocks++ * 960);
      assert.equal(block.pcm[0], 0.25);
      recycle(block.pcm);
      assert.equal(block.pcm.byteLength, 0);
    }
  }
  assert.equal(blocks, 62);
});

test('a blocked port retains exactly one second of PCM and reports one overrun', () => {
  const { sent, render, start } = processor(MAX_AUDIO_BLOCKS);
  start();
  const input = new Float32Array(128);
  for (let frame = 0; frame < 60_000; frame += input.length) {
    assert.equal(render(frame, input), frame < 48_000);
  }
  assert.equal(sent.length, MAX_AUDIO_BLOCKS + 1);
  assert.deepEqual(sent.slice(0, -1).map(m => m.frame), Array.from({ length: MAX_AUDIO_BLOCKS }, (_, i) => i * 960));
  assert.equal(sent.at(-1), null);
});

function browser(t, load = async () => {}) {
  function install(name, value) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
    t.after(() => previous ? Object.defineProperty(globalThis, name, previous) : delete globalThis[name]);
  }
  const track = new EventTarget();
  const controller = new AbortController();
  const errors = [];
  const session = {
    signal: controller.signal,
    fail(code, cause) { errors.push({ code, cause }); controller.abort(); },
  };
  const source = { connect: t.mock.fn(), disconnect: t.mock.fn() };
  const port = { postMessage: t.mock.fn(), close: t.mock.fn() };
  const close = t.mock.fn(async () => {});
  const disconnect = t.mock.fn();
  const options = [];
  install('VideoEncoder', class {});
  install('MediaStreamTrackProcessor', undefined);
  install('MediaStream', class { constructor(tracks) { assert.deepEqual(tracks, [track]); } });
  install('AudioContext', class {
    constructor({ sampleRate }) { assert.equal(sampleRate, 48000); }
    currentTime = 0.5;
    async resume() {}
    get audioWorklet() { return { addModule: load }; }
    createMediaStreamSource() { return source; }
    close = close;
  });
  install('AudioWorkletNode', class {
    constructor(ctx, name, opts) { assert.equal(name, 'yams-moq-audio'); options.push(opts); }
    port = port;
    disconnect = disconnect;
  });
  install('AudioData', class {
    constructor(init) { Object.assign(this, init); }
    close = t.mock.fn();
  });
  install('AudioEncoder', class {
    static async isConfigSupported() { return { supported: true }; }
  });
  t.after(() => controller.abort());
  return { controller, session, errors, track, source, port, options, close, disconnect };
}

test('capture uses the video clock, never connects speakers and releases only borrowed graph resources', async t => {
  const { session, controller, track, port, source, options, close, disconnect, errors } = browser(t, async url => {
    assert.equal(url.origin, moduleUrl.origin);
    assert.equal(url.pathname, moduleUrl.pathname);
    assert.equal(url.searchParams.has('no-inline'), true);
  });
  let now = 2200;
  t.mock.method(performance, 'now', () => now);
  const capture = await prepareAudioWorklet(track, session);
  assert.equal(source.connect.mock.callCount(), 0);
  assert.deepEqual(options, [{
    numberOfInputs: 1, numberOfOutputs: 0, channelCount: 2, channelCountMode: 'explicit',
    processorOptions: { frames: 960, capacity: MAX_AUDIO_BLOCKS },
  }]);
  const frames = [];
  port.postMessage.mock.mockImplementationOnce(() => assert.equal(source.connect.mock.callCount(), 1));
  capture.start(data => frames.push(data));
  assert.deepEqual(port.postMessage.mock.calls[0].arguments, ['start']);
  const deliver = port.onmessage;
  for (const frame of [24000, 24960]) {
    now += 135;
    const pcm = new Float32Array(1920);
    deliver({ data: { frame, pcm } });
    assert.deepEqual(port.postMessage.mock.calls.at(-1).arguments, [pcm, [pcm.buffer]]);
  }
  assert.deepEqual(frames.map(x => x.timestamp), [2_200_000, 2_220_000]);
  for (const data of frames) {
    assert.equal(data.format, 'f32-planar');
    assert.equal(data.numberOfFrames, 960);
    assert.equal(data.numberOfChannels, 2);
    assert.equal(data.sampleRate, 48000);
    assert.equal(data.close.mock.callCount(), 1);
  }
  capture.stop();
  capture.stop();
  controller.abort();
  deliver({ data: null });
  track.dispatchEvent(new Event('ended'));
  assert.deepEqual(errors, []);
  for (const mock of [source.disconnect, disconnect, port.close, close]) assert.equal(mock.mock.callCount(), 1);
});

test('abort during worklet loading prevents a late graph and retains cancellation identity', async t => {
  const loading = Promise.withResolvers();
  const { track, controller, session, close, options } = browser(t, () => loading.promise);
  const ready = prepareAudioWorklet(track, session);
  controller.abort();
  assert.equal(close.mock.callCount(), 1);
  loading.resolve();
  await assert.rejects(ready, cause => cause === controller.signal.reason);
  assert.deepEqual(options, []);
});

test('capture failures and port overruns terminate through the owner', async t => {
  const { session, track, port, errors, close } = browser(t);
  const capture = await prepareAudioWorklet(track, session);
  capture.start(() => assert.fail('overrun is not PCM'));
  port.onmessage({ data: null });
  assert.deepEqual(errors.map(e => e.code), ['moqBacklog']);
  assert.equal(close.mock.callCount(), 1);
});

test('an unavailable or CSP-blocked capture path cannot silently publish video only', async t => {
  const cause = new Error('PRIVATE worklet URL');
  const { track, close } = browser(t, async () => { throw cause; });
  const options = {
    mediaStream: { getVideoTracks: () => [{}], getAudioTracks: () => [track] },
    width: 320, height: 180, fps: 25, maxBitrateKbps: 500, audioCodec: 'opus',
  };
  assert.deepEqual((await probeSupportedMoqCodecs()).audio, { opus: true, aac: true });
  await assert.rejects(startMoqPublish(options), error => error.code === 'moqAudioCapture' && error.cause === cause);
  assert.equal(close.mock.callCount(), 1);
  globalThis.AudioWorkletNode = undefined;
  assert.deepEqual((await probeSupportedMoqCodecs()).audio, { opus: false, aac: false });
  await assert.rejects(startMoqPublish(options), { code: 'moqAudioCapture' });
  globalThis.MediaStreamTrackProcessor = class {};
  assert.deepEqual((await probeSupportedMoqCodecs()).audio, { opus: true, aac: true });
});
