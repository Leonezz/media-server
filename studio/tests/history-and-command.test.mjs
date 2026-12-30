import test from 'node:test';
import assert from 'node:assert/strict';
import { protocolActivity } from '../src/components/drawer/connection-status.ts';
import { prometheusScrapeConfig } from '../src/pages/history/prom-utils.ts';
import { archiveHref, diagnosticsSnapshot, selectArchive } from '../src/pages/history/diagnostics.ts';
import { AccessError, YamsApiClient, fetchJaegerTraces, fetchPrometheusRange } from '../src/core/api-client.ts';
import { HttpError, RequestError, noJaegerTraces, requestErrorText } from '../src/core/request-error.ts';
import messages from '../src/core/request-error.zh-CN.json' with { type: 'json' };

test('Prometheus from Compose reaches the host while native scraping retains loopback', () => {
  for (const host of ['127.0.0.1', '127.0.0.2', 'localhost', '[::1]']) {
    const address = `http://${host}:8000`;
    const compose = prometheusScrapeConfig(address, 'compose');
    assert.ok(compose.includes('targets: ["host.docker.internal:8000"]'));
    assert.ok(compose.includes('metrics_path: "/metrics"'));
    const native = prometheusScrapeConfig(address, 'native');
    assert.ok(native.includes(`targets: ["${host}:8000"]`));
  }
});

test('Prometheus preserves remote authorities and proxy prefixes without copying credentials', () => {
  for (const host of ['metrics.example', 'localhost.example', '127.0.0.1.example', '[2001:db8::1]']) {
    const address = `https://admin:secret@${host}:9443/edge/yams///?token=private#details`;
    const config = prometheusScrapeConfig(address, 'compose');
    assert.equal(config, prometheusScrapeConfig(address, 'native'));
    assert.ok(config.includes(`targets: ["${host}:9443"]`));
    assert.ok(config.includes('scheme: https'));
    assert.ok(config.includes('metrics_path: "/edge/yams/metrics"'));
    assert.doesNotMatch(config, /admin|secret|token|private|details/);
  }
  for (const bad of ['', '/local', 'http:///missing', 'file:///etc/hosts']) {
    assert.equal(prometheusScrapeConfig(bad, 'compose'), null);
  }
});

const key = 'live/Cam';
const node = (kind, id, snapshot, state = 'active') => ({
  meta: { kind, key: id, instance_id: `r.${id}`, labels: { stream: key } },
  lifecycle: { state }, snapshot, recent_events: [],
});
const hub = node('stream', key, {
  publication_id: 'p1',
  topology: { publisher: { session_id: 'publisher' }, subscribers: [] },
});
const bound = { publication_id: 'p1', stream_id: key };
const pull = node('httpfmp4_session', 'sub', { ...bound, chunks_sent: 5, init_sent: true });
const hls = { requests: 3, body_bytes: 93, request_errors: 1, failed: 0, timed_out: 0, completed: 2 };
const dash = { requests: 1, body_bytes: 0, request_errors: 0, failed: 0, timed_out: 1, completed: 0 };
const packager = node('cmaf_packager_session', 'window', { ...bound, delivery: { hls, dash } });

test('archive navigation pins one closed instance across same-name replacements', () => {
  const old = node('stream', key, { ...hub.snapshot, publication_id: 'old' }, 'closed');
  old.meta.instance_id = 'old.1';
  const recent = node('stream', key, hub.snapshot, 'closed');
  recent.meta.instance_id = 'new.2';
  const session = node('httpfmp4_session', 'sub', pull.snapshot, 'closed');
  session.meta.instance_id = 'old.3';
  const rows = [hub, recent, pull, old, session];
  assert.equal(archiveHref(hub), null);
  assert.equal(archiveHref(pull), null);
  for (const item of [old, session]) {
    const link = new URL(archiveHref(item), 'https://studio.example');
    assert.equal(link.pathname, '/history');
    assert.equal(link.searchParams.get('tab'), 'closed');
    assert.equal(selectArchive(rows, link.searchParams.get('instance')), item);
  }
  assert.equal(selectArchive(rows, null), recent);
  assert.equal(selectArchive(rows, 'missing.13'), null);
  assert.equal(selectArchive(rows, hub.meta.instance_id), null);
});

