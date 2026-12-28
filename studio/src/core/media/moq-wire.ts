/** Immutable IETF draft-ietf-moq-transport-23. WT handles HTTP/3 and QUIC framing. */
export const MSG_REQUEST_UPDATE = 0x02;
export const MSG_SUBSCRIBE = 0x03;
export const MSG_SUBSCRIBE_OK = 0x04;
export const MSG_REQUEST_ERROR = 0x05;
export const MSG_REQUEST_OK = 0x07;
export const MSG_PUBLISH_DONE = 0x0b;
export const MSG_GOAWAY = 0x10;
export const MSG_PUBLISH = 0x1d;
export const MSG_PUBLISH_STATE_NOTIFY = 0x22;
export const MSG_SETUP = 0x2f00;
export const TRACK_DOES_NOT_EXIST = 0x10n;
const FETCH_HEADER = 0x05;
const PADDING_STREAM = 0x132b3e28;
const PADDING_DATAGRAM = 0x132b3e29;

const EXPIRES = 0x08;
const LARGEST_OBJECT = 0x09;
const PAUSED = 0x11;
const DYNAMIC_GROUPS = 0x30;
const NEW_GROUP_REQUEST = 0x32;
const SUBSCRIBER_PRIORITY = 0x20;
const LOCATION_FILTER = 0x21;
const GROUP_ORDER = 0x22;
const FILL_PARAMETERS = 0x23;
const NEXT_OBJECT = 0x05;
const RELATIVE_START = 0x01;
const ASCENDING = 0x01;
const AUTHORIZATION_TOKEN = 0x03n;
const TokenOperation = { delete: 0n, register: 1n, useAlias: 2n, useValue: 3n } as const;
const IMPLEMENTATION = 0x07;
const MAX_CONTROL_MESSAGE_SIZE = 0x09;
export const OBJECT_TIMEOUT = 0x02n;
export const SUBGROUP_TIMEOUT = 0x06n;
const MAX_CACHE_DURATION = 0x04n;
const IMMUTABLE_PROPERTIES = 0x0bn;
const DEFAULT_PRIORITY = 0x0en;
const DEFAULT_ORDER = 0x22n;
const MAX_CONTROL_BYTES = 65535;
export const MAX_U64 = 0xffff_ffff_ffff_ffffn;
export const MAX_OBJECT_BYTES = 16 * 1024 * 1024;
export const LOC_PROP_TIMESCALE = 0x08;
export const LOC_PROP_VIDEO_FRAME_MARKING = 0x09;
export const LOC_PROP_VIDEO_CONFIG = 0x0d;
export const LOC_PROP_AUDIO_CONFIG = 0x0f;
export const LOC_PROP_TIMESTAMP = 0x10;
export const LOC_MICROSECOND_TIMESCALE = 1_000_000;
export const MSF_COMPRESSION = 0x78n;

// MOQT §12.2. The session owner maps local parse failures to WT close codes.
export const Close = {
  invalidRequestId: 0x04, duplicateAlias: 0x05, malformedKvp: 0x06,
  path: 0x08, malformedAuthToken: 0x16, unknownAuthTokenAlias: 0x17, authority: 0x19,
  invalidHeader: 0x200, malformedObject: 0x201, invalidStatus: 0x202, truncatedObject: 0x203,
  malformedMessage: 0x300, invalidField: 0x301, unexpectedMessage: 0x303, roleViolation: 0x304,
  invalidParameter: 0x305, closedControlStream: 0x306, overflow: 0x400, length: 0x401,
} as const;

export class MoqWireError extends RangeError {
  readonly code: number;
  constructor(code: number, message: string, options?: ErrorOptions) {
    super(message, options);
    this.code = code;
  }
}

/** Leading-one length prefix, with a ninth octet for the full u64 range. */
export function encodeVi64(value: number | bigint): Uint8Array {
  if (typeof value === 'number' && !Number.isSafeInteger(value)) throw new RangeError('Inexact vi64');
  let v = BigInt(value);
  if (v < 0n || v > 0xffff_ffff_ffff_ffffn) throw new RangeError('Invalid vi64');
  let width = 1;
  while (width < 9 && v >= 1n << BigInt(width * 7)) width++;
  const out = new Uint8Array(width);
  for (let i = width - 1; i >= 0; i--) {
    out[i] = Number(v & 0xffn);
    v >>= 8n;
  }
  out[0] |= (0xff << (9 - width)) & 0xff;
  return out;
}

