import { opusPacketDurationUs } from './audio-codec.ts';
import { MediaFailure, type MoqTrackRole } from './media-error.ts';
import { pending, type IncomingMedia, type MoqConnection, type Subscription } from './moq-session.ts';
import {
  Close, MoqWireError, MAX_OBJECT_BYTES, MAX_U64, OBJECT_TIMEOUT, SUBGROUP_TIMEOUT, mediaTimestampUs,
  type DataHeader, type Location, type MoqObject, type MoqStreamReader, type Properties, type TrackName,
} from './moq-wire.ts';

interface Consumer {
  object: (object: MoqObject, fromFill: boolean) => Promise<void>;
  gap: () => void;
  filled?: () => Promise<void>;
  ended?: () => void;
  interrupted?: () => Promise<void>;
  mapping?: 'group' | 'object';
}

function compare(a: Location, b: Location) {
  const delta = a.groupId === b.groupId ? a.objectId - b.objectId : a.groupId - b.groupId;
  return delta < 0n ? -1 : delta > 0n ? 1 : 0;
}

function weight(object: MoqObject) {
  let size = object.payload.byteLength;
  for (const value of object.properties.values()) if (value instanceof Uint8Array) size += value.byteLength;
  return size;
}

// Bound the additional MSF-02 §4.1.1 object-stream reordering window
// across all tracks. The live queue held behind a Fill is separate.
const MAX_PENDING_OBJECTS = 64;
const MAX_PENDING_BYTES = 8 * 1024 * 1024;
const OBJECT_WAIT_MS = 5000;

class Backlog {
  private readonly objects: MoqObject[] = [];
  private bytes = 0;

  push(object: MoqObject) {
    const bytes = weight(object);
    if (this.objects.length >= 256 || bytes + this.bytes > MAX_OBJECT_BYTES) {
      throw new MediaFailure('moqReceiveBacklog');
    }
    this.objects.push(object);
    this.bytes += bytes;
  }

  take() {
    this.bytes = 0;
    return this.objects.splice(0).sort(compare);
  }
}

/** One subscription, one fill boundary, independent stream readers. A live
 * object may arrive before the reply, or before the fill has even started. */
export class TrackDelivery {
  readonly subscription: Subscription;
  readonly consumer: Consumer;
  private readonly live = new Backlog();
  private readonly waiting = new Map<MoqObject, ReturnType<typeof setTimeout>>();
  private readonly budget: { count: number; bytes: number };
  private last?: Location;
  private lastStream?: symbol;
  private tail = Promise.resolve();
  private boundary?: Location;
  private closed = false;
  private readonly readers = new Set<MoqStreamReader>();
  private processed = 0n;
  private expected?: bigint;
  private timer?: ReturnType<typeof setTimeout>;
  private readonly release: () => void;

  constructor(subscription: Subscription, consumer: Consumer, release = () => {}, budget = { count: 0, bytes: 0 }) {
    this.budget = budget;
    this.release = release;
    this.subscription = subscription;
    this.consumer = consumer;
    this.boundary = subscription.largest;
  }

  get retired() { return this.closed; }

  private enqueue(fn: () => Promise<void>) {
    this.tail = this.tail.then(() => this.closed ? undefined : fn());
    return this.tail;
  }

  // §9.9: PUBLISH_DONE can overtake the last subgroup or fill. Count
  // completed data streams, with a fallback for unknown or lost headers.
  published(streams: bigint) {
    if (this.closed) return;
    this.expected = streams;
    if (this.processed >= streams) this.end();
    else {
      let deadline = 3000;
      for (const key of [OBJECT_TIMEOUT, SUBGROUP_TIMEOUT]) {
        const value = this.subscription.properties.get(key);
        if (typeof value === 'bigint') deadline = Math.max(deadline, Number(value));
      }
      this.timer = setTimeout(() => this.end(), Math.min(deadline, 0x7fff_ffff));
    }
  }

  private end() {
    if (this.closed) return;
    const missing = this.expected !== undefined && this.expected !== MAX_U64 && this.processed < this.expected;
    if (this.waiting.size || this.boundary || missing) this.consumer.gap();
    this.retire();
    this.consumer.ended?.();
  }

  async read(reader: MoqStreamReader, consume: () => Promise<void>) {
    if (this.closed) return;
    this.readers.add(reader);
    try { await consume(); }
    catch (cause) {
      if (!this.closed) throw cause;
      return;
    } finally {
      this.readers.delete(reader);
    }
    this.processed++;
    if (this.expected !== undefined && this.processed >= this.expected) this.end();
  }

  retire() {
    if (this.closed) return;
    this.closed = true;
    clearTimeout(this.timer);
    for (const reader of this.readers) void reader.cancel();
    this.release();
    this.subscription.cancel();
    this.live.take();
    for (const object of this.waiting.keys()) this.releaseObject(object);
  }

