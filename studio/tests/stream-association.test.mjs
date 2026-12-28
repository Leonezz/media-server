import assert from 'node:assert/strict';
import test from 'node:test';
import {
  belongsToPublication,
  currentStream,
  downstreamNodes,
  eventOwner,
  parentStreamFor,
  subscriberFor,
  subscriptionCounts,
} from '../src/domains/association.ts';

import { ringSeriesStore } from '../src/core/ring-series.ts';
import { domainFor, projectNode, summarizeSessions } from '../src/domains/telemetry.ts';
import { buildMilestoneSteps, mergeEntityEvents } from '../src/components/shared/milestones/builders.ts';
import {
  buildTimelineBundle, summarizeEventTag, timelineSessions,
} from '../src/components/stream/timeline/timeline-series.ts';
import {
  summarizePlaySession, summarizePublisher, summarizeWindow,
} from '../src/components/stream/topology/summarizers.ts';
import {
  DEFAULT_RATCHET_DIMS, updateTopologyLayout,
} from '../src/components/stream/topology/types.ts';

test('topology retains measured node sizes across metric refreshes while columns only grow', () => {
  const nodes = ['hub', 'sub', 'sub'].map((columnRole, i) => ({ id: String(i), data: { columnRole } }));
  const initial = { dims: DEFAULT_RATCHET_DIMS, measured: new Map() };
  const first = updateTopologyLayout(initial, nodes, new Map([
    ['0', { width: 410, height: 180 }],
    ['1', { width: 384, height: 175 }],
    ['2', { width: 340, height: 184 }],
  ]));
  assert.deepEqual(first.dims, {
    ...DEFAULT_RATCHET_DIMS, hubW: 410, subW: 384, subH: 184,
  });
  const next = updateTopologyLayout(first, nodes.slice(0, 2), new Map([
    ['1', { width: 358, height: 173 }],
    ['2', { width: 640, height: 480 }], // Subscriber removed before the resize batch ran.
  ]));
  assert.equal(next.dims, first.dims);
  assert.deepEqual([...next.measured], [
    ['0', { width: 410, height: 180 }],
    ['1', { width: 358, height: 173 }],
  ]);
  assert.equal(first.measured.size, 3);
});

const key = 'live/camera';
function report(kind, id, snapshot, closed = false, runtime = 'r') {
  return {
    meta: { kind, created_unix_ms: 1000, key: id, instance_id: runtime + '.' + id, labels: { stream: key } },
    snapshot, recent_events: [],
    lifecycle: closed ? { state: 'closed', closed_unix_ms: 9 } : { state: 'active' },
  };
}
function stream(publication, closed = false) {
  const hub = report('stream', key, {
    publication_id: publication,
    topology: {
      publisher: { session_id: 'pub-' + publication },
      subscribers: [
        { session_id: 'window-' + publication, subscribe_id: 'pkg-' + publication, protocol: 'cmaf_packager' },
        { session_id: 'pull-' + publication, subscribe_id: 'sub-' + publication, protocol: 'httpfmp4' },
      ],
    },
  }, closed);
  hub.meta.instance_id = 'r.stream-' + publication;
  return hub;
}

test('a stream name and matching session label never attach an old pull to a new publication', () => {
  const old = stream('old', true);
  const live = stream('new');
  const pull = report('httpfmp4_session', 'pull-old', {
    stream_id: key, publication_id: 'old', subscribe_id: 'sub-old',
  }, true);
  assert.equal(currentStream([old, live], key), live);
  assert.equal(parentStreamFor(pull, [live, old]), old);
  assert.equal(parentStreamFor(pull, [live]), null);
  assert.equal(belongsToPublication(pull, live), false);
  assert.equal(subscriberFor(pull, live), null);
  assert.equal(subscriberFor(pull, old)?.subscribe_id, 'sub-old');
  // The center has already detached the subscriber, but the archive still has its publication.
  old.snapshot.topology.subscribers = [];
  assert.equal(parentStreamFor(pull, [live, old]), old);
  assert.equal(subscriberFor(pull, old), null);
});

