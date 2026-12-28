import assert from 'node:assert/strict';
import { setImmediate } from 'node:timers/promises';
import test from 'node:test';
import wire from './fixtures/moqt-23.json' with { type: 'json' };
import { useStudioStore } from '../src/core/store.ts';
import { publishFromBrowser, useBrowserPublishStore } from '../src/components/drawer/browser-publish-store.ts';
import { AccessError } from '../src/core/api-client.ts';
import { HttpError } from '../src/core/request-error.ts';
import { startMoqPlay } from '../src/core/media/moq-play-client.ts';
import { moqTransportIssue } from '../src/core/media/moq-session.ts';
import { probeSupportedMoqCodecs, startMoqPublish } from '../src/core/media/moq-publish-client.ts';
import { MediaFailure } from '../src/core/media/media-error.ts';
import messages from '../src/core/media/media-error.zh-CN.json' with { type: 'json' };
import {
  encodeFramedControlMessage, encodeSubgroupHeader, encodeSubgroupObject, encodeUtf8,
  encodeSetupMessage, encodeSubscribeRequest, encodeFullTrackName, MoqStreamReader, encodeVi64, tryDecodeVi64,
  MSG_SUBSCRIBE_OK, MSG_REQUEST_OK, MSG_REQUEST_ERROR, mediaTimestampUs,
  decodeSubscribeOk, validatePublishResponse, requestErrorCode, encodePublishRequest, decodeDatagram,
  encodeFillUpdate, validateServerSetup, Close, concatBytes,
  MSG_GOAWAY, MSG_PUBLISH_DONE, decodeGoaway, decodePublishDone, publishDone,
} from '../src/core/media/moq-wire.ts';

import { opusPacketDurationUs } from '../src/core/media/audio-codec.ts';
import { MsfCatalog, msfPayload } from '../src/core/media/moq-catalog.ts';
import { LocClock, TrackDelivery } from '../src/core/media/moq-delivery.ts';
import { gzipSync } from 'node:zlib';

test('vi64 accepts all prefix widths and waits for every required octet', () => {
  // These are hand-written bytes, shared with moq-formats. Decimal strings
  // keep the expected integers exact across JSON readers, including u64::MAX.
  for (const [n, raw] of wire.vi64) assert.deepEqual([...encodeVi64(BigInt(n))], raw);
  for (const [n, raw] of [...wire.vi64, ...wire.non_minimal_vi64]) {
    const bytes = Uint8Array.from(raw);
    for (let cut = 0; cut < bytes.length; cut++) assert.equal(tryDecodeVi64(bytes.subarray(0, cut)), null);
    const expected = { value: BigInt(n), bytesRead: raw.length };
    assert.deepEqual(tryDecodeVi64(bytes), expected);
    assert.deepEqual(tryDecodeVi64(Uint8Array.of(0, ...raw, 42), 1), expected);
  }
  assert.throws(() => encodeVi64(-1), RangeError);
  assert.throws(() => encodeVi64(1n << 64n), RangeError);
});

test('draft-23 control messages match independent vi64 bytes, no old request IDs or WT PATH', async () => {
  assert.deepEqual([...encodeSetupMessage()], wire.studio_setup);
  for (const raw of [wire.setup, wire.studio_setup, wire.setup_max]) {
    assert.deepEqual(await subgroupReader(raw).readUniHeader(), { kind: 'setup' });
  }
  await assert.rejects(subgroupReader([0x6f, 0, 0, 0]).readUniHeader(), { code: Close.invalidHeader });
  await assert.rejects(subgroupReader([0xaf, 0, 3, 1, 1, 47]).readUniHeader(), { code: Close.path });
  for (const raw of wire.truncated_setup) {
    await assert.rejects(subgroupReader(raw).readUniHeader(), { code: Close.malformedMessage });
  }
  assert.deepEqual([...encodeFullTrackName(['x'.repeat(64)], 'y'.repeat(128)).slice(66, 68)], [0x80, 0x80]);
  assert.throws(() => encodeFullTrackName(['a', ''], 'video'), RangeError);
  assert.throws(() => encodeFullTrackName(['é'.repeat(2048)], 'v'), RangeError);
  assert.throws(() => encodeFullTrackName(['x'], '\ud800'), RangeError);
  const target = { requestId: 128, namespace: ['a'], trackName: 'b' };
  assert.deepEqual([...encodeSubscribeRequest({ ...target, priority: 128 })], wire.subscribe);
  assert.deepEqual([...encodePublishRequest({ ...target, trackAlias: 64 })], wire.publish);
  assert.deepEqual([...encodeFillUpdate(2)], wire.fill_update);
  assert.deepEqual([...publishDone('ended', 0)], wire.publish_done);
  const reader = subgroupReader([
    ...wire.subscribe_ok, ...wire.non_minimal_subscribe_ok, ...wire.request_ok,
    ...wire.request_error, ...wire.publish_done, ...wire.goaway,
  ]);
  const subscription = await reader.readControlFrame();
  assert.equal(subscription.msgType, MSG_SUBSCRIBE_OK);
  assert.equal(decodeSubscribeOk(subscription.payload).alias, 64n);
  assert.deepEqual(await reader.readControlFrame(), subscription);
  const ok = await reader.readControlFrame();
  assert.equal(ok.msgType, MSG_REQUEST_OK);
  validatePublishResponse(ok.payload);
  const error = await reader.readControlFrame();
  assert.equal(error.msgType, MSG_REQUEST_ERROR);
  assert.equal(requestErrorCode(error.payload), 0x10n);
  const done = await reader.readControlFrame();
  assert.equal(done.msgType, MSG_PUBLISH_DONE);
  assert.deepEqual(decodePublishDone(done.payload), { status: 2n, streams: 0n });
  const goaway = await reader.readControlFrame();
  assert.equal(goaway.msgType, MSG_GOAWAY);
  assert.equal(decodeGoaway(goaway.payload), 0n);
  assert.equal(await reader.readControlFrame(), null);
});

test('SETUP ignores unknown extensions, honors odd 0x09 and rejects old or malformed fields', async () => {
  const setup = Uint8Array.of(9, 3, 0xc0, 0xff, 0xff, 1, 42, 0, 43);
  validateServerSetup(setup);
  await assert.rejects(subgroupReader(wire.setup_size_trailing).readUniHeader(), { code: Close.malformedKvp });
  for (const payload of [[9, 1, 2], [5, 0], [6, 0, 0, 0]]) {
    assert.throws(() => validateServerSetup(Uint8Array.from(payload)), RangeError);
  }
  for (const raw of [[0x30, 2], [0x0e, 0x81, 0], [0x22, 0], [0x0b, 0, 0, 0]]) {
    assert.throws(() => decodeSubscribeOk(Uint8Array.of(1, 0, ...raw)), { code: Close.malformedKvp });
  }
  assert.throws(() => validatePublishResponse(Uint8Array.of(0, 2, 4)), RangeError);
  const badOk = await subgroupReader(wire.invalid_subscribe_ok).readControlFrame();
  assert.throws(() => decodeSubscribeOk(badOk.payload), { code: Close.invalidParameter });
  const badGoaway = await subgroupReader(wire.missing_goaway_timeout).readControlFrame();
  assert.throws(() => decodeGoaway(badGoaway.payload), RangeError);
  assert.equal(requestErrorCode(Uint8Array.of(0x10, 0, 0, 2, 7)), 0x10n);
  assert.throws(() => requestErrorCode(Uint8Array.of(1, 2)), RangeError);
  await assert.rejects(subgroupReader(wire.oversized_request).readControlFrame(), { code: Close.length });
  await assert.rejects(subgroupReader(wire.truncated_request).readControlFrame(), { code: Close.malformedMessage });
  const reply = decodeSubscribeOk(Uint8Array.of(1, 2, 8, 64, 1, 42, 7, 8, 64));
  assert.deepEqual(reply.largest, { groupId: 42n, objectId: 7n });
  assert.equal(reply.properties.get(8n), 64n);
});

test('SETUP validates token framing and treats registrations as uncached values', () => {
  validateServerSetup(Uint8Array.of(3, 4, 1, 9, 1, 0xab, 0, 3, 3, 1, 0xcd));
  for (const token of [[], [4], [0], [0, 9, 1], [1], [1, 9], [2], [3, 0x80]]) {
    assert.throws(() => validateServerSetup(Uint8Array.of(3, token.length, ...token)), {
      code: Close.malformedAuthToken,
    });
  }
  for (const op of [0, 2]) {
    assert.throws(() => validateServerSetup(Uint8Array.of(3, 3, 1, 9, 1, 0, 2, op, 9)), {
      code: Close.unknownAuthTokenAlias,
    });
  }
});

function subgroupReader(bytes) {
  return new MoqStreamReader(new ReadableStream({ start(controller) {
    for (const byte of bytes) controller.enqueue(Uint8Array.of(byte));
    controller.close();
  } }));
}

const sampleHeader = { groupId: 0n, subgroupId: 0n, hasProperties: true };

test('MoQ reads shared subgroup and FETCH vectors one byte at a time with matching LOC properties', async () => {
  const reader = subgroupReader(wire.subgroup_header);
  assert.deepEqual(await reader.readUniHeader(), {
    kind: 'subgroup', trackAlias: 64n, groupId: 128n, subgroupId: 0n, hasProperties: false, endOfGroupOnFin: false,
  });
  const record = wire.subgroup_object;
  assert.deepEqual([...encodeSubgroupObject({
    objectIdDelta: 0, hasProperties: true,
    properties: [{ key: 8, varint: 64 }, { key: 16, varint: 128 }], payload: Uint8Array.of(120),
  })], record);
  const obj = await subgroupReader(record).readSubgroupObject(sampleHeader);
  const fetch = await subgroupReader(wire.fetch_object).readFetchRecord();
  assert.equal(fetch.object.groupId, 1n);
  assert.equal(fetch.object.objectId, 2n);
  assert.deepEqual(fetch.object.properties, obj.properties);
  assert.deepEqual(fetch.object.payload, obj.payload);
  assert.equal(mediaTimestampUs(obj.properties, new Map()), 2_000_000);
  assert.equal(obj.properties.get(8n), 64n);
  assert.deepEqual([...obj.payload], [120]);
});

