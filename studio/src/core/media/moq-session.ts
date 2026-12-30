import { moqDiscovery } from '../api-client.ts';
import { HttpError } from '../request-error.ts';
import { useStudioStore } from '../store.ts';
import { MediaFailure, type MediaIssue, type MoqTrackRole } from './media-error.ts';
import { resolveMoqEndpoint, validHttpBase } from './media-request.ts';
import {
  Close, MoqStreamReader, MoqWireError, MSG_GOAWAY, MSG_PUBLISH_DONE, MSG_PUBLISH_STATE_NOTIFY,
  MSG_REQUEST_ERROR, MSG_REQUEST_OK, MSG_REQUEST_UPDATE, MSG_SUBSCRIBE_OK, decodeDatagram, decodeGoaway,
  decodePublishDone, decodePublisherUpdate, decodeSubscribeOk, decodeUpdateOk, encodeFillUpdate,
  encodePublishRequest, encodeSetupMessage, encodeSubscribeRequest, encodeUpdateOk, hexToBytes,
  notSupported, peerRequestId, publishDone, requestErrorCode, validatePublishResponse, validateStateNotify,
  type ControlFrame, type DataHeader, type Location, type MoqObject, type TrackName,
} from './moq-wire.ts';

interface WebTransportBidiStream {
  readable: ReadableStream<Uint8Array>;
  writable: WritableStream<Uint8Array>;
}

interface WebTransportSession {
  protocol: string;
  datagrams: { readable: ReadableStream<Uint8Array> };
  ready: Promise<void>;
  closed: Promise<{ closeCode: number } | undefined>;
  close: (closeInfo?: { closeCode?: number; reason?: string }) => void;
  createBidirectionalStream: () => Promise<WebTransportBidiStream>;
  createUnidirectionalStream: () => Promise<WritableStream<Uint8Array>>;
  incomingBidirectionalStreams: ReadableStream<WebTransportBidiStream>;
  incomingUnidirectionalStreams: ReadableStream<ReadableStream<Uint8Array>>;
}

type WebTransportCtor = new (
  url: string,
  options: {
    protocols: string[];
    requireUnreliable: true;
    serverCertificateHashes?: Array<{ algorithm: 'sha-256'; value: BufferSource }>;
  },
) => WebTransportSession;

const APPLICATION_PROTOCOL = 'moqt-23';
const WT_ALPN_ERROR = 0x0817b3dd; // draft-ietf-webtrans-http3-17 §3.3
const MAX_ACTIVE_STREAMS = 128;
const MAX_CLOSE_MS = 750;
const MAX_PEER_REQUESTS = 8192;

export interface IncomingMedia {
  stream: (header: DataHeader, reader: MoqStreamReader) => Promise<void>;
  datagram: (object: MoqObject & { trackAlias: bigint }) => Promise<void>;
}

interface Publication {
  latest: () => Location | undefined;
  newGroup?: () => void;
  // Synchronously stop accepting media, then report the final stream count after FIN.
  seal: () => Promise<number>;
}

export interface Subscription extends ReturnType<typeof decodeSubscribeOk> {
  requestId: number;
  done: Promise<ReturnType<typeof decodePublishDone>>;
  cancel: () => void;
  refill: () => Promise<{ requestId: number; largest?: Location }>;
}

type Fail = (code: MediaIssue, cause?: unknown) => void;

export function pending<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(r => { resolve = r; });
  return { promise, resolve };
}

function unexpected(): never {
  throw new MoqWireError(Close.unexpectedMessage, 'Unexpected MoQ message');
}

function checkPublisherRole(frame: ControlFrame) {
  if (frame.msgType === MSG_PUBLISH_STATE_NOTIFY) {
    throw new MoqWireError(Close.roleViolation, 'Subscriber sent PUBLISH_STATE_NOTIFY');
  }
}

function goaway(frame: ControlFrame): never {
  decodeGoaway(frame.payload);
  // Studio does not migrate sessions or credentials to a peer-supplied endpoint.
  throw new MediaFailure('moqClosed');
}

interface Request {
  role: MoqTrackRole;
  reader: MoqStreamReader;
  writer: WritableStreamDefaultWriter<Uint8Array>;
  cancel: () => void;
  update?: ReturnType<typeof pending<Location | undefined>>;
  done?: ReturnType<typeof pending<ReturnType<typeof decodePublishDone>>>;
  ending?: Promise<void>;
}