test('an explicit publication or runtime mismatch wins over a matching endpoint', () => {
  const live = stream('new');
  for (const node of [
    report('cmaf_ingest_session', 'pub-new', { publication_id: 'old' }),
    report('httpfmp4_session', 'pull-new', { publication_id: 'new' }, false, 'prior'),
    report('httpfmp4_session', 'pull-new', { publication_id: 'new', stream_id: 'other/name' }),
    report('cmaf_packager_session', 'window-new', { publication_id: 'old' }),
    report('webrtc_session', 'orphan', { stream_id: key }, true),
  ]) {
    assert.equal(parentStreamFor(node, [live]), null);
  }
});

test('legacy sessions bind by exact endpoint or archived join, never a stale subscription ID', () => {
  const live = stream('new');
  const pub = report('webrtc_session', 'pub-new', { stream_id: key });
  assert.equal(parentStreamFor(pub, [live]), live);
  const rtmp = report('rtmp_session', 'rtmp:1', {
    mode: { mode: 'play', stream_id: key, subscribe_id: 'rtmp-1' },
  });
  live.snapshot.topology.subscribers.push({ subscribe_id: 'rtmp-1', protocol: 'rtmp' });
  assert.equal(subscriberFor(rtmp, live)?.subscribe_id, 'rtmp-1');
  const mismatch = report('httpfmp4_session', 'pull-new', { subscribe_id: 'stale' });
  assert.equal(subscriberFor(mismatch, live), null);
  live.snapshot.topology.subscribers.pop();
  live.recent_events.push({
    instance_id: live.meta.instance_id, runtime_id: 'r', kind: 'stream.subscriber_joined',
    fields: { session_id: 'rtmp:1', subscribe_id: 'rtmp-1' },
  });
  assert.equal(belongsToPublication(rtmp, live), true);
});

test('a shared CMAF window is one resource regardless of the number of HLS and DASH requests', () => {
  const hub = stream('new');
  assert.deepEqual(subscriptionCounts(hub.snapshot.topology.subscribers), { players: 1, windows: 1 });
  const child = report('cmaf_packager_session', 'window-new', {
    publication_id: 'new', instance_id: 'window-new', subscribe_id: 'pkg-new',
  });
  const events = eventOwner(hub, [child]);
  const base = {
    stream: key, runtime_id: 'r', node: 'window-new', kind: 'cmaf_packager.init_ready',
    fields: { instance_id: 'window-new' },
  };
  assert.equal(events({ ...base, instance_id: child.meta.instance_id }), child);
  assert.equal(events({ ...base, instance_id: 'r.window-old' }), undefined);
  assert.equal(events({ ...base, instance_id: 'window-new' }), undefined);
  assert.equal(events({ ...base, instance_id: hub.meta.instance_id, kind: 'stream.published' }), hub);
  assert.equal(events({ ...base, instance_id: 'r.stream-old' }), undefined);
  assert.equal(events({ ...base, runtime_id: 'old', instance_id: child.meta.instance_id }), undefined);
  assert.equal(events(base), undefined);
});

function windowReport() {
  const noBodies = {
    requests: 0, request_errors: 0, active_bodies: 0, body_bytes: 0, body_kbps: 0,
    completed: 0, failed: 0, timed_out: 0, dropped: 0,
  };
  return report('cmaf_packager_session', 'window-new', {
    publication_id: 'new', instance_id: 'window-new', subscribe_id: 'pkg-new',
    has_video: true, has_audio: false, init_ready: true,
    tracks: 'video', layer: 'mid', selected_layer: 'mid',
    first_msn: 0, current_msn: 3, latest_msn: 2, latest_part: { msn: 3, part_index: 0 },
    segments_produced: 3, parts_produced: 7, bytes_produced: 98765,
    delivery: {
      hls: { ...noBodies, requests: 8, completed: 5, body_kbps: 80, failed: 1, timed_out: 2 },
      dash: { ...noBodies, requests: 4, completed: 3, body_kbps: 15, dropped: 1 },
    },
  });
}