test('MoQ rejects invalid or incomplete objects instead of consuming the next record', async () => {
  await assert.rejects(subgroupReader(wire.status_with_properties).readSubgroupObject(sampleHeader), {
    code: Close.invalidStatus,
  });
  // Forbidden status, zero timescale, truncated property/length/payload and an oversized object.
  for (const bytes of wire.invalid_subgroups) {
    await assert.rejects(subgroupReader(bytes).readSubgroupObject(sampleHeader), RangeError, String(bytes));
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
  const parsed = await reader.readUniHeader();
  assert.deepEqual(parsed, {
    kind: 'subgroup', trackAlias: 1n, groupId: 128n, subgroupId: 0n, hasProperties: true, endOfGroupOnFin: true,
  });
  const obj = await reader.readSubgroupObject(parsed);
  assert.equal(mediaTimestampUs(obj.properties, new Map()), 128);
  assert.equal(obj.properties.get(9n)[0], 0xe8);
  assert.deepEqual(obj.payload, payload);
  assert.equal((await reader.readSubgroupObject(parsed)).payload.length, 0);
  assert.equal(await reader.readSubgroupObject(parsed), null);
});

test('FETCH rules preserve prior fields across missing ranges without reusing SUBGROUP status', async () => {
  const stream = subgroupReader([...wire.fetch_header, ...wire.fetch_records.flat()]);
  assert.deepEqual(await stream.readUniHeader(), { kind: 'fetch', requestId: 128n });
  const first = (await stream.readFetchRecord()).object;
  assert.equal(first.objectId, 7n);
  assert.equal(first.groupId, 42n);
  assert.equal(first.subgroupId, 2n);
  assert.equal(first.properties.get(16n), 10n);
  const empty = (await stream.readFetchRecord()).object;
  assert.equal(empty.objectId, 8n);
  assert.equal(empty.subgroupId, 2n);
  assert.equal(empty.payload.length, 0);
  assert.deepEqual(await stream.readFetchRecord(), {
    kind: 'gap', state: 'unknown', last: { groupId: 42n, objectId: 10n },
  });
  const next = (await stream.readFetchRecord()).object;
  assert.equal(next.objectId, 13n);
  assert.equal(next.subgroupId, 3n);
  assert.equal((await stream.readFetchRecord()).scope, 'group');
  const group = (await stream.readFetchRecord()).object;
  assert.equal(group.groupId, 43n);
  assert.equal(group.objectId, 0n);
  assert.equal((await stream.readFetchRecord()).scope, 'track');
  assert.equal(await stream.readFetchRecord(), null);
});

test('invalid, truncated and overflowing FETCH fields fail before consuming later records', async () => {
  for (const bytes of [[1], [0x80, 0x80], [0x80, 0x87], [0x0c, 1, 1, 1], [0x1d, 1, 1, 1], [0x1c, 1, 1, 1, 2, 1]]) {
    await assert.rejects(subgroupReader(bytes).readFetchRecord(), RangeError);
  }
  const max = Array(9).fill(0xff);
  const stream = subgroupReader([0x1c, 0, ...max, 0, 0, 0, 0]);
  assert.equal((await stream.readFetchRecord()).object.objectId, (1n << 64n) - 1n);
  await assert.rejects(stream.readFetchRecord(), { code: Close.overflow });
});

test('datagrams share immutable properties, preserve full-width aliases and reject invalid combinations', () => {
  const packet = decodeDatagram(Uint8Array.from(wire.immutable_datagram));
  assert.equal(packet.trackAlias, (1n << 64n) - 1n);
  assert.equal(packet.objectId, 0n);
  assert.equal(mediaTimestampUs(packet.properties, new Map()), 5);
  assert.equal(mediaTimestampUs(packet.properties, new Map([[8n, 10n]])), 500000);
  assert.deepEqual([...packet.payload], [99]);
  assert.throws(() => decodeDatagram(Uint8Array.from(wire.invalid_datagram_status)), { code: Close.invalidStatus });
  for (const raw of [[0x10], [0x22], [0x0d, 2, 0, 0],
    [0x2d, 2, 0, 2, 16, 1, 3], [0x0d, 2, 0, 4, 11, 2, 11, 0]]) {
    assert.throws(() => decodeDatagram(Uint8Array.from(raw)), RangeError);
  }
});

test('LOC only infers Opus time from an adjacent sample with a known start and duration', () => {
  const clock = new LocClock();
  const opus = Uint8Array.of(0x84, 0xff, 0xfe);
  const read = (objectId, raw, payload = opus) => clock.timestamp({
    groupId: 1n, objectId: BigInt(objectId), properties: new Map(raw === undefined ? [] : [[16n, raw]]),
  }, new Map(), 'opus', payload);
  assert.equal(read(0), null);
  assert.equal(read(1, 100000n), 100000);
  assert.equal(read(2), 102500);
  assert.equal(read(4), null);
  assert.equal(read(5, 200000n, Uint8Array.of(3)), 200000);
  assert.equal(read(6), null);
});

test('catalog deltas are transactional, tied to the full name, and recover only at a contiguous boundary', () => {
  const catalog = new MsfCatalog(['live', 'base']);
  const apply = (id, body, group = 42) => catalog.apply(
    { groupId: BigInt(group), objectId: BigInt(id) }, encodeUtf8(JSON.stringify(body)),
  );
  const track = {
    name: 'cam', namespace: 'one/path', packaging: 'loc', role: 'video', codec: 'vp8',
    bitrate: 12, framerate: 30, isLive: true, packagingMetadata: 'streamMapping=object;streamMapping=group',
  };
  assert.equal(apply(0, { version: 'draft-02', tracks: [track] }), 'applied');
  assert.equal(catalog.tracks[0].mapping, 'object');
  const delta = (...ops) => ({ generatedAt: 1000, deltaUpdate: ops });
  const clone = { op: 'clone', tracks: [{ parentName: 'cam', parentNamespace: 'one/path', name: 'small' }] };
  const remove = { op: 'remove', tracks: [{ namespace: 'one/path', name: 'cam' }] };
  assert.throws(() => apply(1, delta(clone, remove, remove)), RangeError);
  assert.equal(catalog.tracks.length, 1);
  assert.equal(catalog.tracks[0].trackName, 'cam');
  assert.equal(apply(2, delta(clone)), 'gap');
  assert.equal(apply(1, delta(clone, {
    op: 'update', tracks: [{ parentName: 'small', parentNamespace: 'one/path', bitrate: 7 }],
  }, remove)), 'applied');
  assert.equal(catalog.tracks[0].descriptor.bitrate, 7);
  assert.deepEqual(catalog.tracks[0].namespace, ['one', 'path']);
  assert.equal(apply(0, {}, 41), 'stale');
  assert.equal(apply(0, { version: 'draft-02', tracks: [], isComplete: true }, 43), 'applied');
  assert.equal(catalog.isComplete, true);
  assert.throws(() => apply(0, { version: 'draft-02', tracks: [track] }, 44), RangeError);
});

test('MSF ignores unknown extensions but rejects stale schemas and nonconforming namespaces', () => {
  const catalog = new MsfCatalog(['live']);
  const apply = body => catalog.apply({ groupId: 0n, objectId: 0n }, encodeUtf8(JSON.stringify(body)));
  const track = { name: 'sound', role: 'audio', isLive: true, packaging: 'loc',
    codec: 'opus', bitrate: 128000, samplerate: 48000, channelConfig: '2' };
  for (const body of [
    { version: 1, tracks: [track] },
    { version: 'draft-02', tracks: [{ ...track, namespace: ['x'] }] },
    { version: 'draft-02', tracks: [{ ...track, namespace: 'x//y' }] },
    { version: 'draft-02', tracks: [{ ...track, initRef: 'not-declared' }] },
    { version: 'draft-02', tracks: [{ ...track, bitrate: undefined }] },
    { version: 'draft-02', tracks: [{ ...track, trackDuration: 3000 }] },
    { version: 'draft-02', tracks: [{ ...track, role: undefined, samplerate: undefined }] },
    { version: 'draft-02', tracks: [{ ...track, role: undefined, bitrate: undefined }] },
    { version: 'draft-02', tracks: [track, { ...track, namespace: 'live' }] },
    { version: 'draft-02', tracks: [track], isComplete: true },
  ]) assert.throws(() => apply(body), RangeError);
  assert.equal(apply({ version: 'draft-02', tracks: [{ ...track, duration: 7 }], appExtension: 7 }), 'applied');
  assert.deepEqual(catalog.tracks[0].namespace, ['live']);
});

test('MSF derives missing media roles without changing the descriptor used by deltas', () => {
  const catalog = new MsfCatalog(['live']);
  const apply = (objectId, body) => catalog.apply(
    { groupId: 0n, objectId: BigInt(objectId) }, encodeUtf8(JSON.stringify(body)),
  );
  const base = { packaging: 'loc', isLive: true, bitrate: 100000 };
  const video = ['vp8', 'avc1.42001f', 'avc3.64001F', 'hvc1.1.6.L120.B0', 'hev1.2.4.H153.B0',
    'vp09.00.31.08.00.01.01.01.00', 'av01.0.08M.08', 'av01.0.13H.10.0.112.09.16.09.0'];
  const audio = ['opus', 'mp4a.40.2', 'mp4a.6B', 'flac', 'pcm', 'mp3', '.mp3', 'ac-3', 'ec-3'];
  const unknown = ['vp8extra', 'avc1.+2001f', 'av01.0.05H.08', 'mp4a.future', 'av02.1.0'];
  const tracks = [
    ...video.map(codec => ({ ...base, name: codec, codec })),
    ...audio.map(codec => ({ ...base, name: codec, codec, samplerate: 48000, channelConfig: '2' })),
    ...unknown.map(codec => ({ ...base, name: codec, codec, bitrate: undefined })),
    { ...base, name: 'caption', codec: 'vp8', role: 'caption' },
    { ...base, name: 'encrypted', codec: 'vp8', encryptionScheme: 'future' },
    { ...base, name: 'other', codec: 'vp8', packaging: 'other' },
  ];
  assert.equal(apply(0, { version: 'draft-02', tracks }), 'applied');
  assert.deepEqual(catalog.tracks.filter(t => t.mediaRole === 'video').map(t => t.trackName), video);
  assert.deepEqual(catalog.tracks.filter(t => t.mediaRole === 'audio').map(t => t.trackName), audio);
  assert.deepEqual(catalog.tracks.map(t => t.descriptor), JSON.parse(JSON.stringify(tracks)));
  const update = fields => ({ generatedAt: 1, deltaUpdate: [
    { op: 'update', tracks: [{ parentName: 'vp8', ...fields }] },
  ] });
  assert.throws(() => apply(1, update({ role: 'video' })), RangeError); // explicit video requires framerate
  assert.throws(() => apply(1, update({ codec: 'opus' })), RangeError); // inferred audio needs its format
  assert.equal(apply(1, update({ codec: 'opus', samplerate: 48000, channelConfig: '2' })), 'applied');
  assert.equal(catalog.tracks[0].mediaRole, 'audio');
  assert.equal('role' in catalog.tracks[0].descriptor, false);
});

test('MSF compression honors its scope and expansion limit', async () => {
  const raw = encodeUtf8('{"tracks":[]}');
  const compressed = new Map([[0x78n, 1n]]);
  const empty = new Map();
  const object = { payload: gzipSync(raw), properties: compressed };
  assert.deepEqual(await msfPayload(object, empty, true), raw);
  await assert.rejects(msfPayload(object, compressed, true), RangeError);
  await assert.rejects(msfPayload({ ...object, properties: empty }, new Map([[0x78n, 2n]]), true), RangeError);
  await assert.rejects(msfPayload({ payload: gzipSync(new Uint8Array(1024 ** 2 + 1)), properties: empty }, compressed, true), RangeError);
});

test('live records arriving before a fill stay bounded, ordered and free of duplicates', async () => {
  const seen = [];
  const delivery = new TrackDelivery({ largest: { groupId: 42n, objectId: 1n } }, {
    async object(object) { seen.push(object.objectId); },
    gap() { throw new Error('unexpected gap'); },
  });
  const object = id => ({ groupId: 42n, objectId: BigInt(id), payload: Uint8Array.of(id), status: 0n, properties: new Map() });
  await delivery.receive(object(3));
  await delivery.receive(object(2));
  assert.deepEqual(seen, []);
  await delivery.receive(object(0), true);
  await delivery.receive(object(1), true);
  await delivery.finishFill(false);
  await delivery.receive(object(2));
  assert.deepEqual(seen, [0n, 1n, 2n, 3n]);

  const waiting = new TrackDelivery({ largest: { groupId: 42n, objectId: 1n } }, {});
  for (let i = 0; i < 256; i++) await waiting.receive(object(i));
  await assert.rejects(waiting.receive(object(256)), { code: 'moqReceiveBacklog' });
});

const catalogNamespace = ['yams', 'live', 'cam'];
// Replay a branch of the wire history into the production catalog. The
// immutable result lets several negative cases start at the same cursor.
function applyCatalogBytes(previous, groupId, objectId, payload) {
  const catalog = new MsfCatalog(catalogNamespace);
  const history = previous?.history ?? [];
  for (const entry of history) assert.equal(catalog.apply(entry.position, entry.payload), 'applied');
  const position = { groupId: BigInt(groupId), objectId: BigInt(objectId) };
  const result = catalog.apply(position, payload);
  if (result === 'stale') return;
  if (result === 'gap') throw new RangeError('Missing catalog prefix');
  const document = JSON.parse(new TextDecoder().decode(payload));
  const snapshot = {
    ...(objectId ? previous.snapshot : document), generatedAt: document.generatedAt,
    tracks: catalog.tracks.map(track => track.descriptor),
  };
  if (catalog.isComplete) snapshot.isComplete = true;
  else delete snapshot.isComplete;
  return { groupId, objectId, snapshot, history: [...history, { position, payload }],
    init: catalog.tracks.map(t => t.init?.data) };
}
const readCatalog = (value, previous, groupId = 7, objectId = 0) =>
  applyCatalogBytes(previous, groupId, objectId, encodeUtf8(JSON.stringify(value)));

// Independent MSF draft-02 §5 example. Do not derive the JSON or its field names from the publisher.
function example() {
  const bytes = encodeUtf8(String.raw`{
    "version":"draft-02", "generatedAt":1700000000000,
    "tracks":[
      {"namespace":"yams\u002Flive\/cam","name":"video-1080","packaging":"loc",
       "packagingMetadata":"future=yes;streamMapping=group;streamMapping=ignored",
       "role":"video","isLive":true,"codec":"avc1.42001f","bitrate":4000000,
       "framerate":29.97,"initRef":"avc","renderGroup":1},
      {"name":"slides","packaging":"loc","role":"data","isLive":true}
    ],
    "initDataList":[{"id":"avc","type":"inline","data":"AUIAHw=="},
                    {"id":"asc","type":"inline","data":"EZA="}]
  }`);
  return applyCatalogBytes(undefined, 7, 0, bytes);
}

test('MSF draft-02 applies ordered edits, inherited fields, renames and initialization references atomically', () => {
  const start = example();
  const { snapshot } = start;
  assert.equal(snapshot.tracks[0].namespace, 'yams/live/cam');
  const advanced = readCatalog({
    generatedAt: 1700000000001,
    deltaUpdate: [
      { op: 'clone', tracks: [{ parentName: 'video-1080', name: 'video-720', bitrate: 2000000 }] },
      { op: 'remove', tracks: [{ namespace: 'yams/live/cam', name: 'slides' }] },
      { op: 'add', tracks: [{ name: 'audio', packaging: 'loc', role: 'audio', isLive: true, codec: 'mp4a.40.2',
        bitrate: 128000, samplerate: 48000, channelConfig: '2', initRef: 'asc', depends: [1] }] },
      { op: 'update', tracks: [{ parentNamespace: 'yams/live/cam', parentName: 'video-720', name: 'video' }] },
      { op: 'update', tracks: [{ parentName: 'video', bitrate: 1800000 }] },
    ],
  }, start, 7, 1);
  const next = advanced.snapshot;
  assert.equal(next.generatedAt, 1700000000001);
  assert.deepEqual(next.tracks.map(t => t.name), ['video-1080', 'video', 'audio']);
  assert.equal(next.tracks[1].bitrate, 1800000);
  assert.equal(next.tracks[1].framerate, 29.97);
  assert.equal(next.tracks[1].parentName, undefined);
  assert.equal(advanced.init[1], 'AUIAHw==');
  assert.equal(advanced.init[2], 'EZA=');
  assert.deepEqual(snapshot.tracks.map(t => t.name), ['video-1080', 'slides']);
  assert.equal(snapshot.tracks[0].bitrate, 4000000);
  // A second delta targets the first, even when both were generated in one millisecond.
  const again = readCatalog({ generatedAt: next.generatedAt, deltaUpdate: [
    { op: 'update', tracks: [{ parentName: 'audio', bitrate: 96000 }] },
  ] }, advanced, 7, 2);
  assert.equal(again.snapshot.tracks[2].bitrate, 96000);
  assert.equal(next.tracks[2].bitrate, 128000);
});

test('MSF rejects a bad delta without changing the snapshot, cursor, or inherited configuration', () => {
  const start = example();
  const original = structuredClone(start);
  const update = { op: 'update', tracks: [{ parentName: 'video-1080', bitrate: 1 }] };
  const valid = { generatedAt: 1700000000001, deltaUpdate: [update] };
  const laterFailure = [
    { op: 'replace', tracks: [] },
    { op: 'add', tracks: [start.snapshot.tracks[0]] },
    { op: 'update', tracks: [{ parentName: 'video-1080', name: 'slides' }] },
    { op: 'update', tracks: [{ parentName: 'unknown', bitrate: 12 }] },
    { op: 'update', tracks: [{ parentName: 'slides', initRef: 'absent' }] },
    { op: 'clone', tracks: [{ parentName: 'slides', name: 'video-1080' }] },
    { op: 'clone', tracks: [{ parentName: 'slides', parentNamespace: 'yams/live/other', name: 'copy' }] },
    { op: 'remove', tracks: [{ name: 'slides', role: 'audio' }] },
    { op: 'remove', tracks: [{ name: 'never-added' }] },
  ];
  for (const delta of [
    { deltaUpdate: [update] }, { ...valid, deltaUpdate: [] }, { ...valid, version: 'draft-02' },
    { ...valid, generatedAt: -1 }, { ...valid, generatedAt: null }, { ...valid, tracks: [] },
    ...laterFailure.map(op => ({ ...valid, deltaUpdate: [update, op] })),
  ]) {
    assert.throws(() => readCatalog(delta, start, 7, 1), RangeError);
    assert.deepEqual(start, original);
  }
  assert.throws(() => readCatalog(valid, undefined, 7, 1), RangeError);
  assert.throws(() => readCatalog(valid, start, 7, 2), RangeError);
  assert.throws(() => readCatalog(valid, start, 8, 1), RangeError);
  assert.throws(() => readCatalog(start.snapshot, start, 7, 1), RangeError);
  assert.equal(readCatalog(valid, start, 7, 1).snapshot.tracks[0].bitrate, 1);
});

test('MSF #624 resolves numeric groups and string names against the completed transaction', () => {
  const base = { packaging: 'loc', isLive: true };
  const tracks = [
    { ...base, name: '1', renderGroup: 1 },
    { ...base, name: 'sibling', renderGroup: 1 },
    { ...base, name: 'child', depends: [1, '1'] },
  ];
  const start = readCatalog({ version: 'draft-02', tracks });
  assert.deepEqual(start.snapshot.tracks[2].depends, [1, '1']);
  const update = depends => ({ op: 'update', tracks: [{ parentName: 'child', depends }] });
  const add = { op: 'add', tracks: [{ ...base, name: 'new', renderGroup: 2 }] };
  const next = readCatalog({ generatedAt: 1, deltaUpdate: [update([2, 'new']), add] }, start, 7, 1);
  assert.deepEqual(next.snapshot.tracks[2].depends, [2, 'new']);
  const remove = { op: 'remove', tracks: [{ name: 'new' }] };
  const original = structuredClone(next);
  for (const op of [remove, update(['child']), update(['2']), update([3])]) {
    assert.throws(() => readCatalog({ generatedAt: 2, deltaUpdate: [op] }, next, 7, 2), RangeError);
    assert.deepEqual(next, original);
  }
  const end = readCatalog({ generatedAt: 2, deltaUpdate: [remove, update([])] }, next, 7, 2);
  assert.deepEqual(end.snapshot.tracks[2].depends, []);
});

test('MSF #624 render groups and dependencies share the safe integer range', () => {
  const track = { name: 'one', packaging: 'loc', isLive: true };
  const doc = (renderGroup, dependency) => ({
    version: 'draft-02',
    tracks: [{ ...track, renderGroup, altGroup: renderGroup }, { ...track, name: 'two', depends: [dependency] }],
  });
  for (const group of [Number.MIN_SAFE_INTEGER, -1, 0, 1, 100, Number.MAX_SAFE_INTEGER]) {
    const next = readCatalog(doc(group, group));
    assert.equal(next.snapshot.tracks[0].renderGroup, group);
    assert.equal(next.snapshot.tracks[0].altGroup, group);
    assert.equal(next.snapshot.tracks[1].depends[0], group);
  }
  for (const group of [Number.MIN_SAFE_INTEGER - 1, Number.MAX_SAFE_INTEGER + 1, 0.5, null, false]) {
    assert.throws(() => readCatalog(doc(group, group)), RangeError);
    assert.throws(() => readCatalog(doc(0, group)), RangeError);
    // A later operation may resolve a valid reference, but cannot repair invalid syntax.
    const deltaUpdate = [[group], []].map(depends =>
      ({ op: 'update', tracks: [{ parentName: 'two', depends }] }));
    assert.throws(() => readCatalog({ generatedAt: 1, deltaUpdate }, readCatalog(doc(0, 0)), 7, 1), RangeError);
  }
});

test('MSF #770 checks playout settings across the final live groups, not transient edits', () => {
  const track = { packaging: 'loc', codec: 'vp8', isLive: true, bitrate: 64000, framerate: 30 };
  const pair = (left, right) => ({ version: 'draft-02', tracks: [
    { ...track, name: 'left', ...left }, { ...track, name: 'right', ...right },
  ] });
  for (const group of [{ renderGroup: -1 }, { altGroup: -1 }]) {
    for (const [left, right] of [
      [{ targetLatency: 100 }, { targetLatency: 200 }],
      [{ targetLatency: 100 }, {}],
      [{ buffers: { min: 2 } }, { buffers: { min: 3 } }],
      [{ buffers: { target: 2 } }, { buffers: { max: 2 } }],
      [{ buffers: {} }, {}],
    ]) assert.throws(() => readCatalog(pair({ ...group, ...left }, { ...group, ...right })), RangeError);
    readCatalog(pair({ ...group, targetLatency: 100 }, { ...group, isLive: false, buffers: { min: 9 } }));
    readCatalog(pair({ ...group, buffers: { min: 2, target: 4, future: 1 } },
      { ...group, buffers: { target: 4, min: 2, other: true } }));
  }
  readCatalog(pair({ renderGroup: 0, targetLatency: 100 }, { altGroup: 0, targetLatency: 200 }));
  assert.throws(() => readCatalog(pair({ altGroup: -7 }, { depends: [-7] })), RangeError);
  const mixed = pair({ renderGroup: -7, targetLatency: 80 }, { renderGroup: -7, isLive: false });
  mixed.tracks.push({ ...track, name: 'third', renderGroup: -7, targetLatency: 90 });
  assert.throws(() => readCatalog(mixed), RangeError);
  readCatalog(pair({ renderGroup: 1, accessibleWindowTime: 10 }, { renderGroup: 1, accessibleWindowTime: 20 }));
  for (const isLive of [true, false]) {
    assert.throws(() => readCatalog(pair({ altGroup: 1, accessibleWindowTime: 10 },
      { altGroup: 1, isLive, accessibleWindowTime: 20 })), RangeError);
  }
  for (const invalid of [
    { altGroup: 1.5 }, { altGroup: Number.MAX_SAFE_INTEGER + 1 }, { targetLatency: -1 },
    { buffers: null }, { buffers: { target: '2' } }, { buffers: { min: -1 } }, { accessibleWindowTime: -1 },
  ]) assert.throws(() => readCatalog(pair(invalid, {})), RangeError);

  const catalog = new MsfCatalog(catalogNamespace);
  const apply = (objectId, doc) => catalog.apply({ groupId: 7n, objectId }, encodeUtf8(JSON.stringify(doc)));
  const base = { renderGroup: 1, targetLatency: 100 };
  assert.equal(apply(0n, pair(base, base)), 'applied');
  const original = catalog.tracks;
  const edit = parentName => ({ op: 'update', tracks: [{ parentName, targetLatency: 200 }] });
  const update = (...names) => apply(1n, { generatedAt: 4, deltaUpdate: names.map(edit) });
  assert.throws(() => update('left'), RangeError);
  assert.deepEqual(catalog.tracks, original);
  assert.equal(update('left', 'right'), 'applied');
  assert.deepEqual(catalog.tracks.map(t => t.descriptor.targetLatency), [200, 200]);
});

test('MSF #770 rejects a resumed publishTrack and accepts a different namespace at the same position', () => {
  const catalog = new MsfCatalog(['home']);
  const apply = (groupId, track) => catalog.apply({ groupId, objectId: 0n }, encodeUtf8(JSON.stringify({
    version: 'draft-02', tracks: [], publishTracks: [{ name: 'log', packaging: 'moqlog', role: 'log', ...track }],
  })));
  assert.equal(apply(1n, { namespace: 'home', isLive: true }), 'applied');
  assert.equal(apply(2n, { namespace: 'home', isLive: false }), 'applied');
  assert.throws(() => apply(3n, { isLive: true }), RangeError);
  assert.equal(apply(3n, { namespace: 'other', isLive: true }), 'applied');
});

test('MSF #702 complete catalogs retain metadata edits but cannot transiently introduce tracks', () => {
  const track = { name: 'a', packaging: 'loc', isLive: false, bitrate: 64_000 };
  const start = readCatalog({ version: 'draft-02', isComplete: true, tracks: [track] });
  const apply = (...ops) => readCatalog({ generatedAt: 2, deltaUpdate: [
    { op: 'update', tracks: [{ parentName: 'a', name: 'a', bitrate: 96_000 }] }, ...ops,
  ] }, start, 7, 1);
  const remove = name => ({ op: 'remove', tracks: [{ name }] });
  const clone = { op: 'clone', tracks: [{ parentName: 'a', name: 'b' }] };
  for (const ops of [
    [clone], [clone, remove('b')],
    [{ op: 'add', tracks: [{ ...track, name: 'b' }] }, remove('b')],
    [remove('a'), { op: 'add', tracks: [track] }],
    [{ op: 'update', tracks: [{ parentName: 'a', name: 'b' }] }, remove('b')],
    [{ op: 'update', tracks: [{ parentName: 'a', isLive: true }] }],
  ]) {
    assert.throws(() => apply(...ops), RangeError);
    assert.deepEqual(start.snapshot.tracks, [track]);
    assert.equal(start.objectId, 0);
  }
  const next = apply();
  assert.equal(next.snapshot.isComplete, true);
  assert.equal(next.snapshot.tracks[0].bitrate, 96_000);
  assert.deepEqual(apply(remove('a')).snapshot.tracks, []);
});

test('MSF #702 ending a track is binding even when the same delta removes and replaces it', () => {
  const track = { name: 'a', packaging: 'loc', isLive: true };
  const start = readCatalog({ version: 'draft-02', tracks: [track] });
  const apply = replacement => readCatalog({ generatedAt: 1, deltaUpdate: [
    { op: 'update', tracks: [{ parentName: 'a', isLive: false }] },
    { op: 'remove', tracks: [{ name: 'a' }] },
    { op: 'add', tracks: [replacement] },
  ] }, start, 7, 1);
  assert.throws(() => apply(track), RangeError);
  assert.equal(start.snapshot.tracks[0].isLive, true);
  assert.equal(apply({ ...track, isLive: false }).snapshot.tracks[0].isLive, false);
  assert.equal(apply({ ...track, name: 'other' }).snapshot.tracks[0].isLive, true);
});

test('MSF validates identity, completion, metadata and references before replacing a live catalog', () => {
  const start = example();
  const doc = start.snapshot;
  const [track] = doc.tracks;
  const patch = changes => ({ ...doc, tracks: [{ ...track, ...changes }] });
  for (const invalid of [
    { ...doc, version: 1 }, { ...doc, version: 'draft-03' }, { ...doc, isComplete: false },
    { ...doc, isComplete: true }, { ...doc, tracks: [track, { ...track, namespace: undefined }] },
    { ...doc, initDataList: [...doc.initDataList, doc.initDataList[0]] }, { ...doc, initDataList: [] },
    patch({ name: '' }), patch({ name: '\ud800' }), patch({ name: 'v\0x' }),
    patch({ namespace: ['yams', 'live', 'cam'] }), patch({ namespace: '.session/live/other' }),
    patch({ namespace: 'yams//cam' }), patch({ namespace: 'yams/live/\0' }),
    patch({ packagingMetadata: 'streamMapping=datagram' }), patch({ packagingMetadata: 'bad=key=value' }),
    patch({ parentName: 'video' }), patch({ depends: ['unknown'] }), patch({ depends: [2] }),
  ]) assert.throws(() => readCatalog(invalid, start, 8), RangeError);
  for (const malformed of [Uint8Array.of(0xff), Uint8Array.of(0xef, 0xbb, 0xbf, ...encodeUtf8(JSON.stringify(doc)))]) {
    assert.throws(() => applyCatalogBytes(start, 8, 0, malformed), RangeError);
    assert.equal(applyCatalogBytes(start, 6, 0, malformed), undefined);
    assert.equal(applyCatalogBytes(start, 7, 0, malformed), undefined);
  }
  // A different full name is legal. It cannot be addressed by the
  // original namespace or by a visually similar percent-encoded name.
  for (const namespace of ['yams/live/other', 'yams%2Flive%2Fcam']) {
    const foreign = readCatalog(patch({ namespace }), start, 8);
    assert.throws(() => readCatalog({ generatedAt: 1, deltaUpdate: [
      { op: 'remove', tracks: [{ name: track.name }] },
    ] }, foreign, 8, 1), RangeError);
  }
  const ended = readCatalog({ ...patch({ isLive: false }), isComplete: true }, start, 8);
  assert.throws(() => readCatalog(doc, ended, 9), RangeError);
  assert.equal(ended.snapshot.tracks.length, 1);
});

test('subgroup locations use the first absolute ID, then gaps relative to the preceding object', async () => {
  const reader = subgroupReader([0x32, 3, 5, 4, 1, 19, 2, 1, 20]);
  const header = await reader.readUniHeader();
  const first = await reader.readSubgroupObject(header);
  const second = await reader.readSubgroupObject(header);
  assert.deepEqual([first.objectId, first.subgroupId, second.objectId, second.subgroupId], [4n, 4n, 7n, 4n]);
  const explicit = subgroupReader([0x34, 3, 5, 9, 0, 1, 21]);
  const explicitHeader = await explicit.readUniHeader();
  assert.equal((await explicit.readSubgroupObject(explicitHeader)).subgroupId, 9n);
  const overflow = subgroupReader([...encodeVi64((1n << 64n) - 1n), 1, 2, 0, 1, 3]);
  await overflow.readSubgroupObject({ ...sampleHeader, hasProperties: false });
  await assert.rejects(overflow.readSubgroupObject({ ...sampleHeader, hasProperties: false }), RangeError);
});

const target = { httpBaseUrl: useStudioStore.getState().targets[0].httpBaseUrl, app: 'live', stream: 'cam' };
const publish = {
  ...target, width: 320, height: 180, fps: 25, maxBitrateKbps: 500, audioCodec: 'none',
  mediaStream: { getVideoTracks: () => [{}], getAudioTracks: () => [] },
};

// Browser doubles deliberately leave outstanding reads pending on WT.close().
// Teardown must not depend on a network reply or on a decoder flushing its queue.
function fixture(t, {
  publishing = false, stall, reject, duplicate, refusalCode = 16, configureFails = false,
  initial = ['video', 'audio'], protocol = 'moqt-23', setup = [0xaf, 0, 0], limits = {},
} = {}) {
  const entered = Promise.withResolvers();
  const remote = Promise.withResolvers();
  const audioReady = Promise.withResolvers();
  const videoReady = Promise.withResolvers();
  const calls = { closes: 0, requests: 0, tracks: 0, audioCloses: 0, encoders: 0, errors: [], configured: [], decoded: [] };
  class Stream {
    constructor(kind) { this.tracks = kind ? [{ kind, stop() { calls.tracks++; } }] : []; }
    getTracks() { return this.tracks; }
    getAudioTracks() { return this.tracks.filter(t => t.kind === 'audio'); }
    getVideoTracks() { return this.tracks.filter(t => t.kind === 'video'); }
    addTrack(track) { this.tracks.push(track); }
    removeTrack(track) { this.tracks = this.tracks.filter(t => t !== track); }
  }
  let incoming, control, datagrams;
  const requests = new Map();
  const unis = [];
  const replies = new Map();
  let nextCatalog = 1;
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
  function uni(...chunks) {
    incoming.enqueue(new ReadableStream({ start(c) {
      for (const chunk of chunks) c.enqueue(Uint8Array.from(chunk));
      c.close();
    } }));
  }
  function group(alias, groupId, objectId, payload, props = [], flags = 0x79) {
    uni([flags, alias, groupId, objectId, ...encodeVi64(props.length), ...props, ...encodeVi64(payload.length)], payload);
  }
  // Subgroup ID equals the first Object ID. FIN closes this object's
  // stream without asserting end-of-group on every independent stream.
  function object(alias, groupId, objectId, payload, props) {
    group(alias, groupId, objectId, payload, props, 0x73);
  }
  function subgroup(trackAlias, groupId) {
    let channel;
    incoming.enqueue(new ReadableStream({ start(c) {
      channel = c;
      c.enqueue(encodeSubgroupHeader({
        trackAlias, groupId, priority: 32, hasProperties: true, endOfGroupOnFin: true,
      }));
    } }));
    return {
      push(payload, objectIdDelta = 0, properties = []) {
        channel.enqueue(encodeSubgroupObject({ objectIdDelta, properties, hasProperties: true, payload }));
      },
      reset() { channel.error(Object.assign(new Error('reset'), { name: 'WebTransportError', source: 'stream' })); },
      close() { channel.close(); },
    };
  }
  function wireCatalog(doc, groupId, objectId = 0) {
    group(1, groupId, objectId, encodeUtf8(JSON.stringify(doc)));
  }
  function fill(requestId, groupId, records) {
    const parts = [[5, requestId]];
    for (const [i, { payload, props }] of records.entries()) {
      const fields = i === 0 ? [0x1c | (props ? 0x20 : 0), groupId, 0, 0] : [props ? 0x20 : 0];
      if (props) fields.push(...encodeVi64(props.length), ...props);
      parts.push([...fields, ...encodeVi64(payload.length)], payload);
    }
    uni(...parts);
  }
  function snapshot(names) {
    const initDataList = [];
    const tracks = names.map(value => {
      const { initData, ...fields } = typeof value === 'string' ? { role: value } : value;
      const role = fields.role;
      if (initData) initDataList.push({
        id: role, ...(typeof initData === 'string' ? { type: 'inline', data: initData } : initData),
      });
      return {
        name: role, packaging: 'loc', isLive: true, bitrate: 500000,
        ...(role === 'video' ? { codec: 'vp8', framerate: 30 } : { codec: 'opus', samplerate: 48000, channelConfig: '2' }),
        ...(initData ? { initRef: role } : {}), ...fields,
      };
    });
    return encodeUtf8(JSON.stringify({ version: 'draft-02', tracks, initDataList }));
  }
  function catalog(names = ['video', 'audio'], groupId = nextCatalog++) {
    group(1, groupId, 0, snapshot(names));
  }
  install('WebTransport', class {
    constructor(url, options) { calls.options = options; calls.url = url; }
    ready = Promise.resolve();
    protocol = protocol;
    closed = remote.promise;
    incomingUnidirectionalStreams = new ReadableStream({ start(c) { incoming = c; } });
    incomingBidirectionalStreams = new ReadableStream();
    datagrams = { readable: new ReadableStream({ start(c) { datagrams = c; } }) };
    close(info) { calls.closes++; calls.closeCode = info.closeCode; remote.resolve(); }
    async createUnidirectionalStream() {
      const writes = [];
      unis.push(writes);
      const isSetup = unis.length === 1;
      if (isSetup) calls.requests++;
      if (calls.openUni) await calls.openUni(writes);
      return new WritableStream({
        write(bytes) {
          writes.push(bytes);
          if (isSetup) incoming.enqueue(new ReadableStream({ start(c) {
            control = c;
            if (setup) c.enqueue(Uint8Array.from(setup));
          } }));
        },
        async close() {
          if (calls.closeUni) await calls.closeUni(writes);
          writes.closed = true;
        },
      });
    }
    async createBidirectionalStream() {
      const i = calls.requests++;
      const refused = Array.isArray(reject) ? reject.includes(i) : i === reject;
      let reply;
      const readable = new ReadableStream({ start(c) { reply = c; replies.set(i, c); } });
      const writable = new WritableStream({ write(data) {
        if (requests.has(i)) {
          requests.get(i).push(data);
          return calls.onReply?.(i, data);
        }
        requests.set(i, [data]);
        if (i === stall) { entered.resolve(reply); return; }
        if (refused) { reply.enqueue(Uint8Array.of(5, 3, refusalCode, 0, 0)); return; }
        if (publishing) { reply.enqueue(Uint8Array.of(7, 1, 0)); return; }
        if (i === 1 && initial) {
          // Exercise data arriving before its SUBSCRIBE_OK, on a different stream.
          fill(0, 0, [{ payload: snapshot(initial) }]);
          reply.enqueue(Uint8Array.of(4, 5, 1, 1, 9, 0, 0));
        } else if (limits[i]) {
          reply.enqueue(Uint8Array.of(4, 5, i, 1, 9, ...limits[i]));
        } else {
          reply.enqueue(Uint8Array.of(4, 2, i === duplicate ? 1 : i, 0));
        }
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
      configure(config) { this.config = config; this.state = 'configured'; calls.configured.push({ name, config, decoder: this }); ready.resolve(this); }
      decoded = [];
      decode(chunk) { this.decoded.push(chunk); calls.decoded.push([name, chunk.timestamp]); }
      close() { this.state = 'closed'; }
    });
  }
  install('VideoFrame', class { close() {} });
  install('VideoEncoder', class {
    static async isConfigSupported(config) { return { supported: true, config }; }
    constructor({ output }) { this.output = calls.output = output; }
    configure() { if (configureFails && calls.encoders > 0) throw new Error('encoder unavailable'); }
    encode(_frame, { keyFrame }) {
      if (keyFrame) this.output({ type: 'key', byteLength: 40 });
    }
    async flush() {}
    close() { this.state = 'closed'; calls.encoders++; }
  });
  install('MediaStreamTrackProcessor', class { readable = new ReadableStream(); });
  install('EncodedVideoChunk', class { constructor(options) { Object.assign(this, options); } });
  install('EncodedAudioChunk', class { constructor(options) { Object.assign(this, options); } });
  return { calls, profile, entered, remote, catalog, audioReady, videoReady, replies, requests, unis, install,
    uni, group, object, fill, snapshot, subgroup, wireCatalog, control: () => control, datagrams: () => datagrams };
}

test('MoQ session rejects an unusable WebTransport API before endpoint discovery', async t => {
  const { profile } = fixture(t);
  globalThis.WebTransport = {};
  await assert.rejects(startMoqPlay(profile), { code: 'webTransportUnsupported' });
  await assert.rejects(startMoqPublish(publish), { code: 'webTransportUnsupported' });
  assert.equal(globalThis.fetch.mock.callCount(), 0);
});

for (const protocol of ['', 'moqt', undefined]) {
  test(`WebTransport rejects a missing or stale protocol (${String(protocol)}) before SETUP`, async t => {
    const { profile, calls } = fixture(t, { protocol: protocol ?? null });
    await assert.rejects(startMoqPlay(profile), error =>
      error.code === 'moqProtocol' && MediaFailure.text(error) === messages.moqProtocol);
    assert.deepEqual(calls.options.protocols, ['moqt-23']);
    assert.equal(calls.options.requireUnreliable, true);
    assert.equal(calls.requests, 0);
    assert.equal(calls.closes, 1);
    assert.equal(calls.closeCode, 0x0817b3dd);
  });
}

for (const stage of ['constructor', 'ready', 'alpn']) {
  test('WebTransport ' + stage + ' failure is visible before MOQT SETUP without exposing peer text', async t => {
    const { profile, calls } = fixture(t);
    const cause = new DOMException('PRIVATE connection detail', 'NotSupportedError');
    globalThis.WebTransport = class {
      constructor(_url, options) {
        assert.deepEqual(options.protocols, ['moqt-23']);
        assert.equal(options.requireUnreliable, true);
        if (stage === 'constructor') throw cause;
        if (stage === 'ready') {
          this.ready = Promise.reject(cause);
          this.closed = Promise.withResolvers().promise;
        } else {
          this.ready = Promise.withResolvers().promise;
          this.closed = Promise.resolve({ closeCode: 0x0817b3dd, reason: 'PRIVATE' });
        }
      }
      close(info) { calls.closes++; calls.closeCode = info.closeCode; }
    };
    await assert.rejects(startMoqPlay(profile), error => {
      const expected = stage === 'alpn' ? 'moqProtocol' : 'moqTransport';
      assert.equal(error.code, expected);
      assert.equal(MediaFailure.text(error), messages[expected]);
      assert.doesNotMatch(MediaFailure.text(error), /PRIVATE/);
      if (stage !== 'alpn') assert.equal(error.cause, cause);
      return true;
    });
    assert.equal(globalThis.fetch.mock.callCount(), stage === 'ready' ? 2 : 1);
    assert.equal(calls.closes, stage === 'constructor' ? 0 : stage === 'ready' ? 2 : 1);
    if (stage === 'alpn') assert.equal(calls.closeCode, 0x0817b3dd);
    assert.deepEqual(calls.errors, []);
  });
}

test('a malformed peer SETUP token rejects the publisher before any PUBLISH request', async t => {
  const { calls } = fixture(t, { publishing: true, setup: [0xaf, 0, 3, 3, 1, 4] });
  await assert.rejects(startMoqPublish(publish), { code: 'moqHandshake' });
  assert.equal(calls.requests, 1);
  assert.equal(calls.closes, 1);
  assert.equal(calls.closeCode, Close.malformedAuthToken);
});

for (const duplicate of [false, true]) {
  test(`SETUP uses two permanent unidirectional streams and rejects ${duplicate ? 'duplicate SETUP' : 'peer FIN'}`, async t => {
    const { calls, profile, unis, uni, control } = fixture(t);
    const player = await startMoqPlay(profile);
    t.after(player.stop);
    assert.deepEqual(unis[0], [encodeSetupMessage()]);
    assert.equal(unis.length, 1);
    if (duplicate) uni([0xaf, 0, 0]);
    else control().close();
    await setImmediate();
    assert.equal(calls.errors.length, 1);
    assert.equal(calls.closeCode, duplicate ? Close.unexpectedMessage : Close.closedControlStream);
    assert.equal(calls.closes, 1);
  });
}

test('catalog-driven requests use the actual full name and join the fill to early subgroups and datagrams', async t => {
  const { calls, profile, requests, videoReady, group, fill, datagrams } = fixture(t, {
    initial: [{ role: 'video', name: 'cam', namespace: 'other/live' }], limits: { 2: [42, 1] },
  });
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  assert.deepEqual(requests.get(2), [encodeSubscribeRequest({
    requestId: 2, namespace: ['other', 'live'], trackName: 'cam', priority: 64,
  })]);
  const video = await videoReady.promise;
  group(2, 42, 2, [99], [16, 12]);
  await setImmediate();
  assert.equal(video.decoded.length, 0);
  fill(2, 42, [{ payload: [1], props: [9, 1, 0xe8, 7, 10] }, { payload: [2], props: [16, 11] }]);
  await setImmediate();
  datagrams().enqueue(Uint8Array.of(0x09, 2, 42, 3, 2, 16, 13, 100));
  group(2, 42, 1, [22], [16, 11]);
  await setImmediate();
  assert.deepEqual(video.decoded.map(c => c.timestamp), [10, 11, 12, 13]);
  assert.deepEqual(calls.errors, []);
});

test('roleless LOC tracks subscribe by codec and full name even when video framerate is unavailable', async t => {
  const { calls, profile, group, requests, audioReady, videoReady } = fixture(t, { initial: null });
  const opening = startMoqPlay({ ...profile, tracks: 'auto' });
  await setImmediate();
  const base = { packaging: 'loc', isLive: true, bitrate: 100000 };
  group(1, 0, 0, encodeUtf8(JSON.stringify({ version: 'draft-02', tracks: [
    { ...base, name: 'video', codec: 'future' },
    { ...base, name: 'protected', codec: 'vp8', encryptionScheme: 'future' },
    { ...base, name: 'cam', codec: 'avc1.42001f' },
    { ...base, name: 'mic', codec: 'opus', samplerate: 48000, channelConfig: '2' },
  ] })));
  const player = await opening;
  t.after(player.stop);
  assert.equal(calls.requests, 4);
  for (const [i, trackName, priority] of [[2, 'cam', 64], [3, 'mic', 32]]) {
    assert.deepEqual(requests.get(i), [encodeSubscribeRequest({
      requestId: 2 * (i - 1), namespace: ['yams', 'live', 'cam'], trackName, priority,
    })]);
  }
  assert.equal((await videoReady.promise).config.codec, 'avc1.42001f');
  assert.equal((await audioReady.promise).config.codec, 'opus');
  assert.deepEqual(calls.errors, []);
});

test('missing catalog delta triggers one REQUEST_UPDATE fill and replaces the old alias after its reply', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { calls, profile, requests, replies, group, fill, snapshot, videoReady } = fixture(t);
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const original = await videoReady.promise;
  group(1, 0, 2, encodeUtf8('{"generatedAt":2,"deltaUpdate":[]}'));
  await setImmediate();
  assert.deepEqual(requests.get(1)[1], encodeFillUpdate(4));
  fill(4, 1, [{ payload: snapshot([{ role: 'video', name: 'alt' }]) }]);
  await setImmediate();
  assert.equal(calls.requests, 3);
  replies.get(1).enqueue(Uint8Array.of(7, 4, 1, 9, 1, 0));
  await setImmediate();
  assert.deepEqual(requests.get(3), [encodeSubscribeRequest({
    requestId: 6, namespace: ['yams', 'live', 'cam'], trackName: 'alt', priority: 64,
  })]);
  assert.equal(original.state, 'closed');
  group(2, 2, 0, [123], [16, 14]);
  await setImmediate();
  t.mock.timers.tick(5000);
  assert.deepEqual(original.decoded, []);
  assert.deepEqual(calls.errors, []);
});

test('a contiguous replay of the same catalog group closes the hole without changing the media alias', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { calls, profile, requests, replies, group, fill, snapshot, videoReady } = fixture(t);
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const delta = n => encodeUtf8(JSON.stringify({
    generatedAt: n, deltaUpdate: [{ op: 'update', tracks: [{ parentName: 'video', bitrate: 100000 + n }] }],
  }));
  group(1, 0, 2, delta(2));
  await setImmediate();
  replies.get(1).enqueue(Uint8Array.of(7, 4, 1, 9, 0, 2));
  fill(4, 0, [snapshot(['video', 'audio']), delta(1), delta(2)].map(payload => ({ payload })));
  await setImmediate();
  group(1, 0, 2, delta(2));
  group(1, 0, 3, delta(3));
  group(2, 1, 0, [7], [16, 7]);
  await setImmediate();
  t.mock.timers.tick(5000);
  assert.equal(requests.get(1).length, 2);
  assert.equal(calls.requests, 3);
  assert.deepEqual((await videoReady.promise).decoded.map(chunk => chunk.timestamp), [7]);
  assert.deepEqual(calls.errors, []);
});

for (const [label, reply] of [
  ['no Largest', [7, 1, 0]],
  ['a boundary before the gap', [7, 4, 1, 9, 0, 1]],
  ['no response', null],
  ['no Fill', [7, 4, 1, 9, 1, 0]],
  ['short Fill', [7, 4, 1, 9, 1, 1]],
  ['empty catalog object', [7, 4, 1, 9, 1, 0]],
  ['PUBLISH_DONE', [11, 3, 2, 2, 0]],
]) {
  test('one catalog repair terminates on ' + label, async t => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { calls, profile, requests, replies, group, fill, snapshot } = fixture(t);
    const player = await startMoqPlay(profile);
    t.after(player.stop);
    group(1, 0, 2, encodeUtf8('{"generatedAt":2,"deltaUpdate":[]}'));
    await setImmediate();
    assert.deepEqual(requests.get(1)[1], encodeFillUpdate(4));
    if (reply) replies.get(1).enqueue(Uint8Array.from(reply));
    if (label === 'short Fill') fill(4, 1, [{ payload: snapshot([{ role: 'video', name: 'alt' }]) }]);
    if (label === 'empty catalog object') fill(4, 1, [{ payload: [] }]);
    await setImmediate();
    if (label === 'no response' || label === 'no Fill') {
      assert.deepEqual(calls.errors, []);
      t.mock.timers.tick(5000);
      await setImmediate();
    }
    assert.equal(requests.get(1).length, 2);
    assert.equal(calls.requests, 3);
    assert.deepEqual(calls.errors.map(error => error.code), ['moqCatalog']);
    assert.equal(calls.closes, 1);
  });
}

test('LOC object-property configuration follows each new group and object-mapped data is reordered', async t => {
  const { calls, profile, videoReady, group, object, snapshot } = fixture(t, { initial: null });
  const opening = startMoqPlay(profile);
  await setImmediate();
  const data = JSON.parse(new TextDecoder().decode(snapshot([
    { role: 'video', initRef: 'config', packagingMetadata: 'streamMapping=object' },
  ])));
  data.initDataList = [{ id: 'config', type: 'object-property', data: '0x0D' }];
  group(1, 0, 0, encodeUtf8(JSON.stringify(data)));
  const player = await opening;
  t.after(player.stop);
  object(2, 1, 1, [42], [16, 2]);
  object(2, 1, 0, [43], [13, 3, 1, 2, 3, 3, 1]);
  const decoder = await videoReady.promise;
  await setImmediate();
  assert.deepEqual([...decoder.config.description], [1, 2, 3]);
  assert.deepEqual(decoder.decoded.map(c => c.timestamp), [1, 2]);
  object(2, 2, 0, [44], [13, 2, 5, 6, 3, 3]);
  await setImmediate();
  assert.deepEqual([...decoder.config.description], [5, 6]);
  assert.deepEqual(decoder.decoded.map(c => c.timestamp), [1, 2, 3]);
  assert.deepEqual(calls.errors, []);
});

test('one stranded object expires its group even without further network activity', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { calls, profile, object, videoReady } = fixture(t, {
    initial: [{ role: 'video', packagingMetadata: 'streamMapping=object' }],
  });
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const video = await videoReady.promise;
  object(2, 1, 1, [2], [16, 2]);
  await setImmediate();
  t.mock.timers.tick(4999);
  object(2, 1, 0, [1], [16, 1]);
  await setImmediate();
  object(2, 2, 1, [4], [16, 4]);
  await setImmediate();
  t.mock.timers.tick(5000);
  await setImmediate();
  object(2, 2, 0, [3], [16, 3]);
  await setImmediate();
  object(2, 3, 0, [5], [16, 5]);
  await setImmediate();
  assert.deepEqual(video.decoded.map(chunk => chunk.timestamp), [1, 2, 5]);
  assert.deepEqual(calls.errors, []);
});