/** Owns both long-lived control streams and all application streams for one WT session. */
export class MoqConnection {
  private readonly wt: WebTransportSession;
  private readonly signal: AbortSignal;
  private readonly fail: Fail;
  private readonly incoming?: IncomingMedia;
  private readonly peerSetup = pending<void>();
  private readonly established = pending<void>();
  private readonly active = new Set<MoqStreamReader>();
  private readonly requests = new Set<Request>();
  private readonly peerRequests = new Set<bigint>();
  private nextId = 0;
  private control?: MoqStreamReader;
  private outgoing?: WritableStreamDefaultWriter<Uint8Array>;

  constructor(wt: WebTransportSession, signal: AbortSignal, fail: Fail, incoming?: IncomingMedia) {
    this.wt = wt;
    this.signal = signal;
    this.fail = fail;
    this.incoming = incoming;
    signal.addEventListener('abort', () => {
      this.peerSetup.resolve();
      this.established.resolve();
      for (const req of this.requests) req.cancel();
      for (const reader of this.active) void reader.cancel();
      void this.outgoing?.abort().catch(() => {});
    }, { once: true });
  }

  private pump<T>(streams: ReadableStream<T>, handle: (value: T) => Promise<void>) {
    const reader = streams.getReader();
    const cancel = () => { void reader.cancel().catch(() => {}); };
    this.signal.addEventListener('abort', cancel, { once: true });
    void (async () => {
      try {
        while (!this.signal.aborted) {
          const { done, value } = await reader.read();
          if (done) throw new MediaFailure('moqClosed');
          if (!this.signal.aborted) await handle(value);
        }
      } catch (cause) {
        this.fail('moqRead', cause);
      } finally {
        this.signal.removeEventListener('abort', cancel);
        reader.releaseLock();
      }
    })();
  }

  async initialize() {
    // Do not wait for an early request/subgroup before accepting the peer's control stream.
    this.pump(this.wt.incomingUnidirectionalStreams, async stream => this.accept(stream));
    this.pump(this.wt.incomingBidirectionalStreams, async stream => this.accept(stream.readable, stream.writable));
    this.pump(this.wt.datagrams.readable, async bytes => {
      await this.established.promise;
      this.signal.throwIfAborted();
      const packet = decodeDatagram(bytes);
      if (packet) await this.incoming?.datagram(packet);
    });
    const stream = await this.wt.createUnidirectionalStream();
    this.signal.throwIfAborted();
    this.outgoing = stream.getWriter();
    const closed = (cause?: unknown) => this.fail('moqClosed',
      new MoqWireError(Close.closedControlStream, 'Local control stream was closed', { cause }));
    void this.outgoing.closed.then(() => closed(), closed);
    await this.outgoing.write(encodeSetupMessage());
    await this.peerSetup.promise;
    this.signal.throwIfAborted();
    this.established.resolve();
  }

  private rememberPeerRequest(id: bigint) {
    if (!(id & 1n) || this.peerRequests.has(id)) throw new MoqWireError(Close.invalidRequestId, 'Invalid peer request ID');
    if (this.peerRequests.size === MAX_PEER_REQUESTS) throw new MediaFailure('moqReceiveBacklog');
    this.peerRequests.add(id);
  }

  private accept(readable: ReadableStream<Uint8Array>, writable?: WritableStream<Uint8Array>) {
    if (this.active.size >= MAX_ACTIVE_STREAMS) throw new MediaFailure('moqReceiveBacklog');
    const reader = new MoqStreamReader(readable);
    this.active.add(reader);
    void (async () => {
      try {
        if (writable) {
          await this.established.promise;
          this.signal.throwIfAborted();
          const frame = await reader.readControlFrame();
          if (!frame) unexpected();
          this.rememberPeerRequest(peerRequestId(frame));
          const writer = writable.getWriter();
          try {
            await writer.write(notSupported());
            await writer.close();
          } finally {
            writer.releaseLock();
          }
          return;
        }
        const header = await reader.readUniHeader();
        if (header.kind === 'setup') {
          if (this.control) unexpected();
          this.control = reader;
          this.peerSetup.resolve();
          const next = await reader.readControlFrame();
          if (!next) throw new MoqWireError(Close.closedControlStream, 'Peer closed its control stream');
          if (next.msgType === MSG_GOAWAY) goaway(next);
          unexpected();
        }
        if (header.kind === 'padding') return await reader.discardPadding();
        await this.established.promise;
        this.signal.throwIfAborted();
        await this.incoming?.stream(header, reader);
      } catch (cause) {
        if (reader === this.control && !(cause instanceof MoqWireError || cause instanceof MediaFailure)) {
          this.fail('moqClosed', new MoqWireError(Close.closedControlStream, 'Peer reset its control stream', { cause }));
        } else {
          this.fail(!this.control ? 'moqHandshake' : 'moqRead', cause);
        }
      } finally {
        this.active.delete(reader);
        void reader.cancel();
      }
    })();
  }

