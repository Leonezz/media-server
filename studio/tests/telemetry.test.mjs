import test from 'node:test';
import assert from 'node:assert/strict';
import { domainFor, projectNode, summarizeSessions, downstreamHealth } from '../src/domains/telemetry.ts';
import { RingSeriesRegistry } from '../src/core/ring-series.ts';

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
