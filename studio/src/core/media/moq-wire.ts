/**
 * Zero-dependency browser wire codec for IETF MOQT (`draft-ietf-moq-transport` main branch),
 * MSF Catalog (`draft-ietf-moq-msf`), and LOC Container (`draft-ietf-moq-loc`),
 * byte-for-byte aligned with YAMS `formats/moq`.
 */

import { moqDiscovery } from '../api-client.ts';
import { HttpError } from '../request-error.ts';
import { useStudioStore } from '../store.ts';
import { MediaFailure, type MediaIssue } from './media-error.ts';
import { resolveMoqEndpoint, validHttpBase } from './media-request.ts';

export const MSG_SUBSCRIBE = 0x03;
export const MSG_SUBSCRIBE_OK = 0x04;
export const MSG_REQUEST_ERROR = 0x05;
export const MSG_PUBLISH_NAMESPACE = 0x06;
export const MSG_REQUEST_OK = 0x07;
export const MSG_PUBLISH = 0x1d;
export const MSG_PUBLISH_OK = 0x1e;
export const MSG_SETUP = 0x2f00;
export const TRACK_DOES_NOT_EXIST = 0x04n;

export const LOC_PROP_TIMESCALE = 0x08;
export const LOC_PROP_VIDEO_FRAME_MARKING = 0x09;
export const LOC_PROP_VIDEO_CONFIG = 0x0d;
export const LOC_PROP_AUDIO_CONFIG = 0x0f;
export const LOC_PROP_TIMESTAMP = 0x10;
export const LOC_MICROSECOND_TIMESCALE = 1_000_000;

export interface MsfTrackDescriptor {
  namespace?: string[];
  name: string;
  packaging: 'loc' | 'cmaf' | string;
  role?: 'video' | 'audio' | string;
  isLive: boolean;
  streamMapping?: 'group' | 'object' | 'datagram';
  codec?: string;
  width?: number;
  height?: number;
  framerate?: number;
  bitrate?: number;
  timescale?: number;
  samplerate?: number;
  channelConfig?: string;
  initData?: string;
  renderGroup?: number;
}

export interface MsfCatalogSnapshot {
  version: number;
  isComplete?: boolean;
  tracks: MsfTrackDescriptor[];
}

export interface WebTransportBidiStream {
  readable: ReadableStream<Uint8Array>;
  writable: WritableStream<Uint8Array>;
}

export interface WebTransportSession {
  ready: Promise<void>;
  closed: Promise<unknown>;
  close: (closeInfo?: { closeCode?: number; reason?: string }) => void;
  createBidirectionalStream: () => Promise<WebTransportBidiStream>;
  createUnidirectionalStream: () => Promise<WritableStream<Uint8Array>>;
  incomingBidirectionalStreams: ReadableStream<WebTransportBidiStream>;
  incomingUnidirectionalStreams: ReadableStream<ReadableStream<Uint8Array>>;
}

type WebTransportCtor = new (
  url: string,
  options?: {
    serverCertificateHashes?: Array<{ algorithm: 'sha-256'; value: BufferSource }>;
  },
) => WebTransportSession;

export function encodeVarInt(value: number | bigint): Uint8Array {
  const v = BigInt(value);
  if (v < 0n || v > 0x3fff_ffff_ffff_ffffn) {
    throw new RangeError(`QUIC VarInt out of 62-bit range: ${v}`);
  }
  if (v < 64n) {
    return new Uint8Array([Number(v)]);
  }
  if (v < 16384n) {
    const n = Number(v) | 0x4000;
    return new Uint8Array([(n >> 8) & 0xff, n & 0xff]);
  }
  if (v < 1073741824n) {
    const n = Number(v) | 0x8000_0000;
    return new Uint8Array([(n >>> 24) & 0xff, (n >>> 16) & 0xff, (n >>> 8) & 0xff, n & 0xff]);
  }
  const out = new Uint8Array(8);
  const hi = Number((v >> 32n) & 0x3fff_ffffn) | 0xc000_0000;
  const lo = Number(v & 0xffff_ffffn);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, hi >>> 0, false);
  dv.setUint32(4, lo >>> 0, false);
  return out;
}