test('ISO BMFF and MPEG-TS windows expose only their own delivery protocol', () => {
  for (const [format, label, protocol, other, kbps] of [
    ['dash-isoff', 'DASH ISO BMFF', 'dash', 'hls', 15],
    ['mpegts', 'MPEG-TS', 'hls', 'dash', 80],
  ]) {
    const node = windowReport();
    node.snapshot.segment_format = format;
    const card = summarizeWindow(node);
    assert.equal(card.badge, label + ' 打包窗口');
    assert.equal(card.cells.length, 3);
    assert.match(card.cells[2].value, new RegExp(kbps + ' kbps'));
    assert.doesNotMatch(card.footerLeft, new RegExp(other, 'i'));
    const projection = projectNode(node);
    assert.equal(projection.outKbps, kbps);
    assert.equal(projection.metrics[other + '_kbps'], undefined);
    const stages = buildMilestoneSteps({ report: node, mergedEvents: [], parentStream: stream('new') });
    assert.equal(stages.some(step => step.id === other), false);
    assert.ok(stages.some(step => step.id === protocol));
    if (format === 'dash-isoff') {
      assert.match(stages.find(step => step.id === 'segments').detail, /7 个媒体片段/);
      assert.equal(projection.metrics.delivery_errors, 0);
      assert.equal(card.status, 'ok');
    }
  }
});

test('the topology keeps detached windows visible, linked windows unique and publishers off the subscriber side', () => {
  const hub = stream('new');
  const window = windowReport();
  const pub = report('cmaf_ingest_session', 'pub-new', { publication_id: 'new' }, true);
  const linked = downstreamNodes(hub, [window, pub]);
  assert.equal(linked.linked.get('pkg-new'), window);
  assert.deepEqual(linked.archived, []);
  assert.deepEqual(linked.detachedWindows, []);
  hub.snapshot.topology.subscribers = [];
  window.snapshot.ended = true;
  const detached = downstreamNodes(hub, [window]);
  assert.deepEqual(detached.detachedWindows, [window]);
  const card = summarizeWindow(window);
  assert.equal(card.status, 'closed');
  assert.match(card.subtitle, /已结束/);
  assert.match(card.cells[2].value, /8 · 80 kbps/);
  assert.match(card.cells[3].value, /4 · 15 kbps/);
  assert.match(card.footerLeft, /HLS 3 . DASH 0/);
});

test('a selected protocol timeline uses only its own instance and does not require visibility of the stream', () => {
  const hub = stream('new');
  const window = windowReport();
  const pub = report('cmaf_ingest_session', 'pub-new', { publication_id: 'new' });
  const player = report('httpfmp4_session', 'pull-new', { has_video: false, tx_bitrate_kbps: 100 });
  const sessions = [pub, window, player];
  assert.equal(timelineSessions(sessions, null, 'pub-new').session, player);
  assert.equal(timelineSessions(sessions, 'cmaf_packager_session:window-new').session, window);
  const ringKey = 'cmaf_packager_session:window-new';
  ringSeriesStore.clear();
  ringSeriesStore.bindInstance(ringKey, window.meta.instance_id);
  ringSeriesStore.record(ringKey, 10, projectNode(window).metrics);
  const opts = { stream: null, session: window, lens: 'protocol', windowSec: 60 };
  const timeline = buildTimelineBundle(opts);
  assert.deepEqual(timeline.ts, [10]);
  const values = Object.fromEntries(timeline.specs.map((s) => [s.key, s.values[0]]));
  assert.equal(values.window_msn, 0);
  assert.equal(values.segments, 3);
  assert.equal(values.hls_kbps, 80);
  assert.equal(values.dash_kbps, 15);
  assert.equal(values.delivery_errors, 3);
  ringSeriesStore.bindInstance(ringKey, 'r.another-window');
  ringSeriesStore.record(ringKey, 11, projectNode(window).metrics);
  assert.deepEqual(buildTimelineBundle(opts).ts, []);

  ringSeriesStore.bindInstance('stream:' + key, hub.meta.instance_id);
  ringSeriesStore.record('stream:' + key, 11, { video_bitrate_kbps: 200 });
  const old = stream('old', true);
  assert.deepEqual(buildTimelineBundle({ stream: old, lens: 'overview', windowSec: 60 }).ts, []);
  const whip = report('webrtc_session', 'pub-new', {});
  ringSeriesStore.bindInstance('local_whip:' + key, 'pub-old');
  ringSeriesStore.record('local_whip:' + key, 11, { target_kbps: 314 });
  const overview = buildTimelineBundle({ stream: hub, whip, lens: 'overview', windowSec: 60 });
  assert.deepEqual(overview.specs.find((s) => s.key === 'local_target').values, [null]);
  ringSeriesStore.bindInstance('local_whip:' + key, 'pub-new');
  ringSeriesStore.record('local_whip:' + key, 11, { target_kbps: 628 });
  const rebound = buildTimelineBundle({ stream: hub, whip, lens: 'overview', windowSec: 60 });
  assert.deepEqual(rebound.specs.find((s) => s.key === 'local_target').values, [628]);
  ringSeriesStore.clear();
});