test('PUBLISH_DONE reports an unresolved object gap before retiring and clears its deadline', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const events = [];
  const delivery = new TrackDelivery({ cancel() { events.push('cancel'); } }, {
    mapping: 'object', gap() { events.push('gap'); }, ended() { events.push('ended'); },
    async object() { events.push('sample'); },
  });
  await delivery.read({}, () => delivery.receive({
    groupId: 1n, objectId: 1n, properties: new Map(), status: 0n, payload: Uint8Array.of(1),
  }));
  delivery.published(1n);
  t.mock.timers.tick(5000);
  await setImmediate();
  assert.deepEqual(events, ['gap', 'cancel', 'ended']);
});

test('object order is shared and bounded across tracks, with duplicate locations charged once', async t => {
  const { calls, profile, object } = fixture(t, {
    initial: ['video', 'audio'].map(role => ({ role, packagingMetadata: 'streamMapping=object' })),
  });
  const player = await startMoqPlay({ ...profile, tracks: 'auto' });
  t.after(player.stop);
  for (const alias of [2, 3]) {
    for (let i = 1; i <= 32; i++) object(alias, 1, i, [i], [16, i]);
    object(alias, 1, 1, [1], [16, 1]);
    await setImmediate();
  }
  assert.deepEqual(calls.errors, []);
  object(2, 1, 33, [33], [16, 33]);
  await setImmediate();
  assert.deepEqual(calls.errors.map(error => error.code), ['moqReceiveBacklog']);
});