export function tryDecodeVarInt(
  buf: Uint8Array,
  offset = 0,
): { value: bigint; bytesRead: number } | null {
  if (offset >= buf.length) return null;
  const first = buf[offset];
  const len = 1 << (first >> 6);
  if (offset + len > buf.length) return null;
  let val = BigInt(first & 0x3f);
  for (let i = 1; i < len; i++) {
    val = (val << 8n) | BigInt(buf[offset + i]);
  }
  return { value: val, bytesRead: len };
}

export function concatBytes(...chunks: Uint8Array[]): Uint8Array {
  let total = 0;
  for (const c of chunks) total += c.length;
  const out = new Uint8Array(total);
  let pos = 0;
  for (const c of chunks) {
    out.set(c, pos);
    pos += c.length;
  }
  return out;
}

const utf8Enc = new TextEncoder();
const utf8Dec = new TextDecoder();

export function encodeVarIntBytes(bytes: Uint8Array): Uint8Array {
  return concatBytes(encodeVarInt(bytes.length), bytes);
}

export function encodeVarIntString(s: string): Uint8Array {
  return encodeVarIntBytes(utf8Enc.encode(s));
}

export interface KvpEntry {
  key: number;
  varint?: bigint | number;
  bytes?: Uint8Array;
}

export function encodeDeltaKvps(entries: KvpEntry[], withCountPrefix: boolean): Uint8Array {
  const sorted = [...entries].sort((a, b) => a.key - b.key);
  const parts: Uint8Array[] = [];
  if (withCountPrefix) {
    parts.push(encodeVarInt(sorted.length));
  }
  let prev = 0;
  for (const e of sorted) {
    const delta = e.key - prev;
    prev = e.key;
    parts.push(encodeVarInt(delta));
    if (e.key % 2 === 0) {
      parts.push(encodeVarInt(e.varint ?? 0));
    } else {
      parts.push(encodeVarIntBytes(e.bytes ?? new Uint8Array(0)));
    }
  }
  return concatBytes(...parts);
}

export function decodeDeltaKvps(buf: Uint8Array): Map<number, bigint | Uint8Array> {
  const out = new Map<number, bigint | Uint8Array>();
  let pos = 0;
  let prevKey = 0n;
  while (pos < buf.length) {
    const d = tryDecodeVarInt(buf, pos);
    if (!d) break;
    pos += d.bytesRead;
    const key = prevKey + d.value;
    prevKey = key;
    const kNum = Number(key);
    if ((key & 1n) === 0n) {
      const v = tryDecodeVarInt(buf, pos);
      if (!v) break;
      pos += v.bytesRead;
      out.set(kNum, v.value);
    } else {
      const lenVi = tryDecodeVarInt(buf, pos);
      if (!lenVi) break;
      pos += lenVi.bytesRead;
      const bLen = Number(lenVi.value);
      if (pos + bLen > buf.length) break;
      out.set(kNum, buf.slice(pos, pos + bLen));
      pos += bLen;
    }
  }
  return out;
}

export function encodeFramedControlMessage(msgType: number, payload: Uint8Array): Uint8Array {
  const typeBytes = encodeVarInt(msgType);
  const lenBytes = new Uint8Array([(payload.length >> 8) & 0xff, payload.length & 0xff]);
  return concatBytes(typeBytes, lenBytes, payload);
}

export function encodeSetupMessage(path: string): Uint8Array {
  const payload = encodeDeltaKvps(
    [
      { key: 0x01, bytes: utf8Enc.encode(path) },
      { key: 0x02, varint: 128 },
      { key: 0x07, bytes: utf8Enc.encode('yams-studio-web/0.1.0') },
    ],
    false,
  );
  return encodeFramedControlMessage(MSG_SETUP, payload);
}

export function encodeNamespace(segments: string[]): Uint8Array {
  return concatBytes(
    encodeVarInt(segments.length),
    ...segments.map((seg) => encodeVarIntString(seg)),
  );
}

export function encodeFullTrackName(namespace: string[], trackName: string): Uint8Array {
  return concatBytes(encodeNamespace(namespace), encodeVarIntString(trackName));
}