  private releaseObject(object: MoqObject) {
    clearTimeout(this.waiting.get(object));
    this.waiting.delete(object);
    this.budget.count--;
    this.budget.bytes -= weight(object);
  }

  private waitForPredecessor(object: MoqObject) {
    for (const other of this.waiting.keys()) if (compare(other, object) === 0) return;
    const bytes = weight(object);
    if (this.budget.count >= MAX_PENDING_OBJECTS || this.budget.bytes + bytes > MAX_PENDING_BYTES) {
      throw new MediaFailure('moqReceiveBacklog');
    }
    this.budget.count++;
    this.budget.bytes += bytes;
    // Each object keeps its original deadline. A later arrival cannot extend
    // the wait, and a late key cannot resurrect an expired group.
    const timer = setTimeout(() => {
      void this.tail.then(() => {
        if (!this.waiting.has(object)) return;
        for (const pending of this.waiting.keys()) {
          if (pending.groupId <= object.groupId) this.releaseObject(pending);
        }
        this.last = { groupId: object.groupId, objectId: MAX_U64 };
        this.consumer.gap();
      }, () => {}); // The failing stream already reports its error to the session.
    }, OBJECT_WAIT_MS);
    this.waiting.set(object, timer);
  }

  async startFill() {
    // The caller invokes this inside a serialized catalog action. Concurrent
    // stream reads will wait until the response freezes the new boundary.
    const response = await this.subscription.refill();
    // A catalog repair must reach the missing delta, or supersede it with
    // a newer snapshot. An older replay must not re-arm the same repair.
    if (!response.largest || (this.last && compare(response.largest, this.last) < 0)) {
      throw new MediaFailure('moqCatalog');
    }
    this.boundary = response.largest;
    this.last = undefined;
    return response;
  }

  receive(object: MoqObject, fromFill = false, stream?: symbol) {
    return this.enqueue(async () => {
      if (fromFill && (!this.boundary || this.boundary.groupId !== object.groupId ||
        compare(object, this.boundary) > 0)) throw new MoqWireError(Close.malformedObject, 'Out-of-range fill');
      if (!fromFill && this.boundary) this.live.push(object);
      else await this.deliver(object, fromFill, stream);
    });
  }

  private async deliver(object: MoqObject, fromFill: boolean, stream?: symbol) {
    if (this.last && compare(object, this.last) <= 0) return;
    const sameGroup = this.last?.groupId === object.groupId;
    const next = sameGroup ? this.last!.objectId + 1n : 0n;
    if (object.objectId > next && this.consumer.mapping === 'object' && !fromFill) {
      // MSF object mapping has one WT stream per object. A later stream can
      // be accepted first; a new key group may supersede the missing prefix.
      this.waitForPredecessor(object);
      return;
    }
    if (!sameGroup) {
      for (const pending of this.waiting.keys()) {
        if (pending.groupId < object.groupId) this.releaseObject(pending);
      }
    }
    if (object.objectId !== next) this.consumer.gap();
    this.last = { groupId: object.groupId, objectId: object.objectId };
    this.lastStream = stream;
    if (object.status === 0n) await this.consumer.object(object, fromFill);
    if (!this.waiting.size) return;
    for (const pending of [...this.waiting.keys()].sort(compare)) {
      if (this.closed || pending.groupId !== this.last.groupId || pending.objectId !== this.last.objectId + 1n) break;
      this.releaseObject(pending);
      this.last = { groupId: pending.groupId, objectId: pending.objectId };
      if (!pending.status) await this.consumer.object(pending, false);
    }
  }

  markGap(interrupted = false, group?: bigint, stream?: symbol) {
    return this.enqueue(async () => {
      // An older or duplicate subgroup cannot interrupt the stream that
      // actually delivered the current group's most recent media.
      if (this.last && group !== undefined && (group < this.last.groupId ||
          (group === this.last.groupId && this.consumer.mapping === 'group' &&
           this.lastStream && this.lastStream !== stream))) return;
      this.consumer.gap();
      if (interrupted && !this.boundary) await this.consumer.interrupted?.();
    });
  }

  finishFill(reset: boolean) {
    return this.enqueue(async () => {
      if (reset || !this.last || !this.boundary || compare(this.last, this.boundary) < 0) {
        this.consumer.gap();
        this.last = this.boundary;
      }
      this.boundary = undefined;
      await this.consumer.filled?.();
      // Catalog repair can have installed a newer fill in the callback.
      if (!this.boundary) {
        for (const object of this.live.take()) {
          if (this.boundary) this.live.push(object);
          else await this.deliver(object, false);
        }
      }
    });
  }
}