test('window milestones use measured event times and keep delivery failure separate from packaging failure', () => {
  const window = windowReport();
  const hub = stream('new');
  const ev = {
    stream: key, runtime_id: 'r', instance_id: window.meta.instance_id,
    fields: { instance_id: 'window-new', latest_msn: 0 }, kind: 'cmaf_packager.init_ready',
    timestamp_unix_ms: 1010, seq: '3',
  };
  const older = { ...ev, instance_id: 'r.window-old', seq: '2', timestamp_unix_ms: 1001 };
  const segment = { ...ev, kind: 'cmaf_packager.segment_produced', timestamp_unix_ms: 1040, seq: '4' };
  const events = mergeEntityEvents(window, [older, ev, segment, ev], hub);
  assert.deepEqual(events, [ev, segment]);
  assert.match(summarizeEventTag(segment).text, /分片 0/);
  const milestones = () => buildMilestoneSteps({ report: window, mergedEvents: events, parentStream: hub });
  const step = (id) => milestones().find((s) => s.id === id);
  assert.equal(step('init').relMs, 10);
  assert.equal(step('segments').atUnixMs, 1040);
  assert.equal(step('window').atUnixMs, undefined);
  assert.equal(step('hls').status, 'error');
  assert.equal(step('dash').status, 'done');
  assert.equal(step('failed'), undefined);
  window.snapshot.failed = true;
  window.snapshot.failure_reason = 'initialization_timeout';
  assert.equal(step('failed').status, 'error');
  assert.equal(step('failed').detail, 'initialization_timeout');
});

test('video milestones use the observed configuration without assuming AVC parameter sets or levels', () => {
  const hub = stream('new');
  hub.snapshot.topology.publisher.protocol = 'rtsp';
  const event = { kind: 'stream.video_config_updated', timestamp_unix_ms: 1020 };
  const configStep = () => buildMilestoneSteps({ report: hub, mergedEvents: [event] }).find(s => s.id === 'v-cfg');
  assert.equal(configStep().status, 'active');
  hub.snapshot.video_config = { codec: 'VVC', width: 640, height: 480, level_idc: 35, pps_present: true, bit_depth_luma: 10 };
  assert.equal(configStep().detail, 'VVC · 640×480 · level_idc=35 · 10-bit · SPS ✓ · PPS ✓');
  hub.snapshot.video_config = { codec: 'AV2', width: 0, height: 0, level_idc: 0, bit_depth_luma: 8 };
  const step = configStep();
  assert.equal(step.status, 'done');
  assert.equal(step.relMs, 20);
  assert.doesNotMatch(step.title, /SPS|PPS/);
  assert.equal(step.detail, 'AV2 · 分辨率待定 · seq_level_idx=0 · 8-bit · 序列头 ✓');
});

