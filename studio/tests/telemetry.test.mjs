import test from 'node:test';
import assert from 'node:assert/strict';
import { domainFor, projectNode, summarizeSessions, downstreamHealth, videoFormat, videoSize } from '../src/domains/telemetry.ts';
import { RingSeriesRegistry } from '../src/core/ring-series.ts';
import { cpuSupport } from '../src/components/shared/profiler/firefox-bridge.ts';

test('CPU profiling follows the server backend independently of process counters', () => {
  const statsOnly = { cpu_stats: true, cpu_profiling: false };
  const windows = { ...statsOnly, cpu_profiling_unavailable: 'unsupported_platform' };
  assert.deepEqual(cpuSupport(windows, false), {
    statsEnabled: true, profileEnabled: false, profileLabel: '服务端平台不支持', buildCommand: null,
  });
  assert.equal(cpuSupport({ ...windows, cpu_stats: false }, false).buildCommand,
    'cargo build --bin yam_server --features cpu-stats');
  assert.equal(cpuSupport({ ...windows, cpu_profiling: true }, false).profileEnabled, false);
  assert.match(cpuSupport({ ...statsOnly, cpu_profiling_unavailable: 'feature_disabled' }, false).buildCommand,
    /--features cpu-profiling$/);
  assert.equal(cpuSupport({ ...statsOnly, cpu_profiling: true }, false).profileEnabled, true);
  assert.equal(cpuSupport({ ...statsOnly, cpu_profiling_unavailable: 'inactive' }, false).buildCommand, null);
  assert.equal(cpuSupport(statsOnly, false).buildCommand, null);
  assert.equal(cpuSupport(undefined, true).statsEnabled, true);
  assert.equal(cpuSupport(undefined, false).profileEnabled, false);
  assert.equal(cpuSupport({ ...windows, cpu_stats: false }, true).statsEnabled, false);
});

test('video configuration reports active parameters and preserves codec-specific levels', () => {
  const vvc = { codec: 'VVC', profile_name: 'Profile 1', level_idc: 35, tier: 'High', width: 1920, height: 1080,
    bit_depth_luma: 10, vps_present: false, pps_present: true };
  const video = videoFormat(vvc);
  assert.equal(video.summary, 'VVC Profile 1 · 1920×1080');
  assert.equal(video.parameters, 'SPS ✓ · PPS ✓');
  assert.equal(video.level, 'level_idc=35 High');
  assert.equal(video.depth, '10-bit');
  assert.equal(videoFormat({ ...vvc, vps_present: true }).parameters, 'VPS ✓ · SPS ✓ · PPS ✓');
  assert.equal(videoFormat({ ...vvc, level_label: '2.1' }).levelDetail, 'L2.1 High (level_idc=35)');
  const noPtl = videoFormat({ ...vvc, profile_name: '', level_idc: 0, tier: undefined, bit_depth_luma: 0 });
  assert.equal(noPtl.name, 'VVC');
  assert.equal(noPtl.levelDetail, '未声明');
  assert.equal(noPtl.depth, '位深待定');

  const av2 = videoFormat({ codec: 'AV2', profile_name: 'Main420Ip0', level_idc: 0, tier: 'Main',
    width: 0, height: 0, pps_present: false, bit_depth_luma: 8 });
  assert.equal(av2.summary, 'AV2 Main420Ip0 · 分辨率待定');
  assert.equal(av2.parameters, '序列头 ✓');
  assert.equal(av2.level, 'seq_level_idx=0 Main');
  assert.equal(videoSize({ width: 1280 }), '分辨率待定');
  assert.equal(videoFormat({ codec: 'H264', level_idc: 41 }).level, 'L4.1');
  assert.equal(videoFormat({ codec: 'HEVC', level_idc: 123, level_label: '4.1' }).level, 'L4.1');
  assert.equal(videoFormat({ codec: 'AV1', level_idc: 0, level_label: '2.0' }).parameters, 'av1C ✓');
  for (const codec of ['VP8', 'VP9']) assert.equal(videoFormat({ codec }).parameters, 'vpcC ✓');
  assert.equal(videoFormat({ codec: 'PRIVATE' }).parameters, '已收到配置');
});

const node = (kind, snapshot, key = kind) => ({
  meta: { kind, key, instance_id: 'runtime.' + key },
  lifecycle: { state: 'active' }, snapshot,
});
const output = (body_kbps) => ({
  body_kbps, active_bodies: 0, requests: 12, request_errors: 0, failed: 0, timed_out: 0,
  grant_expired: 0, dropped: 0, first_byte: { count: 1, last_ms: 5 },
});
const ingest = node('cmaf_ingest_session', { rx_bitrate_kbps: 160 });
const pull = node('httpfmp4_session', {
  tx_bitrate_kbps: 163, has_video: true, video_frames: 200, audio_frames: 319,
  pipeline_latency: { count: 137, last_ms: 34.8, p95_ms: 37, avg_ms: 30 },
  delivery_stall: { current_freeze_ms: 0 }, channel_closed_errors: 0,
});
const packager = node('cmaf_packager_session', {
  bytes_produced: 999999, segments_produced: 8, parts_produced: 16, current_msn: 8,
  delivery: { hls: output(125), dash: output(130) },
});