test('an archive outside the poll page is fetched by authorized instance ID only', async (t) => {
  const client = new YamsApiClient('https://server.example', 'scoped');
  const archived = node('stream', key, hub.snapshot, 'closed');
  archived.meta.instance_id = 'r.1210';
  const session = node('httpfmp4_session', 'sub', pull.snapshot, 'closed');
  session.meta.instance_id = 'r.1211';
  const controller = new AbortController();
  const requested = [];
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    const { pathname, searchParams } = new URL(url);
    assert.equal(init.headers.Authorization, 'Bearer scoped');
    assert.equal(init.signal, controller.signal);
    assert.equal(searchParams.get('include_closed'), 'true');
    assert.ok(['/rest/v1/streams', '/rest/v1/sessions'].includes(pathname));
    const id = searchParams.get('instance_id');
    requested.push(id);
    if (id === 'r.403') return new Response(null, { status: 403 });
    if (id === 'r.404') return Response.json([archived]);
    const row = pathname.endsWith('/streams') ? archived : session;
    if (id === 'r.5') return Response.json([{ ...hub, meta: { ...hub.meta, instance_id: id } }]);
    return Response.json(row.meta.instance_id === id ? [row] : []);
  });
  for (const row of [archived, session]) {
    assert.deepEqual(await client.fetchArchivedInstance(row.meta.instance_id, controller.signal), row);
  }
  for (const id of ['r.404', 'r.5', 'r.999']) {
    assert.equal(await client.fetchArchivedInstance(id, controller.signal), null);
  }
  await assert.rejects(client.fetchArchivedInstance('r.403', controller.signal), AccessError);
  assert.equal(requested.filter(id => id === 'r.403').length, 1);
  controller.abort();
  await assert.rejects(client.fetchArchivedInstance('r.12', controller.signal), { name: 'AbortError' });
  assert.equal(requested.includes('r.12'), false);
});

test('profile and metrics failures keep the original cause out of user messages', async (t) => {
  const client = new YamsApiClient('https://server.example', 'PRIVATE');
  const network = new TypeError('Cannot fetch https://server.example/?token=PRIVATE');
  const body = new TypeError('PRIVATE response stream failed');
  const replies = [
    () => new Response('PRIVATE_NOT_JSON'),
    () => { throw network; },
    () => new Response(new ReadableStream({ start(controller) { controller.error(body); } })),
  ];
  t.mock.method(globalThis, 'fetch', async () => replies.shift()());
  for (const [operation, kind, cause] of [
    ['profile', 'invalidJson', SyntaxError],
    ['profile', 'network', network],
    ['metrics', 'body', body],
  ]) {
    const call = operation === 'profile' ? client.captureCpuProfile() : client.fetchPrometheusText();
    await assert.rejects(call, (error) => {
      assert.ok(error instanceof RequestError);
      assert.equal(error.kind, kind);
      if (cause === SyntaxError) assert.ok(error.cause instanceof SyntaxError);
      else assert.equal(error.cause, cause);
      assert.doesNotMatch(String(error), /PRIVATE|server\.example/);
      assert.equal(requestErrorText(operation, error), `${messages.actions[operation]}: ${messages.reasons[kind]}`);
      return true;
    });
  }
  assert.doesNotMatch(requestErrorText('profile', network), /PRIVATE|server\.example/);
});

test('HTTP failures preserve scoped access rules without reading the error body', async (t) => {
  const client = new YamsApiClient('https://server.example');
  const unavailable = new Response('PRIVATE', { status: 503 });
  t.mock.method(globalThis, 'fetch', async url => {
    if (url.endsWith('/metrics')) return unavailable;
    return new Response('PRIVATE', { status: url.includes('/debug/') ? 401 : 403 });
  });
  assert.equal(await client.fetchOverview(), null);
  await assert.rejects(client.fetchServerInfo(), (error) => error instanceof AccessError && error.status === 403);
  await assert.rejects(client.captureCpuProfile(), (error) => error instanceof AccessError && error.status === 401);
  await assert.rejects(client.fetchPrometheusText(), (error) => {
    assert.ok(error instanceof HttpError);
    assert.equal(error.status, 503);
    assert.equal(requestErrorText('metrics', error), `${messages.actions.metrics}: HTTP 503`);
    return true;
  });
  assert.equal(unavailable.bodyUsed, false);
});

test('cancelling a request or its pending body preserves the abort reason', async (t) => {
  const client = new YamsApiClient('https://server.example');
  const stop = new AbortController();
  t.mock.method(globalThis, 'fetch', async (_, { signal }) => {
    signal.throwIfAborted();
    return new Response(new ReadableStream({
      start(controller) {
        signal.addEventListener('abort', () => controller.error(signal.reason), { once: true });
      },
    }));
  });
  const capture = client.captureCpuProfile(5, 99, stop.signal);
  stop.abort();
  await assert.rejects(capture, error => error === stop.signal.reason);
  await assert.rejects(client.fetchPrometheusText(stop.signal), error => error === stop.signal.reason);
});