test('audio milestones keep measured frame sizes, layouts and profile details without assuming AAC headers', () => {
  const hub = stream('new');
  hub.snapshot.topology.publisher.protocol = 'rtmp';
  const event = { kind: 'stream.audio_config_updated', timestamp_unix_ms: 1020 };
  const configStep = () => buildMilestoneSteps({ report: hub, mergedEvents: [event] }).find(s => s.id === 'a-cfg');
  assert.equal(configStep().status, 'pending');
  for (const [codec, profile, sample_rate, channels, channel_layout, samples_per_frame, ms] of [
    ['MP3', 'MPEG-2 Layer III', 22050, 1, 'mono', 576, '26.12'],
    ['AC3', 'acmod=7 lfeon=1 bsid=8 320 kbps', 48000, 6, '5.1(side)', 1536, '32.00'],
    ['EAC3', 'bsid=16 192 kbps', 48000, 2, 'stereo', 1536, '32.00'],
  ]) {
    hub.snapshot.audio_config = { codec, profile, sample_rate, channels, channel_layout, samples_per_frame };
    const step = configStep();
    assert.equal(step.status, 'done');
    assert.equal(step.relMs, 20);
    assert.doesNotMatch(step.title, /AudioSpecificConfig|Opus/);
    for (const value of [({ AC3: 'AC-3', EAC3: 'E-AC-3' })[codec] ?? codec, profile, sample_rate, channels + 'ch',
      channel_layout, samples_per_frame, ms + ' ms']) assert.ok(step.detail.includes(value), step.detail);
  }
  hub.snapshot.audio_config = { codec: 'AAC', profile: 'LC', sample_rate: 44100, channels: 2 };
  assert.match(configStep().detail, /AAC.*LC.*44100.*2ch/);
  assert.doesNotMatch(configStep().detail, /undefined|NaN|采样点|ms/);
});

test('audio-only RTSP does not report MPA clock ticks or AC-3 packets as video progress', () => {
  for (const [codec, pt] of [['MPA', 14], ['AC3', 97]]) {
    const node = report('rtsp_session', 'audio', {
      state: 'recording', methods: { announce: 1, setup: 1, record: 1, describe: 0, play: 0 },
      tracks: [{ media_type: 'audio', codec, payload_type: pt, transport: { transport: 'udp' },
        media: { direction: 'record', rtp: { packets_rx: 12 } } }],
    });
    const steps = buildMilestoneSteps({ report: node, mergedEvents: [] });
    assert.equal(steps.find(s => s.id === 'first-v').status, 'pending');
    const audio = steps.find(s => s.id === 'first-a');
    assert.equal(audio.status, 'done');
    assert.match(audio.detail, new RegExp(codec + ' PT=' + pt));
  }
});

test('FLV audio with in-band configuration never waits for a separate sequence header', () => {
  for (const audio_codec of ['MP3', 'AC3', 'ac-3', 'EAC3', 'ec-3']) {
    const node = report('httpflv_session', 'pull', {
      audio_codec, has_audio: true, has_video: false, audio_sh_sent: false, video_sh_sent: false,
      audio_tags: 2, video_tags: 0, script_tags: 0, enhanced_flv: audio_codec !== 'MP3',
    });
    const header = () => buildMilestoneSteps({ report: node, mergedEvents: [] }).find(s => s.id === 'seq-hdr');
    assert.equal(header().status, 'done');
    assert.match(header().detail, /帧内/);
    assert.doesNotMatch(header().detail, /待发|已发/);
    node.snapshot.audio_sh_sent = true; // Sequence header from a previous AAC configuration.
    assert.match(header().detail, /帧内/);
    assert.doesNotMatch(header().detail, /已发/);
    node.snapshot.audio_sh_sent = false;
    const card = summarizePlaySession(stream('new').snapshot.topology.subscribers[1], node, 'httpflv');
    assert.doesNotMatch(card.subtitle, /A✗/);
    node.snapshot.has_video = true;
    assert.equal(header().status, 'active');
    node.snapshot.video_sh_sent = true;
    assert.equal(header().status, 'done');
    node.snapshot.audio_codec = 'AAC';
    assert.match(header().detail, /待发/);
    assert.equal(header().status, 'active');
  }
});