export function encodePublishRequest(opts: {
  requestId: number;
  namespace: string[];
  trackName: string;
  trackAlias: number;
}): Uint8Array {
  const body = concatBytes(
    encodeVarInt(opts.requestId),
    encodeFullTrackName(opts.namespace, opts.trackName),
    encodeVarInt(opts.trackAlias),
    encodeVarInt(0x01), // GroupOrder::Ascending
    new Uint8Array([0, 1]), // content_exists = 0, forward = 1
    encodeVarInt(0), // 0 parameters
  );
  return encodeFramedControlMessage(MSG_PUBLISH, body);
}

export function encodeSubscribeRequest(opts: {
  requestId: number;
  namespace: string[];
  trackName: string;
  priority?: number;
}): Uint8Array {
  const filterBytes = encodeVarInt(0x02); // SubscriptionFilter::LatestObject
  const params = encodeDeltaKvps(
    [
      { key: 0x20, varint: opts.priority ?? 32 },
      { key: 0x21, bytes: filterBytes },
    ],
    true,
  );
  const body = concatBytes(
    encodeVarInt(opts.requestId),
    encodeFullTrackName(opts.namespace, opts.trackName),
    params,
  );
  return encodeFramedControlMessage(MSG_SUBSCRIBE, body);
}

export function encodeSubgroupHeader(opts: {
  trackAlias: number;
  groupId: number;
  priority: number;
  hasProperties: boolean;
  endOfGroupOnFin: boolean;
}): Uint8Array {
  let flags = 0x10; // SUBGROUP_MARKER, SubgroupIdMode = Zero (0b00)
  if (opts.hasProperties) flags |= 0x01;
  if (opts.endOfGroupOnFin) flags |= 0x08;
  return concatBytes(
    encodeVarInt(flags),
    encodeVarInt(opts.trackAlias),
    encodeVarInt(opts.groupId),
    new Uint8Array([opts.priority & 0xff]),
  );
}

export function encodeSubgroupObject(opts: {
  objectIdDelta: number;
  hasProperties: boolean;
  properties: KvpEntry[];
  payload: Uint8Array;
}): Uint8Array {
  const parts: Uint8Array[] = [encodeVarInt(opts.objectIdDelta)];
  if (opts.hasProperties) {
    const propBody = opts.properties.length > 0 ? encodeDeltaKvps(opts.properties, false) : new Uint8Array(0);
    parts.push(encodeVarIntBytes(propBody));
  }
  parts.push(encodeVarInt(opts.payload.length));
  if (opts.payload.length === 0) {
    parts.push(encodeVarInt(0)); // ObjectStatus::Normal
  } else {
    parts.push(opts.payload);
  }
  return concatBytes(...parts);
}

/** Incremental stream reader supporting MOQT control frames & Subgroup object streams. */
export class MoqStreamReader {
  private reader: ReadableStreamDefaultReader<Uint8Array>;
  private buf: Uint8Array = new Uint8Array(0);
  private eof = false;

  constructor(readable: ReadableStream<Uint8Array>) {
    this.reader = readable.getReader();
  }

  async readControlFrame(): Promise<{ msgType: number; payload: Uint8Array } | null> {
    for (;;) {
      const tVi = tryDecodeVarInt(this.buf, 0);
      if (tVi && this.buf.length >= tVi.bytesRead + 2) {
        const len = (this.buf[tVi.bytesRead] << 8) | this.buf[tVi.bytesRead + 1];
        const total = tVi.bytesRead + 2 + len;
        if (this.buf.length >= total) {
          const payload = this.buf.slice(tVi.bytesRead + 2, total);
          this.buf = this.buf.slice(total);
          return { msgType: Number(tVi.value), payload };
        }
      }
      if (this.eof) return null;
      if (!(await this.pullMore())) return null;
    }
  }