// Only network resets can be scoped to one subgroup or fill. Never hide malformed
// records or decoder errors by treating them as a stale GOP.
function reset(cause: unknown) {
  return cause instanceof Error && cause.name === 'WebTransportError' &&
    'source' in cause && cause.source === 'stream';
}

export class PlaybackRouter implements IncomingMedia {
  private readonly byAlias = new Map<bigint, TrackDelivery>();
  private readonly fills = new Map<bigint, TrackDelivery>();
  private readonly budget = { count: 0, bytes: 0 };
  private readonly signal: AbortSignal;
  private opening = 0;
  private changed = pending<void>();

  constructor(signal: AbortSignal) {
    this.signal = signal;
    signal.addEventListener('abort', () => {
      this.changed.resolve();
      for (const delivery of this.byAlias.values()) delivery.retire();
      this.byAlias.clear();
      this.fills.clear();
    }, { once: true });
  }

  private async openingRequest<T>(request: () => Promise<T>) {
    this.opening++;
    try { return await request(); }
    finally {
      this.opening--;
      this.changed.resolve();
      this.changed = pending<void>();
    }
  }

  async subscribe(
    connection: MoqConnection, role: MoqTrackRole, track: TrackName, priority: number,
    prepare: (subscription: Subscription) => Consumer,
  ): Promise<TrackDelivery | { error: bigint }> {
    return this.openingRequest(async () => {
      const sub = await connection.subscribe(role, track, priority);
      this.signal.throwIfAborted();
      if ('error' in sub) return sub;
      if (this.byAlias.has(sub.alias)) throw new MoqWireError(Close.duplicateAlias, 'Track alias conflict');
      const delivery = new TrackDelivery(sub, prepare(sub), () => {
        this.byAlias.delete(sub.alias);
        for (const [id, pending] of this.fills) if (pending === delivery) this.fills.delete(id);
      }, this.budget);
      this.byAlias.set(sub.alias, delivery);
      if (sub.largest) this.fills.set(BigInt(sub.requestId), delivery);
      void sub.done.then(({ streams }) => delivery.published(streams));
      return delivery;
    });
  }

  async refill(track: TrackDelivery) {
    return this.openingRequest(async () => {
      const { requestId, largest } = await track.startFill();
      this.signal.throwIfAborted();
      if (largest) this.fills.set(BigInt(requestId), track);
    });
  }

  private async lookup(map: Map<bigint, TrackDelivery>, id: bigint) {
    while (!map.has(id) && this.opening && !this.signal.aborted) await this.changed.promise;
    return map.get(id);
  }

  async datagram(object: MoqObject & { trackAlias: bigint }) {
    const track = await this.lookup(this.byAlias, object.trackAlias);
    await track?.receive(object);
  }

  async stream(header: DataHeader, reader: MoqStreamReader) {
    if (header.kind === 'fetch') {
      const delivery = await this.lookup(this.fills, header.requestId);
      if (!delivery || !this.fills.delete(header.requestId)) return;
      return delivery.read(reader, async () => {
        try {
          for (;;) {
            const record = await reader.readFetchRecord();
            if (!record || this.signal.aborted) break;
            if (record.kind === 'object') await delivery.receive(record.object, true);
            else if (record.kind === 'gap') await delivery.markGap();
          }
        } catch (cause) {
          if (!reset(cause) || this.signal.aborted) throw cause;
          return delivery.finishFill(true);
        }
        if (!this.signal.aborted) await delivery.finishFill(false);
      });
    }
    const delivery = await this.lookup(this.byAlias, header.trackAlias);
    if (!delivery) return; // Late data for a retired subscription.
    const stream = Symbol();
    return delivery.read(reader, async () => {
      try {
        while (!this.signal.aborted) {
          const object = await reader.readSubgroupObject(header);
          if (!object || this.signal.aborted) break;
          await delivery.receive(object, false, stream);
        }
      } catch (cause) {
        if (!reset(cause) || this.signal.aborted) throw cause;
        await delivery.markGap(true, header.groupId, stream);
      }
    });
  }
}

export class LocClock {
  private next?: Location & { timestampUs: number };
  reset() { this.next = undefined; }
  timestamp(object: MoqObject, track: Properties, codec: string, payload: Uint8Array, singleStream = true) {
    const known = mediaTimestampUs(object.properties, track);
    const adjacent = this.next && compare(this.next, object) === 0;
    const opus = singleStream && codec.toLowerCase() === 'opus';
    const timestamp = known ?? (opus && adjacent ? this.next!.timestampUs : null);
    const duration = opus ? opusPacketDurationUs(payload) : null;
    this.next = timestamp !== null && duration && object.objectId < MAX_U64 && Number.isSafeInteger(timestamp + duration)
      ? { groupId: object.groupId, objectId: object.objectId + 1n, timestampUs: timestamp + duration }
      : undefined;
    return timestamp;
  }
}