test('audio-only fMP4 with no measured latency never claims a zero-millisecond stall or latency', () => {
  const node = report('httpfmp4_session', 'pull-new', {
    subscribe_id: 'sub-new', publication_id: 'new', has_video: false,
    init_sent: true, chunks_sent: 2, channel_closed_errors: 0,
    tx_bytes_total: 1200, tx_bitrate_kbps: 128, pipeline_latency: { count: 0 },
  });
  const card = summarizePlaySession(stream('new').snapshot.topology.subscribers[1], node, 'httpfmp4');
  assert.equal(card.cells[1].value, '暂无样本');
  assert.equal(card.cells[2].value, '无视频轨');
  const steps = buildMilestoneSteps({ report: node, mergedEvents: [] });
  assert.equal(steps.find((s) => s.id === 'init').status, 'done');
  assert.equal(steps.find((s) => s.id === 'init').atUnixMs, undefined);
});

test('a standalone WHIP publisher never turns ICE bind time into average or P95 forwarding latency', () => {
  const pub = report('webrtc_session', 'whip', {
    media: { mode: 'whip_publish', rx_bitrate_kbps: 128, tracks: [] },
    ice: { bind_latency_ms: 317 },
  });
  ringSeriesStore.clear();
  const id = 'webrtc_session:whip';
  ringSeriesStore.bindInstance(id, pub.meta.instance_id);
  ringSeriesStore.record(id, 2, projectNode(pub).metrics);
  const selection = timelineSessions([pub], null, 'whip');
  assert.equal(selection.session, pub);
  for (const lens of ['overview', 'transport']) {
    const { specs } = buildTimelineBundle({ stream: null, ...selection, windowSec: 60, lens });
    assert.deepEqual(specs.find(s => s.key === 'sess_p95').values, [null]);
    if (lens === 'transport') assert.deepEqual(specs.find(s => s.key === 'sess_avg').values, [null]);
  }
});

test('RTSP topology finds a frozen video after an audio track, and hides absent timing samples', () => {
  const sub = { protocol: 'rtsp', send_failures: 0 };
  const track = (media_type, delivery_stall, pipeline_latency = { count: 0, avg_ms: 0, p95_ms: 0 }) => ({
    media_type, transport: { transport: 'udp' },
    media: { direction: 'play', rtp: { bitrate_kbps: 80 }, pipeline_latency, delivery_stall },
  });
  const audio = track('Audio', { current_freeze_ms: 0, stall_count: 0, stall_ratio_60s: 0 });
  const video = track('Video', { current_freeze_ms: 900, stall_count: 1, stall_ratio_60s: 0.05 },
    { count: 4, last_ms: 5, avg_ms: 7, p95_ms: 10 });
  const card = (...tracks) => summarizePlaySession(sub, report('rtsp_session', 'r', {
    state: 'playing', peer_addr: 'peer', tracks,
  }), sub.protocol);
  for (const tracks of [[audio, video], [video, audio]]) {
    const result = card(...tracks);
    assert.equal(result.freeze, true);
    assert.equal(result.status, 'err');
    assert.match(result.cells[2].value, /900ms/);
    assert.match(result.cells[1].value, /7.0 .*10.0 ms/);
  }
  assert.equal(card(audio).cells[1].value, '暂无样本');
  assert.notEqual(card(audio).cells[2].tone, 'ok');
  assert.equal(card(track('Video')).cells[2].value, '暂无样本');
});