test('an object waiting on its predecessor charges both properties and payload', async () => {
  const delivery = new TrackDelivery({ cancel() {} }, { mapping: 'object' });
  const object = {
    groupId: 1n, objectId: 1n, status: 0n, payload: new Uint8Array(8 * 1024 * 1024),
    properties: new Map([[13n, Uint8Array.of(1)]]),
  };
  await assert.rejects(delivery.receive(object), { code: 'moqReceiveBacklog' });
  delivery.retire();
});

test('object mapping drains the Fill prefix once, then waits for any hole in the live suffix', async t => {
  const { calls, profile, object, fill, videoReady } = fixture(t, {
    initial: [{ role: 'video', packagingMetadata: 'streamMapping=object' }], limits: { 2: [42, 1] },
  });
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const video = await videoReady.promise;
  object(2, 42, 3, [4], [16, 4]);
  object(2, 42, 1, [9], [16, 9]);
  await setImmediate();
  fill(2, 42, [{ payload: [1], props: [16, 1] }, { payload: [2], props: [16, 2] }]);
  await setImmediate();
  assert.deepEqual(video.decoded.map(chunk => chunk.timestamp), [1, 2]);
  object(2, 42, 2, [3], [16, 3]);
  await setImmediate();
  assert.deepEqual(video.decoded.map(chunk => chunk.timestamp), [1, 2, 3, 4]);
  assert.deepEqual(calls.errors, []);
});