  createUnidirectionalStream() {
    this.signal.throwIfAborted();
    return this.wt.createUnidirectionalStream();
  }

  private async open(role: MoqTrackRole, operation: 'PUBLISH' | 'SUBSCRIBE', message: Uint8Array) {
    this.signal.throwIfAborted();
    // Callers have already checked all fields. Allocating an ID is the synchronous
    // commit point before WT can deliver concurrent streams in any order.
    const requestId = this.nextId;
    this.nextId += 2;
    const stream = await this.wt.createBidirectionalStream();
    this.signal.throwIfAborted();
    const writer = stream.writable.getWriter();
    const reader = new MoqStreamReader(stream.readable);
    const request: Request = {
      role, writer, reader,
      cancel: () => {
        if (!this.requests.delete(request)) return;
        request.update?.resolve(undefined);
        void reader.cancel();
        void writer.abort().catch(() => {});
      },
    };
    this.requests.add(request);
    try {
      await writer.write(message);
      const frame = await reader.readControlFrame();
      this.signal.throwIfAborted();
      if (!frame) throw MediaFailure.track(operation, role, 'trackUnanswered');
      if (operation === 'PUBLISH') checkPublisherRole(frame);
      if (frame.msgType === MSG_REQUEST_ERROR) {
        const error = requestErrorCode(frame.payload);
        this.requests.delete(request);
        void reader.cancel();
        void writer.close().catch(() => {});
        return { error } as const;
      }
      const expected = operation === 'PUBLISH' ? MSG_REQUEST_OK : MSG_SUBSCRIBE_OK;
      if (frame.msgType !== expected) throw MediaFailure.track(operation, role, 'trackUnexpected', frame.msgType);
      return { request, requestId, payload: frame.payload } as const;
    } catch (cause) {
      request.cancel();
      throw cause;
    }
  }

  async subscribe(role: MoqTrackRole, name: TrackName, priority: number): Promise<Subscription | { error: bigint }> {
    const result = await this.open(role, 'SUBSCRIBE', encodeSubscribeRequest({ ...name, requestId: this.nextId, priority }));
    if (result.error !== undefined) return { error: result.error };
    const { request, requestId, payload } = result;
    const response = decodeSubscribeOk(payload);
    request.done = pending<ReturnType<typeof decodePublishDone>>();
    void this.observe(request);
    return {
      ...response, requestId, done: request.done.promise, cancel: request.cancel,
      refill: async () => {
        this.signal.throwIfAborted();
        if (!this.requests.has(request) || request.update) unexpected();
        const id = this.nextId;
        const bytes = encodeFillUpdate(id);
        this.nextId += 2;
        const reply = pending<Location | undefined>();
        request.update = reply;
        await request.writer.write(bytes);
        const largest = await reply.promise;
        this.signal.throwIfAborted();
        return { requestId: id, largest };
      },
    };
  }

  async publish(role: MoqTrackRole, namespace: string[], alias: number, publication: Publication) {
    const result = await this.open(role, 'PUBLISH', encodePublishRequest({
      namespace, trackName: role, requestId: this.nextId, trackAlias: alias, dynamicGroups: !!publication.newGroup,
    }));
    if (result.error !== undefined) throw MediaFailure.track('PUBLISH', role, 'trackRefused', result.error);
    validatePublishResponse(result.payload);
    const { request } = result;
    void this.observe(request, publication);
    return async () => {
      // Updates can still arrive during a slow media close. A rejection owns
      // the terminal response if it won the race with an explicit stop.
      const streams = await publication.seal();
      return request.ending ??= this.endPublication(request, 'ended', streams);
    };
  }

  private async endPublication(request: Request, status: 'ended' | 'update-failed', streams: number) {
    this.signal.throwIfAborted();
    await request.writer.write(publishDone(status, streams));
    await request.writer.close();
    this.requests.delete(request);
    void request.reader.cancel();
  }

  private async rejectUpdate(request: Request, publication: Publication) {
    const timer = setTimeout(() => this.fail('moqClosed'), MAX_CLOSE_MS);
    try {
      const [streams] = await Promise.all([publication.seal(), request.writer.write(notSupported())]);
      await this.endPublication(request, 'update-failed', streams);
      this.fail('moqClosed');
    } finally {
      clearTimeout(timer);
    }
  }