test('history queries separate rejection, empty traces and invalid JSON without exposing user data', async (t) => {
  const url = 'https://external.example/?token=PRIVATE';
  const replies = [
    Response.json({ status: 'error', error: 'Bearer PRIVATE' }),
    Response.json({ status: 'success', data: { result: [{ values: [] }] } }),
    Response.json({ data: [] }),
    Response.json({ data: null, errors: null }),
    new Response('PRIVATE_NOT_JSON'),
    new Response('PRIVATE', { status: 429 }),
  ];
  t.mock.method(globalThis, 'fetch', async (input, init) => {
    assert.equal(input, url);
    assert.equal(new Headers(init?.headers).has('Authorization'), false);
    return replies.shift();
  });
  await assert.rejects(fetchPrometheusRange(url), (error) => {
    assert.ok(error instanceof RequestError);
    assert.equal(error.kind, 'queryRejected');
    assert.doesNotMatch(String(error), /PRIVATE|external\.example/);
    assert.equal(requestErrorText('prometheus', error), `${messages.actions.prometheus}: ${messages.reasons.queryRejected}`);
    return true;
  });
  assert.deepEqual(await fetchPrometheusRange(url), [{ values: [] }]);
  assert.deepEqual(await fetchJaegerTraces(url), []);
  assert.deepEqual(await fetchJaegerTraces(url), []);
  assert.doesNotMatch(noJaegerTraces, /PRIVATE|external\.example|https?:/);
  await assert.rejects(fetchJaegerTraces(url), (error) => {
    assert.ok(error.cause instanceof SyntaxError);
    assert.equal(requestErrorText('jaeger', error), `${messages.actions.jaeger}: ${messages.reasons.invalidJson}`);
    return true;
  });
  await assert.rejects(fetchJaegerTraces(url), (error) => {
    assert.equal(requestErrorText('jaeger', error), `${messages.actions.jaeger}: HTTP 429`);
    return true;
  });
});

test('snapshot errors show only reviewed reasons and valid HTTP statuses', () => {
  const action = messages.actions.snapshot;
  const fallback = `${action}: ${messages.reasons.unexpected}`;
  assert.equal(requestErrorText('snapshot', new HttpError(503)), `${action}: HTTP 503`);
  assert.equal(requestErrorText('snapshot', new HttpError('PRIVATE')), fallback);
  assert.equal(requestErrorText('snapshot', new Error('PRIVATE')), fallback);
  assert.equal(requestErrorText('snapshot', { toString() { assert.fail('unexpected conversion'); } }), fallback);
  assert.equal(requestErrorText('snapshot', new DOMException('PRIVATE', 'TimeoutError')),
    `${action}: ${messages.reasons.timeout}`);
});

test('malformed history envelopes stay distinct from empty result sets', async t => {
  for (const [read, value] of [
    [fetchPrometheusRange, null],
    [fetchPrometheusRange, { status: 'success', data: { result: 'PRIVATE' } }],
    [fetchJaegerTraces, { data: { token: 'PRIVATE' } }],
    [fetchJaegerTraces, null],
    [fetchJaegerTraces, { data: null, errors: ['PRIVATE'] }],
  ]) {
    const stub = t.mock.method(globalThis, 'fetch', async () => Response.json(value));
    await assert.rejects(read('https://external.example/'), { kind: 'invalidResponse' });
    stub.mock.restore();
  }
});

test('a live source alone gives no evidence of a player or another protocol', () => {
  const stale = [
    node('httpfmp4_session', 'old', { ...pull.snapshot, publication_id: 'prior' }),
    node('httpfmp4_session', 'closed', pull.snapshot, 'closed'),
    node('httpfmp4_session', 'other', { ...pull.snapshot, stream_id: 'live/Other' }),
    packager,
  ];
  assert.equal(protocolActivity('httpfmp4_play', hub, stale), null);
  assert.equal(protocolActivity('httpflv_play', hub, [pull]), null);
  assert.equal(protocolActivity('rtmp_play', hub, []), null);
  assert.equal(protocolActivity('cmaf_pub', hub, [packager]), null);
  assert.equal(protocolActivity('unknown', hub, [pull]), null);
  const actual = protocolActivity('httpfmp4_play', hub, [...stale, pull]);
  assert.match(actual, /HTTP-fMP4.*初始化段.*1.*5 块/);
  assert.doesNotMatch(actual, /首帧|握手|解码/);
});