test('a mapping change retires the old Fill and the live objects buffered behind it', async t => {
  const { calls, profile, group, object, fill, catalog, videoReady } = fixture(t, {
    initial: [{ role: 'video', packagingMetadata: 'streamMapping=object' }], limits: { 2: [42, 0] },
  });
  const decode = t.mock.method(globalThis.VideoDecoder.prototype, 'decode');
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const old = await videoReady.promise;
  object(2, 42, 1, [2], [16, 2]);
  await setImmediate();
  catalog(['video']);
  await setImmediate();
  assert.equal(old.state, 'closed');
  fill(2, 42, [{ payload: [1], props: [16, 1] }]);
  group(3, 43, 0, [3], [16, 3]);
  await setImmediate();
  assert.deepEqual(decode.mock.calls.map(call => call.arguments[0].timestamp), [3]);
  assert.deepEqual(calls.errors, []);
});

test('a mutable configuration cannot also be supplied in SUBSCRIBE_OK', async t => {
  const { calls, profile, entered } = fixture(t, {
    stall: 2, initial: [{ role: 'video', initData: { type: 'object-property', data: '0x0D' } }],
  });
  const opening = startMoqPlay(profile);
  const reply = await entered.promise;
  reply.enqueue(Uint8Array.of(4, 5, 2, 0, 13, 1, 42));
  await assert.rejects(opening, { code: 'moqVideoConfig' });
  assert.equal(calls.closes, 1);
});

test('an immutable configuration from SUBSCRIBE_OK cannot be replaced on an object', async t => {
  const { calls, profile, entered, group, audioReady } = fixture(t, {
    stall: 2, initial: [{ role: 'audio', initData: { type: 'track-property', data: '0x0F' } }],
  });
  const opening = startMoqPlay({ ...profile, tracks: 'audio' });
  const reply = await entered.promise;
  reply.enqueue(Uint8Array.of(4, 5, 2, 0, 15, 1, 42));
  const handle = await opening;
  t.after(handle.stop);
  const decoder = await audioReady.promise;
  assert.deepEqual([...decoder.config.description], [42]);
  group(2, 1, 0, [1], [16, 1]);
  await setImmediate();
  group(2, 2, 0, [2], [15, 1, 43, 1, 2]);
  await setImmediate();
  assert.deepEqual(decoder.decoded.map(chunk => chunk.timestamp), [1]);
  assert.deepEqual(calls.errors.map(error => error.code), ['moqAudioConfig']);
  assert.equal(calls.closes, 1);
});

for (const [label, initData, props] of [
  ['undeclared', undefined, [13, 1, 42, 3, 1]],
  ['inline override', 'AQ==', [13, 1, 42, 3, 1]],
  ['wrong role', { type: 'object-property', data: '0x0D' }, [13, 1, 42, 2, 1, 43, 1, 1]],
  ['empty', { type: 'object-property', data: '0x0D' }, [13, 0, 3, 1]],
]) {
  test('selected video rejects ' + label + ' object configuration before decoding', async t => {
    const { calls, profile, group } = fixture(t, { initial: [{ role: 'video', initData }] });
    const decode = t.mock.method(globalThis.VideoDecoder.prototype, 'decode');
    const handle = await startMoqPlay(profile);
    t.after(handle.stop);
    group(2, 1, 0, [1], props);
    await setImmediate();
    assert.equal(decode.mock.callCount(), 0);
    assert.deepEqual(calls.errors.map(error => error.code), ['moqVideoConfig']);
    assert.equal(calls.closes, 1);
  });
}

test('failed optional audio reconfiguration discards the old decoder until a valid object config', async t => {
  const { calls, profile, group, audioReady, videoReady } = fixture(t, {
    initial: ['video', { role: 'audio', initData: { type: 'object-property', data: '0x0F' } }],
  });
  const decode = t.mock.method(globalThis.AudioDecoder.prototype, 'decode');
  const player = await startMoqPlay({ ...profile, tracks: 'auto' });
  t.after(player.stop);
  const video = await videoReady.promise;
  group(3, 1, 0, [1], [15, 1, 42, 1, 1]);
  const old = await audioReady.promise;
  const configure = t.mock.method(globalThis.AudioDecoder.prototype, 'configure', () => {
    throw new DOMException('PRIVATE audio configuration', 'NotSupportedError');
  });
  group(3, 2, 0, [2], [15, 1, 43, 1, 2]);
  await setImmediate();
  configure.mock.restore();
  group(3, 2, 1, [3], [16, 3]);
  group(2, 1, 0, [4], [16, 4]);
  await setImmediate();
  assert.equal(old.state, 'closed');
  assert.deepEqual(old.decoded.map(chunk => chunk.timestamp), [1]);
  assert.deepEqual(video.decoded.map(chunk => chunk.timestamp), [4]);
  group(3, 3, 0, [5], [15, 1, 42, 1, 5]);
  await setImmediate();
  assert.deepEqual(decode.mock.calls.map(call => call.arguments[0].timestamp), [1, 5]);
  assert.notEqual(decode.mock.calls[1].this, old);
  assert.deepEqual(calls.errors, []);
  assert.equal(calls.closes, 0);
});

test('object initialization survives a bitrate update but not a change of audio format', async t => {
  const track = { role: 'audio', codec: 'mp4a.40.2', packagingMetadata: 'streamMapping=object',
    initData: { type: 'object-property', data: '0x0F' } };
  const { calls, profile, catalog, object, audioReady } = fixture(t, { initial: [track] });
  const decode = t.mock.method(globalThis.AudioDecoder.prototype, 'decode');
  const player = await startMoqPlay({ ...profile, tracks: 'audio' });
  t.after(player.stop);
  object(2, 1, 0, [1], [15, 2, 0x11, 0x90, 1, 1]);
  const old = await audioReady.promise;
  catalog([{ ...track, bitrate: 96000 }]);
  await setImmediate();
  object(2, 1, 1, [2], [16, 2]);
  await setImmediate();
  assert.deepEqual(old.decoded.map(chunk => chunk.timestamp), [1, 2]);

  assert.equal(calls.requests, 3);
  object(2, 2, 1, [9], [16, 9]);
  await setImmediate();
  catalog([{ ...track, samplerate: 44100 }]);
  await setImmediate();
  assert.equal(old.state, 'closed');
  assert.equal(calls.requests, 4);
  object(2, 2, 0, [8], [15, 2, 0x11, 0x90, 1, 8]);
  object(3, 2, 0, [3], [16, 3]);
  await setImmediate();
  object(3, 3, 0, [4], [15, 2, 0x12, 0x10, 1, 4]);
  await setImmediate();
  assert.deepEqual(decode.mock.calls.map(call => call.arguments[0].timestamp), [1, 2, 4]);
  assert.equal(decode.mock.calls[2].this.config.sampleRate, 44100);
  assert.deepEqual(calls.errors, []);
});

function keyFrame(calls, timestamp = 100) {
  calls.output({ type: 'key', timestamp, byteLength: 1, copyTo(dst) { dst.set([5]); } },
    { decoderConfig: { codec: 'avc1.42001f', description: Uint8Array.of(1, 66, 0, 31).buffer } });
}

async function publishedGroup(stream) {
  return (await subgroupReader(stream[0]).readUniHeader()).groupId;
}

test('publisher restarts advance both group sequences for the same name even with a stalled or regressing clock', async t => {
  let now = Date.now();
  t.mock.method(Date, 'now', () => now);
  let previous = 0n;
  for (const round of ['first', 'same tick', 'clock rollback']) {
    if (round === 'clock rollback') now -= 60_000;
    await t.test(round, async child => {
      const { calls, unis, requests } = fixture(child, { publishing: true });
      const handle = await startMoqPublish(publish);
      keyFrame(calls);
      keyFrame(calls, 200);
      await handle.stop();
      const [catalog, video, nextVideo, nextCatalog] = await Promise.all(unis.slice(1).map(publishedGroup));
      assert.ok(catalog > previous && video > previous);
      assert.equal(nextVideo, video + 1n);
      assert.equal(nextCatalog, catalog + 1n);
      previous = nextVideo > nextCatalog ? nextVideo : nextCatalog;
      for (const request of requests.values()) assert.deepEqual([...request.at(-1)], [11, 3, 2, 2, 0]);
    });
  }
});

for (const [reason, frame, code] of [
  ['PAUSED=2', [2, 4, 1, 1, 0x11, 2], 0x305],
  ['PAUSED=2 after an unsupported timeout', [2, 6, 1, 2, 2, 0, 0x0f, 2], 0x305],
  ['PUBLISH_STATE_NOTIFY from a subscriber', [0x22, 1, 0], 0x304],
]) {
  test('publisher closes the session for ' + reason, async t => {
    const { calls, requests, replies } = fixture(t, { publishing: true });
    const handle = await startMoqPublish(publish);
    t.after(handle.stop);
    replies.get(2).enqueue(Uint8Array.from(frame));
    await setImmediate();
    assert.equal(calls.closeCode, code);
    assert.equal(requests.get(2).length, 1, 'no application rejection for a protocol error');
  });
}

test('publisher rejects an unsupported update before any media with zero streams', async t => {
  const { replies, requests } = fixture(t, { publishing: true });
  const handle = await startMoqPublish(publish);
  t.after(handle.stop);
  replies.get(2).enqueue(Uint8Array.of(2, 4, 1, 1, 0x11, 0));
  await setImmediate();
  assert.deepEqual(requests.get(2).slice(1).map(data => [...data]), [[5, 3, 3, 0, 0], [11, 3, 8, 0, 0]]);
});

test('failed update queued behind a blocked acknowledgement wins a concurrent stop', async t => {
  const { calls, requests, replies, unis } = fixture(t, { publishing: true });
  const hold = Promise.withResolvers();
  calls.onReply = (id, bytes) => id === 2 && bytes[0] === MSG_REQUEST_OK ? hold.promise : undefined;
  const handle = await startMoqPublish(publish);
  t.after(() => { hold.resolve(); return handle.stop(); });
  keyFrame(calls);
  await setImmediate();
  replies.get(2).enqueue(Uint8Array.of(2, 4, 1, 1, 0x20, 1, 2, 4, 3, 1, 0x11, 1));
  await setImmediate();
  assert.equal(unis[2].closed, true);
  const stopping = handle.stop();
  await setImmediate();
  hold.resolve();
  await stopping;
  assert.deepEqual(requests.get(2).slice(1).map(bytes => bytes[0]), [MSG_REQUEST_OK, MSG_REQUEST_ERROR, MSG_PUBLISH_DONE]);
  assert.deepEqual([...requests.get(2).at(-1)], [11, 3, 8, 1, 0]);
});

for (const pending of ['open', 'close']) {
  test('failed update seals the publisher and waits for media ' + pending + ' before PUBLISH_DONE', async t => {
    const { calls, profile, requests, replies, unis } = fixture(t, { publishing: true });
    const hold = Promise.withResolvers();
    const closedAtDone = [];
    calls[pending === 'open' ? 'openUni' : 'closeUni'] = stream => stream === unis[2] ? hold.promise : undefined;
    calls.onReply = (id, bytes) => {
      if (id === 2 && bytes[0] === MSG_PUBLISH_DONE) closedAtDone.push(unis[2].closed);
    };
    const handle = await startMoqPublish({ ...publish, onError: profile.onError });
    t.after(() => { hold.resolve(); return handle.stop(); });
    keyFrame(calls);
    await setImmediate();
    assert.equal(unis.length, 3);
    replies.get(2).enqueue(Uint8Array.of(2, 4, 1, 1, 0x20, 1, 2, 4, 3, 1, 0x11, 1));
    await setImmediate();
    assert.deepEqual(requests.get(2).slice(1).map(bytes => bytes[0]), [MSG_REQUEST_OK, MSG_REQUEST_ERROR]);
    assert.deepEqual(closedAtDone, []);
    assert.equal(calls.closes, 0);
    keyFrame(calls, 200);
    await setImmediate();
    const stopping = handle.stop();
    hold.resolve();
    await stopping;
    assert.deepEqual(closedAtDone, [true]);
    assert.deepEqual([...requests.get(2).at(-1)], [11, 3, 8, 1, 0]);
    assert.equal(unis.length, 3, 'no reopening the failed track or publishing a final catalog after failure');
    assert.equal(calls.closes, 1);
  });
}