  private async observe(request: Request, publication?: Publication) {
    const { reader, writer, role } = request;
    try {
      while (this.requests.has(request)) {
        const frame = await reader.readControlFrame();
        if (!this.requests.has(request) || request.ending) return;
        if (!frame) {
          // A subscriber may FIN when it will send no more updates. A publisher
          // must send PUBLISH_DONE before FIN on an established subscription.
          if (publication) return;
          throw new MediaFailure('moqClosed');
        }
        if (frame.msgType === MSG_GOAWAY) goaway(frame);
        if (publication) {
          checkPublisherRole(frame);
          if (frame.msgType !== MSG_REQUEST_UPDATE) unexpected();
          const update = decodePublisherUpdate(frame.payload);
          this.rememberPeerRequest(update.requestId);
          if (!update.supported) {
            request.ending = this.rejectUpdate(request, publication);
            await request.ending;
            return;
          }
          const latest = publication.latest();
          if (update.group !== undefined && (!latest || !update.group || update.group > latest.groupId)) {
            publication.newGroup?.();
          }
          // WT serializes writes. Keep consuming updates even if an earlier
          // reply is blocked, so stop cannot overtake a pending rejection.
          // MAX_PEER_REQUESTS bounds the number of queued replies.
          void writer.write(encodeUpdateOk(latest)).catch(cause => this.fail('moqSend', cause));
        } else if (frame.msgType === MSG_PUBLISH_STATE_NOTIFY) {
          validateStateNotify(frame.payload);
        } else if (frame.msgType === MSG_PUBLISH_DONE) {
          const summary = decodePublishDone(frame.payload);
          this.requests.delete(request);
          request.update?.resolve(undefined);
          request.done!.resolve(summary);
          void writer.close().catch(() => {});
          void reader.cancel();
          return;
        } else if (request.update && frame.msgType === MSG_REQUEST_OK) {
          request.update.resolve(decodeUpdateOk(frame.payload));
          request.update = undefined;
        } else if (request.update && frame.msgType === MSG_REQUEST_ERROR) {
          throw MediaFailure.track('SUBSCRIBE', role, 'trackRefused', requestErrorCode(frame.payload));
        } else {
          unexpected();
        }
      }
    } catch (cause) {
      if (this.requests.has(request)) this.fail('moqRead', cause);
    }
  }
}

export interface MoqSession {
  signal: AbortSignal;
  connect: (incoming?: IncomingMedia) => Promise<MoqConnection>;
  progress: () => void;
  fail: Fail;
  onStop: (drain: () => Promise<void>) => void;
}

const SETUP_TIMEOUT_MS = 12_000;
const MEDIA_TIMEOUT_MS = 30_000;

// The same owner covers discovery, SETUP, every track request and live I/O.
// A late WebTransport promise must not delay cancellation or publish a handle.
export async function startMoqSession<T extends object>(
  opts: { httpBaseUrl: string; signal?: AbortSignal; onError?: (error: MediaFailure) => void },
  prepare: (session: MoqSession) => Promise<T>,
) {
  opts.signal?.throwIfAborted();
  const controller = new AbortController();
  const { signal } = controller;
  let live = false;
  let drain: (() => Promise<void>) | undefined;
  let stopping: Promise<void> | undefined;
  const onStop = (finish: () => Promise<void>) => { drain = finish; };
  const fail = (code: MediaIssue, cause?: unknown) => {
    if (signal.aborted) return;
    const error = MediaFailure.from(code, cause);
    controller.abort(error);
    if (live) opts.onError?.(error);
  };
  const cancel = () => controller.abort(opts.signal?.reason);
  opts.signal?.addEventListener('abort', cancel, { once: true });
  let timer = setTimeout(() => fail('moqSetupTimeout'), SETUP_TIMEOUT_MS);
  let lastMedia = 0;
  const checkMedia = () => {
    const remaining = MEDIA_TIMEOUT_MS - (performance.now() - lastMedia);
    if (remaining <= 0) fail('moqMediaTimeout');
    else timer = setTimeout(checkMedia, remaining);
  };
  const interrupted = new Promise<never>((_, reject) => {
    signal.addEventListener('abort', () => {
      opts.signal?.removeEventListener('abort', cancel);
      clearTimeout(timer);
      reject(signal.reason);
    }, { once: true });
  });
  const connect = (incoming?: IncomingMedia) => connectMoqSession(opts.httpBaseUrl, signal, fail, incoming);
  const progress = () => { lastMedia = performance.now(); };
  const stop = async () => {
    live = false;
    clearTimeout(timer);
    if (drain && !signal.aborted) {
      // Explicit publisher stops get a bounded graceful drain. Cancellation,
      // setup failure and network failure always use immediate reclamation.
      // The caller now stops capture. The session owns the remaining writes.
      opts.signal?.removeEventListener('abort', cancel);
      timer = setTimeout(() => controller.abort(), MAX_CLOSE_MS);
      try { await Promise.race([drain(), interrupted]); }
      catch (cause) { controller.abort(cause); }
    }
    controller.abort();
  };
  try {
    const handle = await Promise.race([prepare({ signal, connect, progress, fail, onStop }), interrupted]);
    signal.throwIfAborted();
    clearTimeout(timer);
    live = true;
    progress();
    timer = setTimeout(checkMedia, MEDIA_TIMEOUT_MS);
    return { ...handle, stop: () => stopping ??= stop() };
  } catch (error) {
    controller.abort(error);
    throw error;
  }
}