  async readSubgroupHeader(): Promise<{
    trackAlias: number;
    groupId: number;
    hasProperties: boolean;
  } | null> {
    for (;;) {
      let pos = 0;
      const flagsVi = tryDecodeVarInt(this.buf, pos);
      if (flagsVi) {
        pos += flagsVi.bytesRead;
        const flags = Number(flagsVi.value);
        const aliasVi = tryDecodeVarInt(this.buf, pos);
        if (aliasVi) {
          pos += aliasVi.bytesRead;
          const groupVi = tryDecodeVarInt(this.buf, pos);
          if (groupVi) {
            pos += groupVi.bytesRead;
            const subMode = (flags & 0x06) >> 1;
            let ok = true;
            if (subMode === 0x02) {
              const subVi = tryDecodeVarInt(this.buf, pos);
              if (!subVi) ok = false;
              else pos += subVi.bytesRead;
            }
            const hasPrio = (flags & 0x20) === 0;
            if (ok && (!hasPrio || pos + 1 <= this.buf.length)) {
              if (hasPrio) pos += 1;
              this.buf = this.buf.slice(pos);
              return {
                trackAlias: Number(aliasVi.value),
                groupId: Number(groupVi.value),
                hasProperties: (flags & 0x01) !== 0,
              };
            }
          }
        }
      }
      if (this.eof) return null;
      if (!(await this.pullMore())) return null;
    }
  }

  async readSubgroupObject(hasProperties: boolean): Promise<{
    objectIdDelta: number;
    timestampUs: number | null;
    timescale: number;
    isKeyFrame: boolean;
    payload: Uint8Array;
  } | null> {
    for (;;) {
      let pos = 0;
      const deltaVi = tryDecodeVarInt(this.buf, pos);
      if (deltaVi) {
        pos += deltaVi.bytesRead;
        let propSlice: Uint8Array | null = null;
        let ok = true;
        if (hasProperties) {
          const propLenVi = tryDecodeVarInt(this.buf, pos);
          if (!propLenVi) {
            ok = false;
          } else {
            pos += propLenVi.bytesRead;
            const pLen = Number(propLenVi.value);
            if (pos + pLen > this.buf.length) {
              ok = false;
            } else {
              propSlice = this.buf.slice(pos, pos + pLen);
              pos += pLen;
            }
          }
        }
        if (ok) {
          const payLenVi = tryDecodeVarInt(this.buf, pos);
          if (payLenVi) {
            pos += payLenVi.bytesRead;
            const payLen = Number(payLenVi.value);
            if (payLen === 0) {
              const stVi = tryDecodeVarInt(this.buf, pos);
              if (stVi) {
                pos += stVi.bytesRead;
                this.buf = this.buf.slice(pos);
                return {
                  objectIdDelta: Number(deltaVi.value),
                  timestampUs: null,
                  timescale: LOC_MICROSECOND_TIMESCALE,
                  isKeyFrame: false,
                  payload: new Uint8Array(0),
                };
              }
            } else if (pos + payLen <= this.buf.length) {
              const payload = this.buf.slice(pos, pos + payLen);
              pos += payLen;
              this.buf = this.buf.slice(pos);

              let timestampUs: number | null = null;
              let timescale = LOC_MICROSECOND_TIMESCALE;
              let isKeyFrame = false;
              if (propSlice && propSlice.length > 0) {
                const kvps = decodeDeltaKvps(propSlice);
                const tsScale = kvps.get(LOC_PROP_TIMESCALE);
                if (typeof tsScale === 'bigint' && tsScale > 0n) {
                  timescale = Number(tsScale);
                }
                const tsRaw = kvps.get(LOC_PROP_TIMESTAMP);
                if (typeof tsRaw === 'bigint') {
                  timestampUs = Math.round((Number(tsRaw) * 1_000_000) / timescale);
                }
                const marking = kvps.get(LOC_PROP_VIDEO_FRAME_MARKING);
                if (marking instanceof Uint8Array && marking.length >= 1) {
                  isKeyFrame = (marking[0] & 0x20) !== 0;
                }
              }

              return {
                objectIdDelta: Number(deltaVi.value),
                timestampUs,
                timescale,
                isKeyFrame,
                payload,
              };
            }
          }
        }
      }
      if (this.eof) return null;
      if (!(await this.pullMore())) return null;
    }
  }

  async cancel(): Promise<void> {
    try {
      await this.reader.cancel();
    } catch {
      // ignore
    }
  }

  private async pullMore(): Promise<boolean> {
    const { value, done } = await this.reader.read();
    if (done) {
      this.eof = true;
      return false;
    }
    if (value && value.length > 0) {
      this.buf = this.buf.length === 0 ? value : concatBytes(this.buf, value);
      return true;
    }
    return true;
  }
}