async function publishedObject(unis, alias) {
  const writes = unis.slice(1).find(([header]) => header[1] === alias);
  const reader = subgroupReader(concatBytes(...writes));
  return reader.readSubgroupObject(await reader.readUniHeader());
}

test('publisher writes live MSF draft-02 snapshots with referenced AVC and AAC descriptions', async t => {
  const { calls, options, unis, input } = audioPublisher(t);
  const handle = await startMoqPublish({ ...options, audioCodec: 'aac' });
  t.after(handle.stop);
  input.enqueue({ sampleRate: 48000, numberOfChannels: 2, timestamp: 42, duration: 20000, close() {} });
  await setImmediate();
  const chunk = { type: 'key', byteLength: 1, timestamp: 42, copyTo(bytes) { bytes[0] = 42; } };
  const config = { decoderConfig: { description: Uint8Array.of(1, 0x42, 0, 0x1f) } };
  calls.output(chunk, config);
  await setImmediate();
  calls.output(chunk, config);
  calls.audioOutput(chunk, {});
  await setImmediate();
  const catalogs = unis.slice(1).filter(([header]) => header[1] === 1);
  assert.equal(catalogs.length, 1);
  const [[header, record]] = catalogs;
  const firstVideoGroup = await publishedGroup(unis.slice(1).find(([bytes]) => bytes[1] === 2));
  assert.ok(firstVideoGroup > 0n);
  assert.deepEqual([...header], [0x59, 1, ...encodeVi64(firstVideoGroup), 0]);
  assert.deepEqual([...record.subarray(0, 2)], [0, 0]);
  const length = tryDecodeVi64(record, 2);
  const payload = record.subarray(2 + length.bytesRead);
  assert.equal(BigInt(payload.length), length.value);
  const doc = JSON.parse(new TextDecoder().decode(payload));
  assert.equal(doc.version, 'draft-02');
  assert.ok(!('isComplete' in doc));
  assert.deepEqual(doc.initDataList, [
    { id: 'video-config', type: 'object-property', data: '0x0D' },
    { id: 'audio-config', type: 'object-property', data: '0x0F' },
  ]);
  assert.deepEqual(doc.tracks.map(track => track.codec), ['avc1.42001f', 'mp4a.40.2']);
  for (const track of doc.tracks) {
    assert.equal(track.namespace, 'yams/live/cam');
    assert.equal(track.isLive, true);
    assert.equal(track.initRef, track.name + '-config');
    assert.equal(track.packagingMetadata, 'streamMapping=group');
    assert.ok(!('initData' in track || 'streamMapping' in track));
  }
  assert.deepEqual((await publishedObject(unis, 2)).properties.get(13n), Uint8Array.of(1, 66, 0, 31));
  assert.deepEqual((await publishedObject(unis, 3)).properties.get(15n), Uint8Array.of(0x11, 0x90));
  assert.deepEqual(calls.errors, []);
});

test('publisher keeps the newest audio description when the first catalog waits for stream credit', async t => {
  const credit = Promise.withResolvers();
  const { calls, options, unis, input, requests } = audioPublisher(t);
  calls.openUni = stream => stream === unis[1] ? credit.promise : undefined;
  const handle = await startMoqPublish(options);
  t.after(() => { credit.resolve(); return handle.stop(); });
  input.enqueue({ sampleRate: 48000, numberOfChannels: 2, timestamp: 42, duration: 20000, close() {} });
  await setImmediate();
  const chunk = { type: 'key', byteLength: 1, timestamp: 42, copyTo(bytes) { bytes[0] = 42; } };
  calls.output(chunk, { decoderConfig: { description: Uint8Array.of(1, 0x42, 0, 0x1f) } });
  await setImmediate();
  assert.equal(unis.length, 2); // SETUP and the pending catalog stream.
  calls.audioOutput(chunk, { decoderConfig: { description: Uint8Array.of(1, 2, 3) } });
  await setImmediate();
  credit.resolve();
  await setImmediate();
  const catalogs = unis.slice(1).filter(([header]) => header[1] === 1);
  assert.equal(catalogs.length, 2);
  const [initial, updated] = await Promise.all(catalogs.map(publishedGroup));
  assert.ok(initial > 0n);
  assert.equal(updated, initial + 1n);
  const record = catalogs[1][1];
  const doc = JSON.parse(new TextDecoder().decode(record.subarray(2 + tryDecodeVi64(record, 2).bytesRead)));
  assert.deepEqual(doc.initDataList.find(entry => entry.id === 'audio-config'),
    { id: 'audio-config', type: 'object-property', data: '0x0F' });
  assert.deepEqual((await publishedObject(unis, 3)).properties.get(15n), Uint8Array.of(1, 2, 3));
  await handle.stop();
  assert.equal(await publishedGroup(unis.at(-1)), updated + 1n);
  assert.deepEqual([...requests.get(1).at(-1)], [11, 3, 2, 3, 0], 'two snapshots and the complete catalog');
  for (const id of [2, 3]) assert.deepEqual([...requests.get(id).at(-1)], [11, 3, 2, 1, 0]);
  assert.deepEqual(calls.errors, []);
});

test('player binds only exact subscribed names and applies ordered edits from a single subgroup', async t => {
  const { calls, profile, subgroup, wireCatalog, requests } = fixture(t, { initial: null });
  const opening = startMoqPlay({ ...profile, tracks: 'auto' });
  await setImmediate();
  const stream = subgroup(1, 7);
  const snapshot = example().snapshot;
  snapshot.tracks.push({ name: 'audio', packaging: 'loc', role: 'audio', isLive: true,
    codec: 'mp4a.40.2', bitrate: 128000, samplerate: 48000, channelConfig: '2', initRef: 'asc' });
  stream.push(encodeUtf8(JSON.stringify(snapshot)));
  const player = await opening;
  t.after(player.stop);
  assert.equal(player.stream.getVideoTracks().length, 1);
  assert.equal(calls.configured.length, 2);
  const [initialVideo, audio] = calls.configured;
  assert.deepEqual(requests.get(2), [encodeSubscribeRequest({
    requestId: 2, namespace: catalogNamespace, trackName: 'video-1080', priority: 64,
  })]);
  assert.deepEqual([...initialVideo.config.description], [1, 0x42, 0, 0x1f]);
  assert.equal(audio.name, 'AudioDecoder');
  assert.deepEqual([...audio.config.description], [0x11, 0x90]);
  const send = (...deltaUpdate) => stream.push(encodeUtf8(JSON.stringify({ generatedAt: 1700000000001, deltaUpdate })));
  send({ op: 'clone', tracks: [{ parentName: 'video-1080', name: 'video' }] },
       { op: 'remove', tracks: [{ name: 'video-1080' }] });
  await setImmediate();
  assert.equal(player.stream.getVideoTracks().length, 1);
  assert.equal(initialVideo.decoder.state, 'closed');
  const video = calls.configured[2];
  assert.equal(video.name, 'VideoDecoder');
  assert.deepEqual([...video.config.description], [1, 0x42, 0, 0x1f]);
  send({ op: 'update', tracks: [{ parentName: 'video', bitrate: 1000000 }] });
  await setImmediate();
  assert.equal(calls.configured.length, 3);
  send({ op: 'clone', tracks: [{ parentName: 'video', name: 'replacement' }] },
       { op: 'remove', tracks: [{ name: 'video' }, { name: 'audio' }] },
       { op: 'update', tracks: [{ parentName: 'replacement', name: 'video' }] });
  await setImmediate();
  assert.equal(video.decoder.state, 'closed');
  assert.equal(audio.decoder.state, 'closed');
  assert.equal(player.stream.getAudioTracks().length, 0);
  assert.equal(calls.configured.length, 4);
  assert.equal(calls.configured[3].decoder.state, 'configured');
  wireCatalog({ version: 1, tracks: [] }, 7, 1);
  wireCatalog({ version: 1, tracks: [] }, 6);
  await setImmediate();
  assert.equal(calls.configured.length, 4);
  assert.deepEqual(calls.errors, []);
  send({ op: 'add', tracks: [snapshot.tracks[2]] });
  await setImmediate();
  assert.equal(player.stream.getAudioTracks().length, 1);
  assert.equal(calls.configured.length, 5);
  stream.close();
});

test('a foreign namespace cannot retire a same-named decoder or change the destination', async t => {
  const { calls, profile, wireCatalog } = fixture(t);
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  wireCatalog({ generatedAt: 1, deltaUpdate: [
    { op: 'remove', tracks: [{ namespace: 'yams/live/PRIVATE', name: 'video' }] },
  ] }, 0, 1);
  await setImmediate();
  assert.equal(calls.configured.length, 1);
  assert.equal(calls.requests, 3);
  assert.equal(calls.errors.length, 1);
  assert.equal(calls.errors[0].code, 'moqCatalog');
  assert.doesNotMatch(String(calls.errors[0].cause), /PRIVATE/);
  assert.equal(calls.closes, 1);
});

test('MoQ #703 validates Opus TOC duration, lengths, padding and the 120 ms limit before inference', () => {
  const duration = (...bytes) => opusPacketDurationUs(Uint8Array.of(...bytes));
  for (let config = 0; config < 32; config++) {
    const durations = config < 12 ? [10000, 20000, 40000, 60000]
      : config < 16 ? [10000, 20000] : [2500, 5000, 10000, 20000];
    const expected = durations[config % durations.length];
    for (const stereo of [0, 4]) {
      const toc = (config << 3) | stereo;
      assert.equal(duration(toc), expected); // DTX
      assert.equal(duration(toc | 1, 1, 2), expected * 2);
      assert.equal(duration(toc | 2, 1, 1, 2, 3), expected * 2);
      assert.equal(duration(toc | 3, 0x82, 1, 1, 2, 3), expected * 2);
    }
  }
  assert.equal(duration(0x83, 48), 120000);
  assert.equal(duration(0x83, 0x42, 255, 1, 1, 2, ...new Uint8Array(255)), 5000);
  assert.equal(duration(0x82, 255, 255, ...new Uint8Array(1275)), 5000);
  for (const invalid of [
    [], [0x81, 1], [0x82], [0x82, 1], [0x82, 252], [0x83], [0x83, 0],
    [0x83, 49], [0x1b, 3], [0x83, 0x41], [0x83, 0x41, 1], [0x83, 0xc2, 1, 0],
    [0x83, 0x82, 2, 1], [0x83, 2, 1], [0x80, ...new Uint8Array(1276)],
  ]) assert.equal(duration(...invalid), null);
});

for (const type of ['track-property', 'object-property']) {
  test(`MSF #770 equivalent ${type} IDs keep the subscription, decoder and Opus clock`, async t => {
    const { calls, profile, wireCatalog, subgroup, entered } = fixture(t, { initial: null, stall: 2 });
    const opening = startMoqPlay({ ...profile, tracks: 'audio' });
    await setImmediate();
    const track = { name: 'audio', role: 'audio', packaging: 'loc', isLive: true, codec: 'opus',
      samplerate: 48000, channelConfig: '2', initRef: 'A', bitrate: 64000 };
    const initDataList = [{ id: 'A', type, data: '0x0F' }, { id: 'B', type, data: '0x0f' }];
    wireCatalog({ version: 'draft-02', tracks: [track], initDataList }, 8);
    const reply = await entered.promise;
    const bytes = Uint8Array.from(Buffer.from('T3B1c0hlYWQBAgAAgLsAAAAAAA==', 'base64'));
    const immutable = type === 'track-property';
    reply.enqueue(encodeFramedControlMessage(MSG_SUBSCRIBE_OK,
      Uint8Array.of(2, 0, ...(immutable ? [15, bytes.length, ...bytes] : []))));
    const player = await opening;
    t.after(player.stop);
    const media = subgroup(2, 4);
    const packet = Uint8Array.of(0x84, 0xff, 0xfe);
    media.push(packet, 0, [...(immutable ? [] : [{ key: 15, bytes }]), { key: 16, varint: 100000 }]);
    await setImmediate();
    assert.deepEqual(calls.decoded, [['AudioDecoder', 100000]]);
    wireCatalog({ generatedAt: 9, deltaUpdate: [
      { op: 'update', tracks: [{ parentName: 'audio', initRef: 'B' }] },
    ] }, 8, 1);
    await setImmediate();
    assert.equal(calls.requests, 3);
    media.push(packet);
    await setImmediate();
    assert.equal(calls.configured.length, 1);
    assert.deepEqual(calls.decoded, [['AudioDecoder', 100000], ['AudioDecoder', 102500]]);
    assert.deepEqual(calls.errors, []);
  });
}

test('MoQ #703 infers only contiguous Opus time and keeps the clock across metadata and equivalent initRef', async t => {
  const { calls, profile, wireCatalog, subgroup, entered } = fixture(t, { initial: null, stall: 2 });
  const opening = startMoqPlay({ ...profile, tracks: 'audio' });
  await setImmediate();
  const initDataList = ['A', 'B'].map(id => ({ id, type: 'inline', data: 'T3B1c0hlYWQBAgAAgLsAAAAAAA==' }));
  wireCatalog({ version: 'draft-02', initDataList, tracks: [{
    name: 'audio', role: 'audio', packaging: 'loc', isLive: true, samplerate: 48000,
    channelConfig: '2', codec: 'opus', initRef: 'A', bitrate: 64_000, timescale: 48_000,
  }] }, 8);
  const reply = await entered.promise;
  reply.enqueue(encodeFramedControlMessage(MSG_SUBSCRIBE_OK, Uint8Array.of(2, 0, 8, ...encodeVi64(48000))));
  const player = await opening;
  t.after(player.stop);
  const media = subgroup(2, 4);
  const short = Uint8Array.of(0x84, 0xff, 0xfe);
  media.push(short, 0, [{ key: 16, varint: 4800 }]);
  await setImmediate();
  wireCatalog({ generatedAt: 9, deltaUpdate: [
    { op: 'update', tracks: [{ parentName: 'audio', initRef: 'B', bitrate: 96_000 }] },
  ] }, 8, 1);
  await setImmediate();
  // A duplicate and a stale group must not replace the next object's anchor.
  subgroup(2, 4).push(short, 0, [{ key: 16, varint: 1 }]);
  subgroup(2, 3).push(short, 0, [{ key: 16, varint: 2 }]);
  await setImmediate();
  media.push(Uint8Array.of(0xf8, 0xff, 0xfe));
  media.push(short);
  media.push(short, 1, [{ key: 16, varint: 9600 }]);
  media.push(short);
  const next = subgroup(2, 5);
  await setImmediate();
  next.push(short, 0, [{ key: 16, varint: 0 }]);
  next.push(short);
  await setImmediate();
  assert.deepEqual(calls.decoded.map(([, pts]) => pts), [100000, 102500, 122500, 200000, 202500, 0, 2500]);
  assert.equal(calls.configured.length, 1);
  assert.deepEqual(calls.errors, []);
});