function closeCode(reason: unknown) {
  if (reason instanceof MediaFailure && reason.code === 'moqProtocol') return WT_ALPN_ERROR;
  const cause = reason instanceof MediaFailure ? reason.cause : reason;
  if (reason instanceof MediaFailure && reason.code === 'trackUnexpected') return Close.unexpectedMessage;
  return cause instanceof MoqWireError ? cause.code : 0;
}

export function moqTransportIssue(): MediaIssue | undefined {
  if (typeof globalThis.WebTransport !== 'function') return 'webTransportUnsupported';
}

async function connectMoqSession(httpBaseUrl: string, signal: AbortSignal, fail: Fail, incoming?: IncomingMedia) {
  const issue = moqTransportIssue();
  if (issue) throw new MediaFailure(issue);
  const WTCtor = globalThis.WebTransport as unknown as WebTransportCtor;

  if (!validHttpBase(httpBaseUrl)) throw new MediaFailure('invalidHttpBase');
  const { targets, activeTargetId, managementToken } = useStudioStore.getState();
  const target = targets.find((entry) => entry.id === activeTargetId) ?? targets[0];
  const { api, host } = moqDiscovery(httpBaseUrl, target, managementToken);
  for (let attempt = 0; ; attempt++) {
    const info = await api.fetchMoqEndpoint(signal).catch((cause) => {
      signal.throwIfAborted();
      if (cause instanceof HttpError) throw MediaFailure.http('moqUnavailable', cause.status, { cause });
      throw new MediaFailure('moqUnavailable', { cause });
    });
    const endpoint = resolveMoqEndpoint(host, info);
    signal.throwIfAborted();
    if (!endpoint) throw new MediaFailure('moqUnavailable');
    const hashes = endpoint.hashes.map((hash) => ({
      algorithm: 'sha-256' as const,
      value: hexToBytes(hash) as BufferSource,
    }));
    let wt: WebTransportSession;
    try {
      wt = new WTCtor(endpoint.url.href, {
        protocols: [APPLICATION_PROTOCOL],
        requireUnreliable: true,
        ...(hashes.length ? { serverCertificateHashes: hashes } : {}),
      });
    } catch (cause) {
      throw new MediaFailure('moqTransport', { cause });
    }
    // A peer can close during CONNECT, before the WebTransport ready promise
    // settles. Never use the peer's free-form close reason as a UI message.
    const closed = wt.closed.then(
      info => new MediaFailure(info?.closeCode === WT_ALPN_ERROR ? 'moqProtocol' : 'moqClosed'),
      cause => new MediaFailure('moqClosed', { cause }),
    );
    const abort = () => wt.close({ closeCode: closeCode(signal.reason), reason: 'session stopped' });
    signal.addEventListener('abort', abort, { once: true });
    let ready = false;
    try {
      signal.throwIfAborted();
      const earlyClose = await Promise.race([wt.ready, closed]);
      signal.throwIfAborted();
      if (earlyClose) {
        if (earlyClose.code === 'moqProtocol') throw earlyClose;
        throw new MediaFailure('moqTransport', { cause: earlyClose.cause });
      }
      ready = true;
      if (wt.protocol !== APPLICATION_PROTOCOL) throw new MediaFailure('moqProtocol');
      void closed.then(error => fail(error.code, error));
      const connection = new MoqConnection(wt, signal, fail, incoming);
      await connection.initialize();
      return connection;
    } catch (error) {
      signal.removeEventListener('abort', abort);
      if (!signal.aborted) wt.close({ closeCode: closeCode(error), reason: 'handshake failed' });
      // Only rediscover before sending application data. A new snapshot may
      // contain the next pin after certificate rotation.
      signal.throwIfAborted();
      if (ready || attempt > 0 || (error instanceof MediaFailure && error.code === 'moqProtocol')) {
        throw MediaFailure.from(ready ? 'moqHandshake' : 'moqTransport', error);
      }
    }
  }
}