export function hexToBytes(hex: string): Uint8Array {
  const clean = hex.replace(/[^0-9a-fA-F]/g, '');
  const out = new Uint8Array(clean.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

export function bytesToBase64(bytes: Uint8Array): string {
  let bin = '';
  for (let i = 0; i < bytes.length; i++) {
    bin += String.fromCharCode(bytes[i]);
  }
  return btoa(bin);
}

export function base64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64.trim());
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) {
    out[i] = bin.charCodeAt(i);
  }
  return out;
}

export function decodeUtf8(bytes: Uint8Array): string {
  return utf8Dec.decode(bytes);
}

export function encodeUtf8(s: string): Uint8Array {
  return utf8Enc.encode(s);
}

export interface MoqSession {
  signal: AbortSignal;
  connect: () => Promise<WebTransportSession>;
  progress: () => void;
  fail: (code: MediaIssue, cause?: unknown) => void;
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
  const fail = (code: MediaIssue, cause?: unknown) => {
    if (signal.aborted) return;
    const error = new MediaFailure(code, { cause });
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
  const connect = async () => {
    signal.throwIfAborted();
    const wt = await connectMoqSession(opts.httpBaseUrl, signal);
    void wt.closed.then(() => fail('moqClosed'), (cause) => fail('moqClosed', cause));
    signal.throwIfAborted();
    return wt;
  };
  const progress = () => { lastMedia = performance.now(); };
  try {
    const handle = await Promise.race([prepare({ signal, connect, progress, fail }), interrupted]);
    signal.throwIfAborted();
    clearTimeout(timer);
    live = true;
    progress();
    timer = setTimeout(checkMedia, MEDIA_TIMEOUT_MS);
    return { ...handle, stop: async () => { controller.abort(); } };
  } catch (error) {
    controller.abort();
    throw error;
  }
}

async function exchangeControl(wt: WebTransportSession, signal: AbortSignal, request: Uint8Array) {
  signal.throwIfAborted();
  const stream = await wt.createBidirectionalStream();
  signal.throwIfAborted();
  const writer = stream.writable.getWriter();
  try {
    await writer.write(request);
  } finally {
    writer.releaseLock();
  }
  signal.throwIfAborted();
  const reader = new MoqStreamReader(stream.readable);
  const cancel = () => { void reader.cancel(); };
  signal.addEventListener('abort', cancel, { once: true });
  try {
    const response = await reader.readControlFrame();
    signal.throwIfAborted();
    return response;
  } finally {
    signal.removeEventListener('abort', cancel);
  }
}

export async function requestMoqTrack(
  wt: WebTransportSession, signal: AbortSignal, requestId: number, request: Uint8Array,
) {
  const response = await exchangeControl(wt, signal, request);
  signal.throwIfAborted();
  if (!response) return null;
  const id = tryDecodeVarInt(response.payload);
  if (!id || id.value !== BigInt(requestId)) throw new MediaFailure('moqRequestId');
  return { msgType: response.msgType, payload: response.payload.subarray(id.bytesRead) };
}

async function connectMoqSession(httpBaseUrl: string, signal: AbortSignal) {
  const WTCtor = (globalThis as unknown as { WebTransport?: WebTransportCtor }).WebTransport;
  if (!WTCtor) {
    throw new MediaFailure('webTransportUnsupported');
  }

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
    const wt = new WTCtor(endpoint.url.href, hashes.length ? { serverCertificateHashes: hashes } : undefined);
    void wt.closed.catch(() => {});
    const abort = () => wt.close({ closeCode: 0, reason: 'session stopped' });
    signal.addEventListener('abort', abort, { once: true });
    let ready = false;
    try {
      signal.throwIfAborted();
      await wt.ready;
      signal.throwIfAborted();
      ready = true;
      const setup = await exchangeControl(wt, signal, encodeSetupMessage(endpoint.url.pathname));
      if (setup?.msgType !== MSG_SETUP) throw new MediaFailure('moqHandshake');
      return wt;
    } catch (error) {
      signal.removeEventListener('abort', abort);
      if (!signal.aborted) wt.close({ closeCode: 3, reason: 'handshake failed' });
      // Only rediscover before sending application data. A new snapshot may
      // contain the next pin after certificate rotation.
      if (ready || attempt > 0 || signal.aborted) throw error;
    }
  }
}