for (const reason of ['first', 'gap', 'group', 'ended', 'timescale', 'malformed', 'multistream', 'aac', 'video']) {
  test(`MoQ #703 never supplies zero for an unknown timestamp (${reason})`, async t => {
    const video = reason === 'video';
    const { calls, profile, wireCatalog, subgroup, audioReady, videoReady } = fixture(t, {
      initial: video ? ['video'] : [{ role: 'audio', codec: reason === 'aac' ? 'mp4a.40.2' : 'opus',
        channelConfig: reason === 'multistream' ? '3' : '2' }],
    });
    const player = await startMoqPlay({ ...profile, tracks: video ? 'video' : 'audio' });
    t.after(player.stop);
    await (video ? videoReady : audioReady).promise;
    const media = subgroup(2, 3);
    const short = Uint8Array.of(0x84, 0xff, 0xfe);
    if (reason !== 'first' && !video) {
      media.push(reason === 'malformed' ? Uint8Array.of(0x87) : short, 0, [{ key: 16, varint: 100000 }]);
      await setImmediate();
    }
    if (reason === 'ended' || reason === 'timescale') {
      const ops = reason === 'timescale'
        ? [{ op: 'update', tracks: [{ parentName: 'audio', timescale: 48_000 }] }]
        : [{ op: 'remove', tracks: [{ name: 'audio' }] },
           { op: 'add', tracks: [{ name: 'audio', role: 'audio', isLive: true, packaging: 'loc',
             codec: 'opus', samplerate: 48000, channelConfig: '2', bitrate: 128000 }] }];
      wireCatalog({ generatedAt: 41, deltaUpdate: ops }, 0, 1);
      await setImmediate();
    }
    const before = calls.decoded.length;
    const current = reason === 'ended' ? subgroup(3, 3) : reason === 'group' ? subgroup(2, 4) : media;
    current.push(short, reason === 'gap' ? 1 : 0,
      video ? [{ key: 9, bytes: Uint8Array.of(0xe8) }] : []);
    await setImmediate();
    assert.equal(calls.decoded.length, before);
    assert.deepEqual(calls.errors.map(e => e.code), ['moqTimestamp']);
    assert.equal(calls.closes, 1);
  });
}

test('late media and stale stream resets cannot rewind a live decoder after a catalog refresh', async t => {
  const { calls, profile, catalog, subgroup, videoReady, audioReady } = fixture(t);
  const player = await startMoqPlay({ ...profile, tracks: 'auto' });
  t.after(player.stop);
  await Promise.all([videoReady.promise, audioReady.promise]);
  const push = (stream, timestamp, key = false) => {
    const props = [{ key: 16, varint: timestamp }];
    if (key) props.unshift({ key: 9, bytes: Uint8Array.of(0xe8) });
    stream.push(Uint8Array.of(42), 0, props);
  };
  const oldVideo = subgroup(2, 3);
  const oldAudio = subgroup(3, 3);
  const video = subgroup(2, 4);
  push(video, 90, true);
  const audio = subgroup(3, 4);
  push(audio, 900);
  await setImmediate();
  catalog(['audio', 'video'], 2);
  await setImmediate();
  oldVideo.reset();
  oldAudio.reset();
  push(subgroup(2, 2), 10, true);
  push(subgroup(3, 2), 100);
  const duplicate = subgroup(2, 4);
  push(duplicate, 11, true);
  push(subgroup(3, 4), 110);
  await setImmediate();
  duplicate.reset();
  await setImmediate();
  push(video, 120);
  push(audio, 1200);
  await setImmediate();
  assert.deepEqual(calls.decoded.filter(([name]) => name === 'VideoDecoder').map(([, pts]) => pts), [90, 120]);
  assert.deepEqual(calls.decoded.filter(([name]) => name === 'AudioDecoder').map(([, pts]) => pts), [900, 1200]);
  assert.equal(calls.configured.length, 2);
  assert.deepEqual(calls.errors, []);
});

test('a pending media read uses the LOC Track Property timescale unless the object overrides it', async t => {
  const { calls, profile, subgroup, wireCatalog, entered } = fixture(t, {
    initial: [{ role: 'video', timescale: 90000 }], stall: 2,
  });
  const opening = startMoqPlay(profile);
  const reply = await entered.promise;
  reply.enqueue(encodeFramedControlMessage(MSG_SUBSCRIBE_OK, Uint8Array.of(2, 0, 8, ...encodeVi64(90000))));
  const player = await opening;
  t.after(player.stop);
  const video = subgroup(2, 0);
  video.push(Uint8Array.of(1), 0, [{ key: 9, bytes: Uint8Array.of(0xe8) }, { key: 16, varint: 9000 }]);
  await setImmediate();
  wireCatalog({ generatedAt: 1, deltaUpdate: [
    { op: 'update', tracks: [{ parentName: 'video', timescale: 1000 }] },
  ] }, 0, 1);
  await setImmediate();
  // Catalog metadata cannot replace the timescale from SUBSCRIBE_OK.
  video.push(Uint8Array.of(2), 0, [{ key: 16, varint: 18000 }]);
  video.push(Uint8Array.of(3), 0, [{ key: 8, varint: 10 }, { key: 16, varint: 3 }]);
  video.close();
  await setImmediate();
  assert.deepEqual(calls.decoded.map(([, pts]) => pts), [100000, 200000, 300000]);
  assert.equal(calls.configured.length, 1);
  assert.deepEqual(calls.errors, []);
});

test('each live snapshot replaces the previous declaration and stale snapshots cannot undo it', async t => {
  const { profile, catalog, audioReady, videoReady } = fixture(t);
  const decoded = [];
  const player = await startMoqPlay({ ...profile, tracks: 'auto', onDecoded: kind => decoded.push(kind) });
  t.after(player.stop);
  catalog(['video', 'audio']);
  const audio = await audioReady.promise;
  const video = await videoReady.promise;
  assert.equal(player.stream.getVideoTracks().length, 1);
  catalog(['audio'], 2);
  await setImmediate();
  assert.equal(player.stream.getVideoTracks().length, 0);
  assert.equal(video.state, 'closed');
  catalog(['video', 'audio'], 1);
  await setImmediate();
  assert.equal(player.stream.getVideoTracks().length, 0);
  video.output({ displayWidth: 320, displayHeight: 180, close() {} });
  assert.deepEqual(decoded, []);
  audio.output({ numberOfChannels: 1, numberOfFrames: 960, sampleRate: 48000, copyTo() {}, close() {} });
  assert.deepEqual(decoded, ['audio']);
});

test('an active catalog can add the requested video track after audio was announced first', async t => {
  const { calls, profile, wireCatalog } = fixture(t, { initial: ['audio'] });
  const opening = startMoqPlay({ ...profile, tracks: 'video' });
  await setImmediate();
  assert.equal(calls.closes, 0);
  assert.equal(calls.requests, 2);
  assert.equal(calls.configured.length, 0);
  wireCatalog({ generatedAt: 1, deltaUpdate: [{ op: 'add', tracks: [
    { name: 'video', packaging: 'loc', isLive: true, codec: 'vp8', framerate: 25, bitrate: 500000 },
  ] }] }, 0, 1);
  const player = await opening;
  t.after(player.stop);
  assert.equal(player.stream.getVideoTracks().length, 1);
  assert.deepEqual(calls.configured.map(({ name }) => name), ['VideoDecoder']);
  assert.deepEqual(calls.errors, []);
});

test('publisher emits object-property init, answers an update on the same bidi and drains before PUBLISH_DONE', async t => {
  const { calls, profile, requests, replies, unis } = fixture(t, { publishing: true });
  const handle = await startMoqPublish({ ...publish, onError: profile.onError });
  t.after(handle.stop);
  const key = { type: 'key', timestamp: 100, byteLength: 1, copyTo(dst) { dst.set([5]); } };
  const description = Uint8Array.of(1, 66, 0, 31);
  calls.output(key, { decoderConfig: { codec: 'avc1.42001f', description: description.buffer } });
  await setImmediate();
  const first = async index => {
    const reader = subgroupReader(concatBytes(...unis[index]));
    const header = await reader.readUniHeader();
    return reader.readSubgroupObject(header);
  };
  const catalog = async index => JSON.parse(new TextDecoder().decode((await first(index)).payload));
  const snap = await catalog(1);
  assert.deepEqual(snap.initDataList, [{ id: 'video-config', type: 'object-property', data: '0x0D' }]);
  assert.equal(snap.tracks[0].initRef, 'video-config');
  assert.equal(snap.version, 'draft-02');
  assert.equal(snap.isComplete, undefined);
  const object = await first(2);
  assert.equal(object.properties.get(8n), 1000000n);
  assert.equal(object.properties.get(16n), 100n);
  assert.deepEqual(object.properties.get(13n), description);
  replies.get(2).enqueue(Uint8Array.of(2, 4, 1, 1, 0x32, 1));
  await setImmediate();
  const group = encodeVi64(await publishedGroup(unis[2]));
  assert.deepEqual([...requests.get(2).at(-1)], [7, 3 + group.length, 1, 9, ...group, 0]);
  calls.output({ ...key, timestamp: 200 });
  await Promise.all([handle.stop(), handle.stop()]);
  assert.deepEqual((await first(3)).properties.get(13n), description);
  assert.deepEqual(await catalog(4), { version: 'draft-02', isComplete: true, tracks: [] });
  assert.deepEqual([...requests.get(2).at(-1)], [11, 3, 2, 2, 0]);
  assert.deepEqual([...requests.get(1).at(-1)], [11, 3, 2, 2, 0]);
  assert.equal(calls.closes, 1);
  assert.deepEqual(calls.errors, []);
});

test('missing WebTransport leaves the current publisher and capture untouched', async t => {
  const { calls } = fixture(t, { publishing: true });
  const pub = useBrowserPublishStore.getState;
  t.after(() => pub().stopCurrent());
  const camera = new MediaStream('video');
  const capture = t.mock.fn(async () => camera);
  t.mock.getter(globalThis, 'navigator', () => ({ mediaDevices: { getUserMedia: capture } }));
  const stop = t.mock.fn(async () => {});
  await publishFromBrowser({
    ...publish, protocol: 'whip', stream: 'old', sourceKind: 'camera', label: 'WHIP',
  }, async () => ({ stop }));
  const current = pub();
  const connect = t.mock.fn((mediaStream, onStateChange, signal) =>
    startMoqPublish({ ...publish, mediaStream, onStateChange, signal }));
  const input = { ...publish, protocol: 'moq', sourceKind: 'camera', label: 'MoQ', preflight: moqTransportIssue };
  assert.equal(moqTransportIssue(), undefined);
  globalThis.WebTransport = undefined;
  await assert.rejects(publishFromBrowser(input, connect),
    error => error.code === 'webTransportUnsupported' && MediaFailure.text(error) === messages.webTransportUnsupported);
  assert.equal(pub(), current);
  assert.equal(stop.mock.callCount(), 0);
  assert.equal(calls.tracks, 0);
  assert.equal(capture.mock.callCount(), 1, 'only the original publisher requested a camera');
  assert.equal(connect.mock.callCount(), 0);
  assert.equal(globalThis.fetch.mock.callCount(), 0);
  await pub().finishCurrent();
  assert.equal(stop.mock.callCount(), 1);
  assert.equal(calls.tracks, 1);
});

for (const stage of ['before capture', 'during capture']) {
  test('browser publisher rechecks WebTransport if it disappears ' + stage, async t => {
    const { calls } = fixture(t);
    const capture = t.mock.fn(async () => {
      globalThis.WebTransport = undefined;
      return new MediaStream('video');
    });
    t.mock.getter(globalThis, 'navigator', () => ({ mediaDevices: { getUserMedia: capture } }));
    const opening = publishFromBrowser({
      ...publish, protocol: 'moq', sourceKind: 'camera', label: 'MoQ', preflight: moqTransportIssue,
    }, () => assert.fail('must not start a connection'));
    if (stage === 'before capture') globalThis.WebTransport = undefined;
    await assert.rejects(opening, { code: 'webTransportUnsupported' });
    assert.equal(capture.mock.callCount(), stage === 'before capture' ? 0 : 1);
    assert.equal(calls.tracks, capture.mock.callCount(), 'release any acquired tracks exactly once');
    assert.equal(useBrowserPublishStore.getState().connecting, false);
  });
}

for (const action of ['finish', 'change target', 'cancel setup']) {
  test('browser publisher ownership on ' + action, async t => {
    const { calls, profile, requests, unis, entered } = fixture(t, {
      publishing: true, stall: action === 'cancel setup' ? 1 : undefined,
    });
    let camera = new MediaStream('video');
    let endCamera;
    globalThis.MediaStreamTrackProcessor = class {
      readable = new ReadableStream({ start(controller) { endCamera = () => controller.close(); } });
    };
    camera.getVideoTracks()[0].stop = () => { calls.tracks++; endCamera?.(); };
    t.mock.getter(globalThis, 'navigator', () => ({ mediaDevices: { getUserMedia: async () => camera } }));
    const previous = useStudioStore.getState();
    const pub = useBrowserPublishStore.getState;
    t.after(async () => {
      await pub().stopCurrent();
      useStudioStore.setState(previous);
    });
    const opening = publishFromBrowser({
      ...publish, protocol: 'moq', sourceKind: 'camera', label: 'MoQ', preflight: moqTransportIssue,
    }, (mediaStream, onStateChange, signal) => startMoqPublish({
      ...publish, mediaStream, onStateChange, signal, onError: profile.onError,
    }));
    const pending = pub();
    assert.equal(pending.protocol, 'moq');
    assert.equal(pending.connecting, true);
    if (action === 'cancel setup') {
      await entered.promise;
      await pending.finishCurrent();
      assert.equal(await opening, false);
      assert.equal(requests.size, 1);
    } else {
      assert.equal(await opening, true);
      assert.equal(pub().active, true);
      calls.output({ type: 'key', timestamp: 10, byteLength: 1, copyTo(bytes) { bytes[0] = 5; } },
        { decoderConfig: { codec: 'avc1.42001f', description: Uint8Array.of(1, 66, 0, 31).buffer } });
      await setImmediate();
      assert.equal(unis.length, 3);
      if (action === 'finish') {
        assert.equal(pub().attemptId, pending.attemptId);
        const draining = pending.finishCurrent();
        assert.equal(calls.tracks, 1, 'stop capture synchronously');
        assert.equal(calls.closes, 0, 'retain the connection for the final records');
        assert.equal(pub().protocol, null);

        // Explicit finish frees the target while the old MoQ session drains.
        const stop = t.mock.fn(async () => {});
        const release = t.mock.fn();
        camera = new MediaStream('video');
        camera.getVideoTracks()[0].stop = release;
        assert.equal(await publishFromBrowser({
          ...publish, protocol: 'whip', sourceKind: 'camera', label: 'WHIP',
        }, async () => ({ stop })), true);
        const replacement = pub();
        await pending.finishCurrent();
        await draining;
        assert.equal(pub(), replacement);
        assert.equal(stop.mock.callCount(), 0);
        assert.equal(release.mock.callCount(), 0);
        await replacement.finishCurrent();
        assert.equal(stop.mock.callCount(), 1);
        assert.equal(release.mock.callCount(), 1);
        const terminal = subgroupReader(concatBytes(...unis[3]));
        const object = await terminal.readSubgroupObject(await terminal.readUniHeader());
        assert.deepEqual(JSON.parse(new TextDecoder().decode(object.payload)),
          { version: 'draft-02', isComplete: true, tracks: [] });
        assert.deepEqual([...requests.get(2).at(-1)], [11, 3, 2, 1, 0]);
        assert.deepEqual([...requests.get(1).at(-1)], [11, 3, 2, 2, 0]);
      } else {
        useStudioStore.setState({ generation: previous.generation + 1 });
        assert.equal(calls.closes, 1, 'changing target immediately closes the old connection');
        await setImmediate();
        assert.equal(unis.length, 3, 'no more writes to the former target');
      }
    }
    if (action !== 'finish') for (const writes of requests.values()) assert.equal(writes.length, 1);
    assert.equal(pub().active, false);
    assert.equal(pub().connecting, false);
    assert.equal(pub().attemptId, null);
    assert.equal(pub().protocol, null);
    assert.equal(calls.closes, 1);
    assert.equal(calls.tracks, 1);
    assert.deepEqual(calls.errors, []);
  });
}