function vi64Width(first: number): number {
  let width = 1;
  for (let bit = 0x80; first & bit; bit >>= 1) width++;
  return width;
}

export function tryDecodeVi64(buf: Uint8Array, offset = 0): { value: bigint; bytesRead: number } | null {
  if (offset >= buf.length) return null;
  const first = buf[offset];
  const width = vi64Width(first);
  if (offset + width > buf.length) return null;
  let value = BigInt(first & (0xff >>> width));
  for (let i = 1; i < width; i++) value = (value << 8n) | BigInt(buf[offset + i]);
  return { value, bytesRead: width };
}

function safeNumber(value: bigint): number {
  if (value > BigInt(Number.MAX_SAFE_INTEGER)) throw new RangeError('MoQ value exceeds JS precision');
  return Number(value);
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
const utf8Dec = new TextDecoder('utf-8', { fatal: true });

function vi64Bytes(bytes: Uint8Array): Uint8Array {
  return concatBytes(encodeVi64(bytes.length), bytes);
}

function checkedU64(value: bigint) {
  if (value > MAX_U64 || value < 0n) throw new MoqWireError(Close.overflow, 'MoQ delta overflow');
  return value;
}

function bounded(value: bigint, max: number) {
  if (value > BigInt(max)) throw new MoqWireError(Close.length, 'MoQ length exceeds limit');
  return Number(value);
}

function priority(value: number) {
  if (!Number.isInteger(value) || value < 0 || value > 255) throw new RangeError('Invalid MoQ priority');
  return Uint8Array.of(value);
}

/** A length-bounded view. Never use bytes from the following frame to finish a field. */
class Cursor {
  private readonly bytes: Uint8Array;
  private readonly error: number;
  private pos = 0;
  constructor(bytes: Uint8Array, error: number = Close.malformedMessage) {
    this.bytes = bytes;
    this.error = error;
  }
  get remaining() { return this.bytes.length - this.pos; }
  number() { return safeNumber(this.vi64()); }
  vi64() {
    const decoded = tryDecodeVi64(this.bytes, this.pos);
    if (!decoded) throw new MoqWireError(this.error, 'Missing MoQ integer');
    this.pos += decoded.bytesRead;
    return decoded.value;
  }
  take(count: number) {
    if (this.remaining < count) throw new MoqWireError(this.error, 'Truncated MoQ field');
    const start = this.pos;
    this.pos += count;
    return this.bytes.subarray(start, this.pos);
  }
  octet() { return this.take(1)[0]; }
  block(max: number) { return this.take(bounded(this.vi64(), max)); }
  finish() {
    if (this.remaining) throw new MoqWireError(this.error, 'Trailing MoQ data');
  }
}

export type KvpEntry = { key: number; varint: bigint | number } | { key: number; bytes: Uint8Array };
export type Properties = ReadonlyMap<bigint, bigint | Uint8Array>;

function encodeDeltaKvps(entries: KvpEntry[]): Uint8Array {
  if (entries.length > 128) throw new RangeError('Too many MoQ key-value pairs');
  const sorted = [...entries].sort((a, b) => a.key - b.key);
  const parts: Uint8Array[] = [];
  let prev = 0;
  for (const entry of sorted) {
    parts.push(encodeVi64(entry.key - prev));
    prev = entry.key;
    if ('varint' in entry) {
      if (entry.key % 2 !== 0) throw new RangeError('Octet string required');
      parts.push(encodeVi64(entry.varint));
    } else {
      if (entry.key % 2 !== 1) throw new RangeError('Integer required');
      if (entry.bytes.length > 0xffff) throw new RangeError('MoQ property is too long');
      parts.push(vi64Bytes(entry.bytes));
    }
  }
  return concatBytes(...parts);
}

// §8.3 is shared by SETUP, Error Details and Properties. Message Parameters
// have no parity-based length and are decoded separately for each message.
function* pairs(bytes: Uint8Array) {
  const cursor = new Cursor(bytes, Close.malformedKvp);
  let key = 0n;
  while (cursor.remaining) {
    key = checkedU64(key + cursor.vi64());
    const value = key & 1n ? cursor.block(0xffff) : cursor.vi64();
    yield { key, value };
  }
}

const trackProperties = new Set([MAX_CACHE_DURATION, DEFAULT_PRIORITY, DEFAULT_ORDER, BigInt(DYNAMIC_GROUPS)]);
const commonProperties = new Set([
  OBJECT_TIMEOUT, SUBGROUP_TIMEOUT, MSF_COMPRESSION, BigInt(LOC_PROP_TIMESCALE), BigInt(LOC_PROP_TIMESTAMP),
  BigInt(LOC_PROP_VIDEO_FRAME_MARKING), BigInt(LOC_PROP_VIDEO_CONFIG), BigInt(LOC_PROP_AUDIO_CONFIG),
]);

function properties(bytes: Uint8Array, scope: 'object' | 'track' = 'object'): Properties {
  let immutablePresent = false;
  const result = new Map<bigint, bigint | Uint8Array>();
  const read = (body: Uint8Array, immutable: boolean) => {
    for (const { key, value } of pairs(body)) {
      if (key === IMMUTABLE_PROPERTIES) {
        if (immutable || immutablePresent || !(value instanceof Uint8Array)) {
          throw new MoqWireError(Close.malformedKvp, 'Nested or duplicate immutable properties');
        }
        immutablePresent = true;
        read(value, true);
        continue;
      }
      if (key >= 0x4000n && key <= 0x7fffn && (key - 0x9dn) % 0x7fn !== 0n) {
        throw new MoqWireError(Close.invalidField, 'Unsupported mandatory track property');
      }
      // §8.4 unknown properties can repeat. Store only supported properties.
      if (trackProperties.has(key)) {
        if (scope !== 'track' || typeof value !== 'bigint' ||
            (key === DEFAULT_PRIORITY && value > 255n) ||
            (key === DEFAULT_ORDER && value !== 1n && value !== 2n) ||
            (key === BigInt(DYNAMIC_GROUPS) && value > 1n)) {
          throw new MoqWireError(Close.malformedKvp, 'Invalid MoQ track property');
        }
      } else if (!commonProperties.has(key)) continue;
      if (result.has(key)) throw new MoqWireError(Close.malformedKvp, 'Duplicate media property');
      if (key === BigInt(LOC_PROP_TIMESCALE) && value === 0n) throw new MoqWireError(Close.malformedKvp, 'Invalid LOC timescale');
      if (key === BigInt(LOC_PROP_VIDEO_FRAME_MARKING) &&
          (!(value instanceof Uint8Array) || !value.length || value.length > 4)) {
        throw new MoqWireError(Close.malformedKvp, 'Invalid LOC frame marking');
      }
      result.set(key, value);
    }
  };
  read(bytes, false);
  return result;
}

export function encodeFramedControlMessage(msgType: number, payload: Uint8Array): Uint8Array {
  if (payload.length > MAX_CONTROL_BYTES) throw new MoqWireError(Close.length, 'MoQ control message is too long');
  return concatBytes(encodeVi64(msgType), vi64Bytes(payload));
}

export function encodeSetupMessage(): Uint8Array {
  // §9.1.1/2: CONNECT already carries PATH and AUTHORITY on WebTransport.
  return encodeFramedControlMessage(MSG_SETUP, encodeDeltaKvps([
    { key: IMPLEMENTATION, bytes: utf8Enc.encode('yams-studio-web/0.1.0') },
  ]));
}

// §8.9 and §9.1.4. Studio advertises the default zero-byte alias cache.
// A registration in SETUP acts as USE_VALUE. No token bytes are retained.
function validateSetupToken(value: Uint8Array | bigint) {
  if (!(value instanceof Uint8Array)) throw new MoqWireError(Close.malformedAuthToken, 'Invalid token field');
  const token = new Cursor(value, Close.malformedAuthToken);
  const op = token.vi64();
  if (op === TokenOperation.delete || op === TokenOperation.useAlias) {
    token.vi64();
    token.finish();
    throw new MoqWireError(Close.unknownAuthTokenAlias, 'Unregistered token alias');
  }
  if (op === TokenOperation.register) token.vi64();
  else if (op !== TokenOperation.useValue) throw new MoqWireError(Close.malformedAuthToken, 'Invalid token operation');
  token.vi64(); // Token Type. The remaining bytes are an opaque Token Value.
}

export function validateServerSetup(body: Uint8Array) {
  const seen = new Set<bigint>();
  for (const { key, value } of pairs(body)) {
    if (key === 1n) throw new MoqWireError(Close.path, 'SETUP cannot carry PATH on WT');
    if (key === 5n) throw new MoqWireError(Close.authority, 'SETUP cannot carry AUTHORITY on WT');
    if (key === AUTHORIZATION_TOKEN) {
      validateSetupToken(value);
      continue;
    }
    if (key < 4n || key > 9n) continue; // Ignore unknown options, including duplicates.
    if (seen.has(key)) throw new MoqWireError(Close.malformedKvp, 'Repeated SETUP option');
    seen.add(key);
    if (key === BigInt(MAX_CONTROL_MESSAGE_SIZE)) {
      // The published draft-23 uses the odd codepoint 0x09, with a vi64 inside the octet string.
      if (!(value instanceof Uint8Array)) throw new MoqWireError(Close.malformedKvp, 'Expected SETUP size');
      const size = new Cursor(value, Close.malformedKvp);
      if (size.vi64() < BigInt(MAX_CONTROL_BYTES)) throw new MoqWireError(Close.malformedKvp, 'Invalid SETUP size');
      size.finish();
    }
  }
}

export function encodeFullTrackName(namespace: string[], trackName: string): Uint8Array {
  if (namespace.length > 32) throw new RangeError('Too many MoQ namespace fields');
  const fields = [...namespace, trackName].map(s => {
    if (/[\uD800-\uDFFF]/u.test(s)) throw new RangeError('Invalid Unicode in track name');
    return utf8Enc.encode(s);
  });
  if (fields.some(field => !field.length) || fields.reduce((n, field) => n + field.length, 0) > 4096) {
    throw new RangeError('Invalid MoQ track name');
  }
  return concatBytes(encodeVi64(namespace.length), ...fields.map(vi64Bytes));
}

export interface TrackName {
  namespace: string[];
  trackName: string;
}

export function encodePublishRequest(opts: TrackName & { requestId: number; trackAlias: number; dynamicGroups?: boolean }) {
  return encodeFramedControlMessage(MSG_PUBLISH, concatBytes(
    encodeVi64(opts.requestId), encodeFullTrackName(opts.namespace, opts.trackName),
    encodeVi64(opts.trackAlias), encodeVi64(0),
    opts.dynamicGroups ? Uint8Array.of(DYNAMIC_GROUPS, 1) : new Uint8Array(),
  ));
}

// §3.5: live begins strictly after Largest Object; request the current group
// through that point on a fill fetch stream. The nested scope restarts at type 0.
const joinCurrentGroup = Uint8Array.of(
  LOCATION_FILTER - SUBSCRIBER_PRIORITY, NEXT_OBJECT,
  GROUP_ORDER - LOCATION_FILTER, ASCENDING,
  FILL_PARAMETERS - GROUP_ORDER, 1, LOCATION_FILTER, RELATIVE_START, 1,
);
export function encodeSubscribeRequest(opts: TrackName & { requestId: number; priority: number }) {
  return encodeFramedControlMessage(MSG_SUBSCRIBE, concatBytes(
    encodeVi64(opts.requestId), encodeFullTrackName(opts.namespace, opts.trackName),
    encodeVi64(4), encodeVi64(SUBSCRIBER_PRIORITY), priority(opts.priority),
    joinCurrentGroup,
  ));
}

export interface Location { groupId: bigint; objectId: bigint }
export interface ControlFrame { msgType: number; payload: Uint8Array }

export function requestErrorCode(payload: Uint8Array) {
  const c = new Cursor(payload);
  const code = c.vi64();
  c.vi64(); // retry interval; a media request is never automatically replayed
  decodeUtf8(c.block(1024));
  for (const _ of pairs(c.take(c.remaining))) { /* validate and discard diagnostic metadata */ }
  return code;
}

function responseParameters(cursor: Cursor, allowLargest: boolean) {
  const count = cursor.vi64();
  let type = 0n;
  let largest: Location | undefined;
  for (let i = 0n; i < count; ++i) {
    const delta = cursor.vi64();
    type = checkedU64(type + delta);
    if (!delta) throw new MoqWireError(Close.invalidParameter, 'Duplicate response parameter');
    if (type === BigInt(EXPIRES)) cursor.vi64();
    else if (allowLargest && type === BigInt(LARGEST_OBJECT)) largest = { groupId: cursor.vi64(), objectId: cursor.vi64() };
    else throw new MoqWireError(Close.invalidParameter, 'Unsupported response parameter');
  }
  return largest;
}

export function decodeSubscribeOk(payload: Uint8Array) {
  const c = new Cursor(payload);
  const alias = c.vi64();
  const largest = responseParameters(c, true);
  return { alias, largest, properties: properties(c.take(c.remaining), 'track') };
}

export function validatePublishResponse(payload: Uint8Array) {
  const c = new Cursor(payload);
  responseParameters(c, false);
  if (c.remaining) throw new MoqWireError(Close.invalidField, 'Track properties in PUBLISH response');
}

export function encodeFillUpdate(requestId: number) {
  return encodeFramedControlMessage(MSG_REQUEST_UPDATE, concatBytes(
    encodeVi64(requestId),
    Uint8Array.of(2, LOCATION_FILTER, NEXT_OBJECT, FILL_PARAMETERS - LOCATION_FILTER, 1,
      LOCATION_FILTER, RELATIVE_START, 1),
  ));
}

export function decodeUpdateOk(payload: Uint8Array) {
  const c = new Cursor(payload);
  const largest = responseParameters(c, true);
  c.finish();
  return largest;
}

export function encodeUpdateOk(largest?: Location) {
  return encodeFramedControlMessage(MSG_REQUEST_OK, largest ? concatBytes(
    Uint8Array.of(1, LARGEST_OBJECT), encodeVi64(largest.groupId), encodeVi64(largest.objectId),
  ) : Uint8Array.of(0));
}

function validatePaused(c: Cursor) {
  if (c.octet() > 1) throw new MoqWireError(Close.invalidParameter, 'Invalid PAUSED value');
}

export function decodePublisherUpdate(payload: Uint8Array) {
  const c = new Cursor(payload);
  const requestId = c.vi64();
  const count = c.vi64();
  let type = 0n;
  let group: bigint | undefined;
  let supported = true;
  for (let i = 0n; i < count; ++i) {
    const delta = c.vi64();
    if (!delta && type !== AUTHORIZATION_TOKEN) throw new MoqWireError(Close.invalidParameter, 'Duplicate update parameter');
    type = checkedU64(type + delta);
    if (type === BigInt(NEW_GROUP_REQUEST)) group = c.vi64();
    else if (type === BigInt(SUBSCRIBER_PRIORITY)) c.octet();
    // An earlier unsupported parameter cannot hide a malformed PAUSED (§9.19.18).
    else if (type === OBJECT_TIMEOUT || type === SUBGROUP_TIMEOUT) {
      c.vi64();
      supported = false;
    } else if (type === AUTHORIZATION_TOKEN) {
      c.block(MAX_CONTROL_BYTES);
      supported = false;
    } else if (type === BigInt(PAUSED)) {
      validatePaused(c);
      supported = false;
    } else if ([BigInt(LOCATION_FILTER), BigInt(FILL_PARAMETERS), 0x25n, 0x26n, 0x27n, 0x28n].includes(type)) {
      return { requestId, supported: false } as const;
    } else throw new MoqWireError(Close.invalidParameter, 'Invalid subscription update');
  }
  c.finish();
  return { requestId, supported, group } as const;
}

// A limited endpoint rejects known, unsupported requests with NOT_SUPPORTED (§1.6).
const requestTypes = new Set([MSG_SUBSCRIBE, MSG_PUBLISH, 0x0d, 0x16, 0x06, 0x50, 0x51]);

export function peerRequestId(frame: ControlFrame) {
  if (!requestTypes.has(frame.msgType)) throw new MoqWireError(Close.unexpectedMessage, 'Unexpected request');
  return new Cursor(frame.payload).vi64();
}

export function notSupported() {
  return encodeFramedControlMessage(MSG_REQUEST_ERROR, Uint8Array.of(3, 0, 0));
}

export function publishDone(status: 'ended' | 'update-failed', count: number) {
  return encodeFramedControlMessage(MSG_PUBLISH_DONE, concatBytes(
    encodeVi64(status === 'ended' ? 2 : 8), encodeVi64(count), encodeVi64(0),
  ));
}

export function decodeGoaway(payload: Uint8Array) {
  const c = new Cursor(payload);
  decodeUtf8(c.block(8192)); // Never forward management credentials to a suggested migration URI.
  const timeout = c.vi64();
  c.finish();
  return timeout;
}

export function decodePublishDone(payload: Uint8Array) {
  const c = new Cursor(payload);
  const status = c.vi64();
  const streams = c.vi64();
  decodeUtf8(c.block(1024));
  c.finish();
  return { status, streams };
}

export function validateStateNotify(payload: Uint8Array) {
  const c = new Cursor(payload);
  const count = c.vi64();
  let type = 0n;
  for (let i = 0n; i < count; ++i) {
    const delta = c.vi64();
    type = checkedU64(type + delta);
    if (!delta) throw new MoqWireError(Close.invalidParameter, 'Duplicate notify parameter');
    if (type === BigInt(LARGEST_OBJECT)) { c.vi64(); c.vi64(); }
    else if (type === BigInt(PAUSED)) validatePaused(c);
    else if (type === BigInt(LOCATION_FILTER)) {
      const filter = c.vi64();
      if (filter > 5n) throw new MoqWireError(Close.invalidParameter, 'Invalid location filter');
      if (filter > 0n && filter < 5n) {
        const group = c.vi64();
        if (filter >= 2n) c.vi64();
        if (filter >= 3n) checkedU64(group + c.vi64());
        if (filter === 4n) c.vi64();
      }
    } else throw new MoqWireError(Close.invalidParameter, 'Invalid notify parameter');
  }
  c.finish();
}

export function encodeSubgroupHeader(opts: {
  trackAlias: number;
  groupId: number | bigint;
  priority: number;
  hasProperties: boolean;
  endOfGroupOnFin: boolean;
}): Uint8Array {
  // Each Studio publisher opens the stream at the first object of subgroup zero.
  let flags = 0x10 | 0x40;
  if (opts.hasProperties) flags |= 0x01;
  if (opts.endOfGroupOnFin) flags |= 0x08;
  return concatBytes(
    encodeVi64(flags),
    encodeVi64(opts.trackAlias),
    encodeVi64(opts.groupId),
    priority(opts.priority),
  );
}

export function encodeSubgroupObject(opts: {
  objectIdDelta: number;
  hasProperties: boolean;
  properties: KvpEntry[];
  payload: Uint8Array;
}): Uint8Array {
  if (!opts.hasProperties && opts.properties.length) throw new RangeError('Unexpected MoQ properties');
  const parts: Uint8Array[] = [encodeVi64(opts.objectIdDelta)];
  if (opts.hasProperties) {
    const propBody = encodeDeltaKvps(opts.properties);
    parts.push(vi64Bytes(propBody));
  }
  parts.push(encodeVi64(opts.payload.length));
  if (opts.payload.length === 0) {
    parts.push(encodeVi64(0)); // ObjectStatus::Normal
  } else {
    parts.push(opts.payload);
  }
  if (parts.reduce((len, part) => len + part.length, 0) > MAX_OBJECT_BYTES) throw new RangeError('MoQ object is too long');
  return concatBytes(...parts);
}

export interface SubgroupHeader {
  kind: 'subgroup';
  trackAlias: bigint;
  groupId: bigint;
  subgroupId: bigint | 'first';
  hasProperties: boolean;
  endOfGroupOnFin: boolean;
}
export type DataHeader = SubgroupHeader | { kind: 'fetch'; requestId: bigint };
export interface MoqObject extends Location {
  properties: Properties;
  subgroupId: bigint | null; // null is a datagram
  payload: Uint8Array;
  status: bigint;
}
export type FetchRecord =
  | { kind: 'object'; object: MoqObject }
  | { kind: 'gap'; last: Location; state: 'absent' | 'unknown' | 'timeout' | 'gone' }
  | { kind: 'end'; scope: 'group' | 'track' };

function validateStatus(status: bigint, hasProperties: boolean) {
  if (status !== 0n && (hasProperties || (status !== 3n && status !== 4n))) {
    throw new MoqWireError(Close.invalidStatus, 'Invalid object status');
  }
}

export function mediaTimestampUs(object: Properties, track: Properties): number | null {
  const timestamp = object.get(BigInt(LOC_PROP_TIMESTAMP));
  if (typeof timestamp !== 'bigint') return null;
  const scale = object.get(BigInt(LOC_PROP_TIMESCALE)) ?? track.get(BigInt(LOC_PROP_TIMESCALE));
  // LOC-05 §2.3.1.1: a timestamp without a timescale is already Unix microseconds.
  if (typeof scale !== 'bigint') return safeNumber(timestamp);
  if (!scale) throw new MoqWireError(Close.malformedKvp, 'Invalid LOC timescale');
  return safeNumber((timestamp * 1_000_000n + scale / 2n) / scale);
}

export function decodeDatagram(bytes: Uint8Array): (MoqObject & { trackAlias: bigint }) | null {
  const c = new Cursor(bytes, Close.malformedObject);
  const flags = c.number();
  if (flags === PADDING_DATAGRAM) return null;
  if (flags > 0x3f || (flags & 0x10) || (flags & 0x22) === 0x22) {
    throw new MoqWireError(Close.invalidHeader, 'Invalid MoQ datagram flags');
  }
  const trackAlias = c.vi64();
  const groupId = c.vi64();
  const objectId = flags & 4 ? 0n : c.vi64();
  if (!(flags & 8)) c.octet(); // priority
  const block = flags & 1 ? c.block(MAX_OBJECT_BYTES) : undefined;
  if (block?.length === 0) throw new MoqWireError(Close.malformedObject, 'Empty datagram properties');
  const status = flags & 0x20 ? c.vi64() : 0n;
  validateStatus(status, !!block);
  const payload = c.take(flags & 0x20 ? 0 : c.remaining);
  c.finish();
  return { trackAlias, groupId, objectId, subgroupId: null, status,
    properties: block ? properties(block) : new Map(), payload };
}

const ranges = new Map<bigint, 'absent' | 'unknown' | 'timeout' | 'gone'>([
  [0x8cn, 'absent'], [0x10cn, 'unknown'], [0x20cn, 'timeout'], [0x40cn, 'gone'],
]);

/** A single WT stream owns its read cursor and the prior IDs used for deltas.
 * Read complete fields once even when every octet arrives in a separate chunk. */
export class MoqStreamReader {
  private readonly reader: ReadableStreamDefaultReader<Uint8Array>;
  private buffer: Uint8Array = new Uint8Array();
  private consumed = 0;
  private truncated: number = Close.malformedMessage;
  private previous?: Location;
  private subgroup?: bigint | null;
  private ended = false;
  private hasPriority = false;

  constructor(stream: ReadableStream<Uint8Array>) {
    this.reader = stream.getReader();
  }

  async cancel() {
    // A stream that was reset by its peer can already be errored.
    try { await this.reader.cancel(); } catch { /* nothing remains to cancel */ }
  }

  private async refill() {
    while (!this.buffer.length) {
      const { done, value } = await this.reader.read();
      if (done) return false;
      this.buffer = value;
    }
    return true;
  }

  private async take(length: number) {
    if (this.buffer.length >= length) {
      const bytes = this.buffer.subarray(0, length);
      this.buffer = this.buffer.subarray(length);
      this.consumed += length;
      return bytes;
    }
    // Do not reserve a peer-declared payload on receipt of a bare header.
    let copy = new Uint8Array(Math.min(length, 4096));
    let offset = 0;
    while (offset < length) {
      if (!(await this.refill())) throw new MoqWireError(this.truncated, 'Truncated MoQ record');
      const size = Math.min(length - offset, this.buffer.length);
      if (offset + size > copy.length) {
        const grown = new Uint8Array(Math.min(length, Math.max(copy.length * 2, offset + size)));
        grown.set(copy);
        copy = grown;
      }
      copy.set(this.buffer.subarray(0, size), offset);
      offset += size;
      this.buffer = this.buffer.subarray(size);
    }
    this.consumed += length;
    return copy;
  }

  private async vi64(): Promise<bigint> {
    if (!(await this.refill())) throw new MoqWireError(this.truncated, 'Truncated MoQ integer');
    const width = vi64Width(this.buffer[0]);
    return tryDecodeVi64(await this.take(width))!.value;
  }

  private async block(max: number) {
    const length = bounded(await this.vi64(), max);
    if (this.truncated === Close.truncatedObject && length + this.consumed > MAX_OBJECT_BYTES) {
      throw new MoqWireError(Close.length, 'MoQ object is too long');
    }
    return this.take(length);
  }

  async readControlFrame(): Promise<ControlFrame | null> {
    if (!(await this.refill())) return null;
    return { msgType: safeNumber(await this.vi64()), payload: await this.block(MAX_CONTROL_BYTES) };
  }

  async readUniHeader(): Promise<DataHeader | { kind: 'setup' } | { kind: 'padding' }> {
    this.truncated = Close.invalidHeader;
    const flags = safeNumber(await this.vi64());
    if (flags === MSG_SETUP) {
      this.truncated = Close.malformedMessage;
      validateServerSetup(await this.block(MAX_CONTROL_BYTES));
      return { kind: 'setup' };
    }
    if (flags === PADDING_STREAM) return { kind: 'padding' };
    if (flags === FETCH_HEADER) return { kind: 'fetch', requestId: await this.vi64() };
    if (flags > 0x7f || !(flags & 0x10) || (flags & 6) === 6) {
      throw new MoqWireError(Close.invalidHeader, 'Invalid MoQ subgroup flags');
    }
    const trackAlias = await this.vi64();
    const groupId = await this.vi64();
    const subgroupId = flags & 4 ? await this.vi64() : flags & 2 ? 'first' : 0n;
    if (!(flags & 0x20)) await this.take(1);
    return { kind: 'subgroup', trackAlias, groupId, subgroupId,
      hasProperties: !!(flags & 1), endOfGroupOnFin: !!(flags & 8) };
  }

  async discardPadding() {
    while (await this.refill()) this.buffer = new Uint8Array();
  }

  private async beginObject() {
    this.truncated = Close.truncatedObject;
    this.consumed = 0;
    if (!(await this.refill())) return false;
    if (this.ended) throw new MoqWireError(Close.malformedObject, 'Object after track boundary');
    return true;
  }

  async readSubgroupObject(header: SubgroupHeader): Promise<MoqObject | null> {
    if (!(await this.beginObject())) return null;
    const delta = await this.vi64();
    const objectId = this.previous ? checkedU64(this.previous.objectId + 1n + delta) : delta;
    const block = header.hasProperties ? await this.block(MAX_OBJECT_BYTES) : undefined;
    const payload = await this.block(MAX_OBJECT_BYTES);
    const status = payload.length ? 0n : await this.vi64();
    validateStatus(status, !!block?.length);
    this.ended = status !== 0n;
    this.previous = { groupId: header.groupId, objectId };
    this.subgroup ??= header.subgroupId === 'first' ? objectId : header.subgroupId;
    return { ...this.previous, subgroupId: this.subgroup, properties: block ? properties(block) : new Map(), status, payload };
  }

  // §11.4: Studio requests ascending groups. Unlike SUBGROUP, empty FETCH
  // payloads have no status field and gap indicators have their own deltas.
  async readFetchRecord(): Promise<FetchRecord | null> {
    if (!(await this.beginObject())) return null;
    const flags = await this.vi64();
    const prior = this.previous;
    if (flags === 0x80n || flags === 0x81n) {
      if (!prior) throw new MoqWireError(Close.malformedObject, 'Boundary before first object');
      this.ended = flags === 0x81n;
      this.previous = { groupId: prior.groupId, objectId: MAX_U64 };
      return { kind: 'end', scope: this.ended ? 'track' : 'group' };
    }
    if (flags >= 128n) {
      const state = ranges.get(flags);
      if (!state) throw new MoqWireError(Close.malformedObject, 'Unknown FETCH indicator');
      const group = await this.vi64();
      const object = await this.vi64();
      const last = {
        groupId: prior ? checkedU64(prior.groupId + group) : group,
        objectId: prior && !group ? checkedU64(prior.objectId + object + 1n) : object,
      };
      this.previous = last;
      return { kind: 'gap', state, last };
    }
    const bits = Number(flags);
    if (!prior && (bits & 0x0c) !== 0x0c) throw new MoqWireError(Close.malformedObject, 'Missing initial FETCH IDs');
    const groupId = bits & 8
      ? checkedU64((prior ? prior.groupId + 1n : 0n) + await this.vi64())
      : prior!.groupId;
    let subgroupId: bigint | null;
    const mode = bits & 3;
    if (bits & 0x40) subgroupId = null;
    else if (mode === 0) subgroupId = 0n;
    else if (mode === 3) subgroupId = await this.vi64();
    else {
      if (this.subgroup == null) throw new MoqWireError(Close.malformedObject, 'Missing prior FETCH subgroup');
      subgroupId = checkedU64(this.subgroup + (mode === 2 ? 1n : 0n));
    }
    const objectId = bits & 4
      ? checkedU64((bits & 8 ? 0n : prior!.objectId + 2n) + await this.vi64())
      : checkedU64(prior!.objectId + 1n);
    if (bits & 0x10) await this.take(1);
    else if (!this.hasPriority) throw new MoqWireError(Close.malformedObject, 'Missing initial FETCH priority');
    const props = bits & 0x20 ? properties(await this.block(MAX_OBJECT_BYTES)) : new Map();
    const payload = await this.block(MAX_OBJECT_BYTES);
    this.previous = { groupId, objectId };
    this.subgroup = subgroupId;
    this.hasPriority = true;
    return { kind: 'object', object: { groupId, objectId, subgroupId, properties: props, payload, status: 0n } };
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