test('HLS and DASH report only their own body progress on the current publication', () => {
  const old = node('cmaf_packager_session', 'old', { ...packager.snapshot, publication_id: 'prior' });
  const ts = node('cmaf_packager_session', 'ts', { ...packager.snapshot, segment_format: 'mpegts' });
  const iso = node('cmaf_packager_session', 'iso', { ...packager.snapshot, segment_format: 'dash-isoff' });
  const windows = [packager, ts, iso, old, pull];
  assert.match(protocolActivity('hls-ts_play', hub, windows), /HLS-TS.*1 个活跃窗口.*3 次请求/);
  assert.equal(protocolActivity('hls-ts_play', hub, [packager, old]), null);
  assert.equal(protocolActivity('dash_play', hub, [ts, iso]), null);
  assert.equal(protocolActivity('dash-isoff_play', hub, [ts, packager, old]), null);
  assert.equal(protocolActivity('hls_play', hub, [ts, iso]), null);
  assert.match(protocolActivity('dash-isoff_play', hub, windows), /DASH ISO BMFF.*1 个活跃窗口.*1 次请求/);
  assert.match(protocolActivity('hls_play', hub, windows), /HLS.*3 次请求.*93 B.*状态错误 1.*失败及超时 0/);
  assert.match(protocolActivity('dash_play', hub, windows), /DASH.*1 次请求.*0 B.*状态错误 0.*失败及超时 1/);
  assert.equal(protocolActivity('hls_play', hub, [old, pull]), null);
});

test('publish and play are distinct, including legacy OBS/RTMP names', () => {
  const pub = node('rtmp_session', 'publisher', { mode: { mode: 'publish', stream_id: key } });
  assert.match(protocolActivity('obs', hub, [pub]), /RTMP.*推流/);
  assert.equal(protocolActivity('rtmp_play', hub, [pub]), null);
  const ingest = node('cmaf_ingest_session', 'publisher', { ...bound, video_frames: 7, audio_frames: 8 });
  assert.match(protocolActivity('cmaf_pub', hub, [ingest]), /CMAF.*视频 7.*音频 8/);
});

test('diagnostics separate active sessions, windows, services and archives, and retain HTTP totals', () => {
  const archived = node('stream', key, { ...hub.snapshot, publication_id: 'prior' }, 'closed');
  const closed = node('httpfmp4_session', 'former', pull.snapshot, 'closed');
  const stun = node('stun_server', 'stun', {});
  const snapshot = diagnosticsSnapshot({
    generation: 4, streams: [hub, archived], sessions: [packager, pull, stun, closed],
    overview: { http_delivery: { hls, dash } },
  }, { active: true, ownerGeneration: 3, localStats: { sampledAtMs: 1 } });
  assert.deepEqual(snapshot.activeStreams, [hub]);
  assert.deepEqual(snapshot.activeSessions, [pull]);
  assert.deepEqual(snapshot.activePackagers, [packager]);
  assert.deepEqual(snapshot.otherActiveNodes, [stun]);
  assert.deepEqual(snapshot.archivedNodes, [archived, closed]);
  assert.deepEqual(snapshot.overview.http_delivery, { hls, dash });
  assert.equal(snapshot.localWhipPublisher, null);
});

test('local WHIP statistics require a matching active publisher in this target generation', () => {
  const pub = node('webrtc_session', 'publisher', { role: 'whip_publish', stream_id: key });
  const view = { generation: 3, streams: [hub], sessions: [pub] };
  const local = {
    ownerGeneration: 3, active: true, app: 'live', stream: 'Cam', sessionId: 'publisher',
    localStats: { sampledAtMs: 42 },
  };
  assert.equal(diagnosticsSnapshot(view, local).localWhipPublisher, local.localStats);
  for (const mismatch of [{ active: false }, { ownerGeneration: 2 }, { sessionId: 'prior' }, { stream: 'cam' }]) {
    assert.equal(diagnosticsSnapshot(view, { ...local, ...mismatch }).localWhipPublisher, null);
  }
  for (const former of [
    node('webrtc_session', 'publisher', pub.snapshot, 'closed'),
    node('webrtc_session', 'publisher', { role: 'whep_play', stream_id: key }),
    node('webrtc_session', 'publisher', { role: 'whip_publish', stream_id: 'live/Other' }),
  ]) assert.equal(diagnosticsSnapshot({ ...view, sessions: [former] }, local).localWhipPublisher, null);
});