test('aggregate HTTP response rates once, keep the shared window outside the session distribution', () => {
  const sessions = [ingest, packager, pull];
  const overview = { active_nodes_by_kind: { stream: 1, cmaf_ingest_session: 1, cmaf_packager_session: 1, httpfmp4_session: 1 },
    http_delivery: { httpflv: output(0), httpfmp4: output(163), hls: output(128), dash: output(136) } };
  const summary = summarizeSessions(overview, sessions);
  assert.equal(summary.outKbps, 427);
  assert.equal(summary.windows, 1);
  assert.equal(summary.sessionCount, 2);
  assert.equal(summary.distribution.reduce((a, p) => a + p.count, 0), 2);
  assert.equal(summarizeSessions(null, [pull]).outKbps, 163);
  assert.equal(summarizeSessions(null, [ingest, packager]).sessionCount, 1);
  assert.equal(summarizeSessions(null, [ingest, packager]).outKbps, 255);
  assert.equal(summarizeSessions(null, [{ ...pull, lifecycle: {state:'closed'} }]).outKbps, 0);
});

test('health uses measured HTTP-fMP4 latency, never invents packet loss or audio-only video progress', () => {
  const sample = downstreamHealth([pull, ingest, packager]);
  assert.equal(sample.latencyMs, 34.8);
  assert.equal(sample.lossPct, undefined);
  assert.equal(sample.freezeMs, 0);
  const audio = node('httpfmp4_session', { ...pull.snapshot, has_video: false,
    delivery_stall: undefined, pipeline_latency: {count:0,last_ms:0,p95_ms:0} });
  assert.equal(downstreamHealth([audio]).latencyMs, undefined);
  assert.equal(downstreamHealth([audio]).freezeMs, undefined);
  assert.equal(downstreamHealth([packager]).lossPct, undefined);
  assert.equal(downstreamHealth([node('httpfmp4_session', { ...pull.snapshot,
    delivery_stall: {current_freeze_ms:340} })]).freezeMs, 340);
});

test('RTSP reports only measured video progress and only receiver feedback for playback', () => {
  const track = (media_type, freeze) => ({
    media_type, media: {
      direction: 'play', rtp: { bitrate_kbps: 40 }, pipeline_latency: { count: 0 },
      delivery_stall: freeze === undefined ? undefined : { current_freeze_ms: freeze },
    },
  });
  const audio = track('Audio', 0);
  const record = { media_type: 'Video', media: { direction: 'record', rtp: { fraction_lost: 0.5 } } };
  const health = (...tracks) => downstreamHealth([node('rtsp_session', { tracks })]);
  assert.equal(health(audio).freezeMs, undefined);
  assert.equal(health(audio, track('Video')).freezeMs, undefined);
  assert.equal(health(audio, track('Video', 0)).freezeMs, 0);
  assert.equal(health(audio, track('Video', 900)).freezeMs, 900);
  assert.equal(health(track('Video', 900), audio).freezeMs, 900);
  assert.equal(health(audio, record).lossPct, undefined);
  assert.equal(health(audio).latencyMs, undefined);
});

test('WHEP, RTMP and MoQ leave an unmeasured video gap until the first stall sample', () => {
  for (const delivery_stall of [undefined, { current_freeze_ms: 0 }, { current_freeze_ms: 420 }]) {
    const stats = { pipeline_latency: { count: 0 }, delivery_stall };
    const samples = [
      node('webrtc_session', { ice: {}, media: { ...stats, mode: 'whep_play', tracks: [] } }),
      node('rtmp_session', { mode: { ...stats, mode: 'play' } }),
      node('moq_session', { ...stats, role: 'play', transport: {} }),
    ];
    for (const session of samples) {
      assert.equal(projectNode(session).metrics.freeze_ms, delivery_stall?.current_freeze_ms);
      assert.equal(downstreamHealth([session]).freezeMs, delivery_stall?.current_freeze_ms);
    }
    assert.equal(downstreamHealth(samples).freezeMs, delivery_stall?.current_freeze_ms);
  }
});

test('protocol registration projects live history and handles unknown future kinds safely', () => {
  assert.equal(projectNode(ingest).metrics.bitrate_kbps, 160);
  assert.equal(projectNode(pull).metrics.latency_ms, 37);
  const p = projectNode(packager);
  assert.equal(p.role, 'package');
  assert.equal(p.metrics.parts, 16);
  assert.equal(p.metrics.dash_kbps, 130);
  assert.equal(p.metrics.hls_kbps, 125);
  assert.equal(domainFor(packager.meta.kind).category, 'packager');
  for (const line of domainFor(packager.meta.kind).timeline) assert.ok(line.key in p.metrics);
  for (const kind of ['new_protocol', 'constructor', '__proto__']) {
    assert.equal(domainFor(kind), undefined);
    assert.equal(projectNode(node(kind, {})).role, 'other');
  }
});

test('series never leak from a replacement publication into archived details', () => {
  const ring = new RingSeriesRegistry();
  ring.bindInstance('stream:a/b','old');
  ring.record('stream:a/b',1,{ bitrate:42 });
  ring.bindInstance('stream:a/b','new');
  ring.record('stream:a/b',2,{ bitrate:99 });
  assert.equal(ring.get('stream:a/b','old'), undefined);
  assert.deepEqual(ring.get('stream:a/b','new').latestValues('bitrate'), [99]);
});