test('topology shows only measured egress frame rates and directional bitrates', () => {
  const sub = { protocol: 'httpflv', audio_frames_sent: 42, video_frames_sent: 0, send_failures: 0 };
  const timing = { pipeline_latency: { count: 0, avg_ms: 0, p95_ms: 0 } };
  const flv = report('httpflv_session', 'audio', {
    ...timing, has_video: false, video_tags: 0, audio_tags: 42, tx_bitrate_kbps: 80,
  });
  const moq = report('moq_session', 'moq', {
    ...timing, role: 'bidirectional', tx_bitrate_kbps: 80, bitrate_kbps: 200,
    transport: { rtt_ms: 10 }, control: { groups_reset_dropped: 0 }, tracks: [],
  });
  const whep = report('webrtc_session', 'whep', {
    ice: {}, media: { ...timing, mode: 'whep_play', tracks: [], tx_bitrate_kbps: 80 },
  });
  for (const session of [flv, moq, whep]) {
    const card = summarizePlaySession(sub, session, sub.protocol);
    assert.equal(card.cells[0].value, '80 kbps');
    assert.doesNotMatch(card.cells[0].label, /帧率/);
    assert.equal(card.cells[1].value, '暂无样本');
    assert.match(card.cells[2].value, /暂无样本|无视频轨/);
    assert.doesNotMatch(card.cells[2].value, /0.0%/);
  }
  const rtmp = report('rtmp_session', 'rtmp', {
    io_tx_kbps: 80, chunk: {}, mode: { ...timing, mode: 'play', video_fps_tx: 12 },
  });
  const card = summarizePlaySession(sub, rtmp, 'rtmp');
  assert.match(card.cells[0].value, /12\.0fps/);
  assert.equal(card.cells[2].value, '暂无样本');
});

test('an unknown delivery snapshot cannot turn center queue activity into a healthy viewer', () => {
  const hub = stream('new');
  for (const sub of hub.snapshot.topology.subscribers) {
    const card = summarizePlaySession(sub, undefined, sub.protocol);
    assert.equal(card.status, 'warn');
    assert.doesNotMatch(JSON.stringify(card), /活跃分发|25.0 fps/);
  }
});

test('a session ID reused by a different runtime or an unrelated event never follows a selection', () => {
  const hub = stream('new');
  const session = report('webrtc_session', 'pub-new', { stream_id: key });
  const resolve = eventOwner(hub, [session]);
  const signal = { kind: 'signaling.created', node: 'pub-new', runtime_id: 'r', fields: {} };
  assert.equal(resolve(signal), session);
  assert.equal(resolve({ ...signal, runtime_id: 'other' }), undefined);
  assert.equal(resolve({ ...signal, instance_id: 'r.wrong' }), undefined);
  assert.equal(resolve({ ...signal, stream: 'other/name' }), undefined);
  assert.equal(resolve({ ...signal, kind: 'stream.published' }), undefined);
});