test('PUBLISH_DONE waits for the announced fill and subgroup even after the final catalog', async t => {
  const { calls, profile, replies, group, fill, videoReady } = fixture(t, { limits: { 2: [5, 0] } });
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const decoder = await videoReady.promise;
  replies.get(2).enqueue(Uint8Array.of(11, 3, 2, 2, 0));
  group(1, 1, 0, encodeUtf8('{"version":"draft-02","isComplete":true,"tracks":[]}'));
  replies.get(1).enqueue(Uint8Array.of(11, 3, 2, 2, 0));
  group(2, 5, 1, [88], [16, 2]);
  await setImmediate();
  assert.equal(calls.closes, 0);
  fill(2, 5, [{ payload: [87], props: [16, 1] }]);
  await setImmediate();
  assert.deepEqual(decoder.decoded.map(c => c.timestamp), [1, 2]);
  assert.equal(calls.closes, 1);
  assert.equal(calls.errors[0].code, 'moqClosed');
});

test('a missing terminal stream cannot hold playback forever, nor stop a different track', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { calls, profile, replies, group, videoReady } = fixture(t);
  const handle = await startMoqPlay({ ...profile, tracks: 'auto' });
  t.after(handle.stop);
  replies.get(3).enqueue(Uint8Array.of(11, 3, 2, 1, 0));
  await setImmediate();
  t.mock.timers.tick(3100);
  assert.equal(calls.closes, 0);
  group(2, 6, 0, [1], [16, 9]);
  await setImmediate();
  assert.equal((await videoReady.promise).decoded[0].timestamp, 9);
  assert.deepEqual(calls.errors, []);
});

test('a peer reset on the control stream closes the session with CLOSED_CONTROL_STREAM', async t => {
  const { calls, profile, control } = fixture(t);
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const cause = Object.assign(new Error('reset'), { name: 'WebTransportError', source: 'stream' });
  control().error(cause);
  await setImmediate();
  assert.equal(calls.closeCode, Close.closedControlStream);
  assert.equal(calls.errors[0].cause.cause, cause);
});

test('audio-only SUBSCRIBE refusal fails setup and releases its synthetic audio stream', async t => {
  const { calls, profile } = fixture(t, { reject: 2 });
  await assert.rejects(startMoqPlay({ ...profile, tracks: 'audio' }), error => {
    assert.equal(MediaFailure.text(error), `SUBSCRIBE 'audio' ${messages.trackRefused} (code=16)`);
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
      reply.enqueue(encodeFramedControlMessage(publishing ? MSG_REQUEST_OK : MSG_SUBSCRIBE_OK, publishing ? Uint8Array.of(0) : Uint8Array.of(1, 0)));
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
  assert.equal(calls.encoders, 2, 'trial and publishing encoders');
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
  const player = await startMoqPlay(profile);
  t.after(player.stop);
  const cause = new DOMException('PRIVATE codec rejected', 'NotSupportedError');
  t.mock.method(globalThis.VideoDecoder.prototype, 'configure', ({ codec }) => {
    assert.equal(codec, 'PRIVATE codec');
    throw cause;
  });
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

for (const codec of ['mp3', 'mp4a.6B', 'mp4a.69', 'ac-3', 'AC3', 'ec-3', 'EAC3']) {
  test(`MoQ rejects selected ${codec} from the catalog before configuring a decoder`, async t => {
    const { calls, profile, catalog } = fixture(t, { initial: ['video'] });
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
    const { calls, profile, audioReady } = fixture(t, { reject, initial: reject ? ['video', 'audio'] : ['audio'] });
    const decoded = [];
    const player = await startMoqPlay({ ...profile, tracks: reject ? 'auto' : undefined,
      onDecoded: kind => decoded.push(kind) });
    t.after(player.stop);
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
  ['video', 2, 16, /video.*code=16/],
  ['auto', 2, 1, /video.*code=1/],
  ['auto', [2, 3], 16, /audio.*code=16/],
]) {
  test(`${tracks} refuses missing or denied required tracks (${reject}, code=${refusalCode})`, async t => {
    const { calls, profile } = fixture(t, { reject, refusalCode });
    await assert.rejects(startMoqPlay({ ...profile, tracks }), message);
    assert.equal(calls.requests, Array.isArray(reject) ? 4 : 3);
    assert.equal(calls.closes, 1);
  });
}

test('ordered deltas and stale groups cannot demote a declared video track', async t => {
  const { profile, group, catalog, audioReady, videoReady } = fixture(t);
  const decoded = [];
  const player = await startMoqPlay({ ...profile, tracks: 'auto', onDecoded: kind => decoded.push(kind) });
  t.after(player.stop);
  group(1, 0, 1, encodeUtf8(JSON.stringify({
    generatedAt: 100, deltaUpdate: [{ op: 'update', tracks: [{ parentName: 'audio', bitrate: 42000 }] }],
  })));
  const audio = await audioReady.promise;
  const samples = { numberOfChannels: 1, numberOfFrames: 960, sampleRate: 48000, copyTo() {}, close() {} };
  audio.output(samples);
  assert.deepEqual(decoded, []);
  catalog(['video', 'audio'], 2);
  const video = await videoReady.promise;
  catalog(['audio'], 1);
  await setImmediate();
  audio.output(samples);
  assert.deepEqual(decoded, []);
  video.output({ displayWidth: 320, displayHeight: 180, close() {} });
  assert.deepEqual(decoded, ['video']);
});

test('an early audio-only catalog cannot turn a pending video authorization failure into playback', async t => {
  const { calls, profile, catalog, entered } = fixture(t, { stall: 2 });
  const decoded = [];
  const opening = startMoqPlay({ ...profile, tracks: 'auto', onDecoded: kind => decoded.push(kind) });
  const reply = await entered.promise;
  catalog(['audio']);
  await setImmediate();
  assert.deepEqual(decoded, []);
  reply.enqueue(encodeFramedControlMessage(MSG_REQUEST_ERROR, Uint8Array.of(1, 0, 0)));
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
  assert.equal(calls.encoders, 2, 'trial and publishing encoders');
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

test('a duplicate alias cannot install a different track', async t => {
  const { calls, profile } = fixture(t, { duplicate: 2 });
  await assert.rejects(startMoqPlay(profile), e => e.cause?.code === Close.duplicateAlias);
  assert.equal(calls.closeCode, Close.duplicateAlias);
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

test('the MoQ default video probe requires an actual AVC key frame and releases its encoder', async t => {
  const originals = { VideoEncoder: globalThis.VideoEncoder, VideoFrame: globalThis.VideoFrame };
  t.after(() => {
    for (const [key, value] of Object.entries(originals)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  });
  let closed = 0;
  let frames = 0;
  const settings = { width: 640, height: 360, fps: 15, maxBitrateKbps: 4000 };
  let mode;
  let pending = Promise.withResolvers();
  const entered = Promise.withResolvers();
  globalThis.VideoFrame = class {
    constructor(bytes, config) {
      assert.equal(config.codedWidth, 640);
      assert.equal(config.codedHeight, 360);
      assert.equal(bytes.length, 640 * 360 * 3 / 2);
    }
    close() { frames++; }
  };
  globalThis.VideoEncoder = class {
    static async isConfigSupported(config) { return { supported: true, config }; }
    constructor({ output }) { this.output = output; }
    configure(config) {
      assert.equal(config.codec, 'avc1.42001f');
      assert.equal(config.bitrate, 4_000_000);
      assert.equal(config.hardwareAcceleration, 'prefer-hardware');
    }
    encode(frame, { keyFrame }) {
      assert.ok(keyFrame);
      if (mode === 'key') this.output({ type: 'key', byteLength: 40 });
    }
    async flush() {
      if (mode === 'error') throw new DOMException('No codec', 'EncodingError');
      if (mode === 'pending' || mode === 'timeout') {
        entered.resolve();
        await pending.promise;
      }
    }
    close() {
      this.state = 'closed';
      closed++;
      if (mode === 'pending' || mode === 'timeout') pending.reject(new DOMException('Closed', 'AbortError'));
    }
  };
  for (mode of ['error', 'empty', 'key']) {
    const { video } = await probeSupportedMoqCodecs(settings);
    assert.equal(video.h264, mode === 'key');
    assert.equal(video.vp8, true);
  }
  mode = 'pending';
  const abort = new AbortController();
  const detection = probeSupportedMoqCodecs(settings, abort.signal);
  await entered.promise;
  abort.abort();
  await detection;
  assert.equal(frames, 4);
  assert.equal(closed, 4);

  // A slow start should not disable a codec the browser says it supports.
  mode = 'timeout';
  pending = Promise.withResolvers();
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const cold = probeSupportedMoqCodecs(settings);
  await setImmediate();
  t.mock.timers.tick(3000);
  assert.equal((await cold).video.h264, true);
  assert.equal(frames, 5);
  assert.equal(closed, 5);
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

test('AVC trial and launch use the exact requested bitrate and reject failing key frames before discovery', async t => {
  const { calls } = fixture(t, { publishing: true });
  const configurations = [];
  const cause = new DOMException('encoder rate limit', 'EncodingError');
  globalThis.VideoEncoder = class extends VideoEncoder {
    configure(config) { this.config = config; configurations.push(config); }
    encode(frame, options) {
      if (this.config.bitrate === 6_000_000) throw cause;
      super.encode(frame, options);
    }
  };
  const low = { ...publish, maxBitrateKbps: 1500 };
  const high = { ...publish, maxBitrateKbps: 6000 };
  assert.equal((await probeSupportedMoqCodecs(low)).video.h264, true);
  assert.equal((await probeSupportedMoqCodecs(high)).video.h264, false);
  await assert.rejects(startMoqPublish(high),
    error => error.code === 'moqVideoEncode' && error.cause === cause);
  assert.equal(fetch.mock.callCount(), 0);
  assert.equal(calls.requests, 0);
  assert.equal(calls.encoders, 3);
  const handle = await startMoqPublish(low);
  t.after(handle.stop);
  const [selected, unsupported, retry, trial, live] = configurations;
  assert.equal(selected.bitrate, 1_500_000);
  assert.equal(unsupported.bitrate, 6_000_000);
  assert.deepEqual(retry, unsupported);
  assert.deepEqual(trial, selected);
  assert.equal(live, trial);
});

function audioPublisher(t) {
  const { calls, profile, install, unis, requests } = fixture(t, { publishing: true });
  const track = Object.assign(new EventTarget(), {
    getSettings: () => ({ sampleRate: 48_000, channelCount: 2 }),
    stop: t.mock.fn(),
  });
  const options = { ...publish, audioCodec: 'opus', onError: profile.onError,
    mediaStream: { ...publish.mediaStream, getAudioTracks: () => [track] } };
  let input;
  const cancel = t.mock.fn();
  const readable = new ReadableStream({ start(c) { input = c; }, cancel });
  globalThis.MediaStreamTrackProcessor = class {
    constructor(init) { this.readable = init.track === track ? readable : new ReadableStream(); }
  };
  install('AudioEncoder', class {
    static async isConfigSupported() { return { supported: true }; }
    constructor({ output }) { this.output = calls.audioOutput = output; }
    configure() {}
    encode({ timestamp }) { this.output({ timestamp, byteLength: 1, copyTo(dst) { dst[0] = 6; } }); }
    close() { calls.audioCloses++; }
  });
  return { options, calls, track, input, cancel, readable, unis, requests };
}

test('audio groups follow the video group origin but only count streams actually opened', async t => {
  const { options, calls, input, unis, requests } = audioPublisher(t);
  const handle = await startMoqPublish({ ...options, videoCodec: 'vp8' });
  t.after(handle.stop);
  const sample = timestamp => input.enqueue({
    timestamp, duration: 20_000, sampleRate: 48_000, numberOfChannels: 2, close() {},
  });
  sample(0);
  await setImmediate();
  for (const timestamp of [100, 200, 300]) {
    calls.output({ type: 'key', timestamp, byteLength: 1, copyTo(dst) { dst[0] = 5; } });
  }
  await setImmediate();
  sample(20_000);
  await setImmediate();
  await handle.stop();
  const [audio, first, second, third, nextAudio] = await Promise.all(unis.slice(2, 7).map(publishedGroup));
  assert.ok(first > 0n);
  assert.deepEqual([audio, second, third, nextAudio], [first, first + 1n, first + 2n, first + 2n]);
  assert.deepEqual([...requests.get(2).at(-1)], [11, 3, 2, 3, 0]);
  assert.deepEqual([...requests.get(3).at(-1)], [11, 3, 2, 2, 0]);
});

test('native audio EOF during capability checks prevents even endpoint discovery', async t => {
  const { options, calls, track, input, readable } = audioPublisher(t);
  const checking = Promise.withResolvers();
  const resume = Promise.withResolvers();
  globalThis.VideoEncoder.isConfigSupported = config => {
    checking.resolve();
    return resume.promise.then(() => ({ supported: true, config }));
  };
  const opening = startMoqPublish(options);
  await checking.promise;
  input.close();
  await assert.rejects(opening, { code: 'moqAudioCapture' });
  resume.resolve();
  await setImmediate();
  assert.equal(readable.locked, false);
  assert.equal(fetch.mock.callCount(), 0);
  assert.equal(calls.requests, 0);
  assert.equal(track.stop.mock.callCount(), 0);
});

test('a stalled AVC trial times out before discovery and releases the prepared audio reader', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { options, calls, track, cancel, readable } = audioPublisher(t);
  const entered = Promise.withResolvers();
  const pending = Promise.withResolvers();
  globalThis.VideoEncoder = class extends VideoEncoder {
    flush() { entered.resolve(); return pending.promise; }
    close() { super.close(); pending.reject(new DOMException('closed', 'AbortError')); }
  };
  const opening = startMoqPublish(options);
  await entered.promise;
  t.mock.timers.tick(3000);
  assert.equal(calls.encoders, 0, 'launch does not accept an inconclusive picker probe');
  assert.ok(readable.locked);
  t.mock.timers.tick(9001);
  await assert.rejects(opening, { code: 'moqSetupTimeout' });
  assert.equal(calls.encoders, 1);
  assert.equal(readable.locked, false);
  assert.equal(cancel.mock.callCount(), 1);
  assert.equal(fetch.mock.callCount(), 0);
  assert.equal(track.stop.mock.callCount(), 0);
});

for (const finish of ['EOF', 'stop', 'abort']) {
  test('native audio reader lifetime on ' + finish, async t => {
    const { options, calls, track, input, cancel, readable } = audioPublisher(t);
    const controller = new AbortController();
    const handle = await startMoqPublish({ ...options, signal: controller.signal });
    t.after(handle.stop);
    assert.equal(calls.requests, 4, 'setup and three track announcements');
    assert.ok(readable.locked);
    if (finish === 'EOF') input.close();
    if (finish === 'stop') {
      const draining = handle.stop();
      assert.equal(readable.locked, false);
      // The source owner can release the track while final writes drain.
      track.dispatchEvent(new Event('ended'));
      await draining;
    }
    if (finish === 'abort') controller.abort();
    await setImmediate();
    assert.deepEqual(calls.errors.map(error => error.code), finish === 'EOF' ? ['moqAudioCapture'] : []);
    assert.equal(readable.locked, false);
    assert.equal(cancel.mock.callCount(), finish === 'EOF' ? 0 : 1);
    assert.equal(track.stop.mock.callCount(), 0);
    assert.equal(calls.audioCloses, 1);
    assert.equal(calls.closes, 1);
  });
}