test('SRT and RIST counters are transport facts, not measured loss, bitrate or first media', () => {
  const hub = stream('new');
  const all = [];
  for (const [kind, facts, label] of [
    ['srt_session', { encrypted: true, latency_ms: 120, dropped_too_late: 0 }, 'SRT'],
    ['rist_session', { profile: 'main', packets_rexmit: 8, packets_repaired: 5 }, 'RIST'],
  ]) {
    const snapshot = { stream_id: key, publication_id: 'new', role: 'play', peer_addr: '[::1]:6543', packets_rx: 4, packets_tx: 31, ...facts };
    const node = report(kind, 'pull-new', snapshot);
    all.push(node);
    assert.equal(domainFor(kind).label, label);
    const projection = projectNode(node);
    assert.equal(projection.role, 'play');
    assert.equal(projection.outKbps, undefined);
    assert.equal(projection.lossPct, undefined);
    assert.equal(projection.metrics.packets_tx, 31);
    assert.ok(belongsToPublication(node, hub));
    assert.ok(!belongsToPublication(node, stream('old')));
    const sub = { protocol: label.toLowerCase(), send_failures: 0, video_frames_sent: 0, audio_frames_sent: 0 };
    const card = summarizePlaySession(sub, node);
    assert.equal(card.status, 'ok');
    assert.equal(card.badge, label + ' 拉流');
    assert.equal(card.peerAddr, snapshot.peer_addr);
    const milestones = () => buildMilestoneSteps({ report: node, mergedEvents: [], subscriberSnap: sub });
    assert.equal(milestones().find(s => s.id === 'first-video').status, 'pending');
    sub.video_frames_sent = 1;
    sub.audio_frames_sent = 1;
    assert.equal(milestones().find(s => s.id === 'first-video').status, 'pending');
    assert.equal(milestones().find(s => s.id === 'first-audio').status, 'pending');
    const upstreamOnly = buildMilestoneSteps({ report: node, mergedEvents: [
      { kind: 'stream.first_video_frame', timestamp_unix_ms: 1, fields: {} },
    ], subscriberSnap: sub });
    assert.equal(upstreamOnly.find(s => s.id === 'first-video').status, 'pending');
    sub.first_audio_ms = 0;
    const audio = milestones().find(s => s.id === 'first-audio');
    assert.equal(audio.status, 'done');
    assert.equal(audio.relMs, undefined);
    assert.equal(audio.costLabel, '订阅后 0 ms');
    sub.first_video_ms = 33;
    assert.equal(milestones().find(s => s.id === 'first-video').atUnixMs, undefined);
    const archived = report(kind, 'former-sub', snapshot, true);
    const detached = stream('new');
    detached.snapshot.topology.subscribers = [];
    detached.recent_events = [];
    assert.ok(belongsToPublication(archived, detached));
    assert.ok(!belongsToPublication(archived, stream('old')));
    const video = milestones().find(s => s.id === 'first-video');
    assert.equal(video.relMs, undefined);
    assert.equal(video.costLabel, '订阅后 33 ms');
    // The session starts at 1000. The subscriber joins after a 500 ms handshake.
    const withEvents = buildMilestoneSteps({ report: node, subscriberSnap: sub, mergedEvents: [
      { kind: 'session.first_video_frame', timestamp_unix_ms: 1510, fields: { elapsed_ms: 10 } },
      { kind: 'session.first_audio_frame', timestamp_unix_ms: 1500, fields: { elapsed_ms: 0 } },
    ] });
    for (const [id, rel, cost] of [['first-video', 510, 10], ['first-audio', 500, 0]]) {
      const step = withEvents.find(s => s.id === id);
      assert.equal(step.atUnixMs, 1000 + rel);
      assert.equal(step.relMs, rel);
      assert.equal(step.costLabel, `订阅后 ${cost} ms`);
    }
    const publish = report(kind, 'pub-new', { ...snapshot, role: 'publish' });
    assert.equal(projectNode(publish).role, 'publish');
    const upstream = summarizePublisher({
      ...hub.snapshot, video_bitrate_kbps: 50, audio_bitrate_kbps: 64,
      video_fps: 25, audio_fps: 43, gop_and_sync: {},
    }, publish, false);
    assert.ok(upstream.subtitle.includes(label));
    assert.equal(summarizeEventTag({ kind: label.toLowerCase() + '.closed' }).color, '#94a3b8');
  }
  assert.equal(summarizeSessions(null, all).sessionCount, 2);
});

test('GB28181 media milestones follow the matching publication and negotiated transport', () => {
  const hub = stream('new');
  const node = report('gb28181_session', 'pub-new', {
    role: 'publish', stream_id: key, publication_id: 'old', peer_addr: 'localhost:5060',
    transport: 'tcp-passive', established: false, ssrc: null,
  });
  assert.equal(belongsToPublication(node, hub), false);
  node.snapshot.publication_id = 'new';
  assert.equal(belongsToPublication(node, hub), true);
  assert.equal(projectNode(node).role, 'publish');
  const milestones = () => buildMilestoneSteps({ report: node, mergedEvents: [], parentStream: hub });
  assert.equal(milestones().find(s => s.id === 'media-negotiation').status, 'pending');
  node.snapshot.established = true;
  node.snapshot.ssrc = 444;
  assert.equal(milestones().find(s => s.id === 'media-negotiation').status, 'done');
  assert.equal(milestones().find(s => s.id === 'first-video').status, 'pending');
  hub.snapshot.video_frames_total = 1;
  assert.equal(milestones().find(s => s.id === 'first-video').status, 'done');
  assert.ok(summarizeEventTag({ kind: 'gb28181.device_registered' }).text.includes('注册'));
  assert.ok(summarizeEventTag({ kind: 'gb28181.dialog_closed' }).text.includes('关闭'));
});
