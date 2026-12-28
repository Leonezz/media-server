import {
  encodeFullTrackName, encodeUtf8, concatBytes, MSF_COMPRESSION, MAX_OBJECT_BYTES,
  LOC_PROP_AUDIO_CONFIG, LOC_PROP_VIDEO_CONFIG,
  type Location, type MoqObject, type Properties, type TrackName,
} from './moq-wire.ts';

export const MSF_VERSION = 'draft-02';
const MAX_CATALOG_BYTES = 1024 * 1024;
const MAX_TRACKS = 512;
const MAX_DELTA_EDITS = 1024;
// Preserve a BOM so that JSON.parse rejects it. Invalid JSON must never
// escape with peer-controlled snippets in a SyntaxError.
const catalogUtf8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

export interface MsfTrackDescriptor {
  namespace?: string;
  name: string;
  packaging: string;
  packagingMetadata?: string;
  isLive: boolean;
  role?: string;
  codec?: string;
  encryptionScheme?: string;
  width?: number;
  height?: number;
  framerate?: number;
  bitrate?: number;
  samplerate?: number;
  channelConfig?: string;
  initRef?: string;
  renderGroup?: number;
  altGroup?: number;
  targetLatency?: number;
  buffers?: { target?: number; min?: number; max?: number };
  accessibleWindowTime?: number;
  timescale?: number;
  depends?: (string | number)[];
  template?: unknown;
}

export interface InitSource {
  id: string;
  type: 'inline' | 'track-property' | 'object-property';
  data: string;
}

export interface MsfCatalogSnapshot {
  version: typeof MSF_VERSION;
  tracks: MsfTrackDescriptor[];
  generatedAt?: number;
  publishTracks?: MsfTrackDescriptor[];
  initDataList?: InitSource[];
  isComplete?: true;
}

export interface CatalogTrack extends TrackName {
  key: string;
  // Retain this identity for metadata-only edits, across an entire Fill.
  // An intervening rename or removal starts a new decoder lifetime.
  identity: symbol;
  descriptor: MsfTrackDescriptor;
  mediaRole?: 'audio' | 'video';
  init?: InitSource;
  mapping: 'group' | 'object';
}

function invalid(): never { throw new RangeError('Invalid MSF-02 catalog'); }

function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) invalid();
  return value as Record<string, unknown>;
}

function list(value: unknown): unknown[] {
  if (!Array.isArray(value) || value.length > MAX_TRACKS) invalid();
  return value;
}

function string(value: unknown) {
  if (typeof value !== 'string' || !value.length) invalid();
  return value;
}

function positive(value: unknown) {
  if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) invalid();
}

function milliseconds(value: unknown) {
  if (!Number.isSafeInteger(value) || Number(value) < 0) invalid();
}

// MSF-02 §§5.2.9–10, 5.2.45. Retain a live member when available so a
// non-live track cannot mask mismatched settings between two live tracks.
function registerGroup(
  groups: Map<number, MsfTrackDescriptor>, field: 'renderGroup' | 'altGroup', track: MsfTrackDescriptor,
) {
  const id = track[field];
  if (id === undefined) return;
  const prior = groups.get(id);
  if (prior) {
    if (field === 'altGroup' && prior.accessibleWindowTime !== track.accessibleWindowTime) invalid();
    if (!track.isLive) return;
    if (prior.isLive && (prior.targetLatency !== track.targetLatency ||
        !!prior.buffers !== !!track.buffers ||
        prior.buffers?.target !== track.buffers?.target ||
        prior.buffers?.min !== track.buffers?.min ||
        prior.buffers?.max !== track.buffers?.max)) invalid();
  }
  groups.set(id, track);
}

function streamMapping(metadata: unknown, packaging: string) {
  let mode: 'group' | 'object' | undefined;
  if (metadata !== undefined) {
    for (const pair of string(metadata).split(';')) {
      if (!/^[^\s=;]+=[^\s=;]+$/.test(pair)) invalid();
      const [key, value] = pair.split('=');
      if (packaging === 'loc' && key === 'streamMapping' && mode === undefined) {
        if (value !== 'group' && value !== 'object') invalid();
        mode = value;
      }
    }
  }
  return mode ?? 'group';
}

function resolveName(parent: string[], explicit: unknown, name: unknown) {
  const namespace = explicit === undefined ? parent : string(explicit).split('/');
  const trackName = string(name);
  if (namespace[0] === '.session' || namespace.some(part => part.includes('\0')) || trackName.includes('\0')) invalid();
  encodeFullTrackName(namespace, trackName); // enforce UTF-8 and MOQT field/byte limits
  return { key: JSON.stringify([...namespace, trackName]), namespace, trackName };
}

function initialization(entries: unknown): Map<string, InitSource> {
  const sources = new Map<string, InitSource>();
  if (entries === undefined) return sources;
  for (const input of list(entries)) {
    const entry = record(input);
    const id = string(entry.id);
    const data = string(entry.data);
    const type = entry.type;
    if (sources.has(id) || (type !== 'inline' && type !== 'track-property' && type !== 'object-property')) invalid();
    if (type !== 'inline' && !/^(?:0x)?[0-9a-f]{1,16}$/i.test(data)) invalid();
    sources.set(id, { id, type, data });
  }
  return sources;
}

// MSF-02 §12.2. Only the selected role's declared source can initialize
// the decoder. A mutable configuration need not repeat on every object.
export function initProperty(track: CatalogTrack, scope: 'track-property' | 'object-property', properties: Properties) {
  const video = properties.get(BigInt(LOC_PROP_VIDEO_CONFIG));
  const audio = properties.get(BigInt(LOC_PROP_AUDIO_CONFIG));
  if (video === undefined && audio === undefined) {
    if (scope === 'track-property' && track.init?.type === scope) invalid();
    return;
  }
  const bytes = track.mediaRole === 'video' ? video : audio;
  if (track.init?.type !== scope || (video !== undefined && audio !== undefined) ||
      !(bytes instanceof Uint8Array) || !bytes.length) invalid();
  return bytes;
}

// MSF-02 §5.2.7 makes role optional. Mirror WebCodecsCodec::is_video /
// is_audio for selection, without writing a guessed role into a snapshot
// that subsequent deltas can clone or change.
function codecRole(codec: string): CatalogTrack['mediaRole'] {
  const id = codec.trim();
  if (/^vp8$/i.test(id) || /^avc[13]\.[\da-fA-F]{6}$/.test(id)) return 'video';
  if (/^(?:opus|flac|pcm|\.?mp3|ac-3|ec-3)$/i.test(id)) return 'audio';
  const aac = /^mp4a\.([\da-fA-F]+)(?:\.(\d+))?$/.exec(id);
  if (aac && parseInt(aac[1], 16) <= 255 && (aac[2] === undefined || Number(aac[2]) <= 255)) return 'audio';
  const hevc = /^(?:hvc1|hev1)\.[ABC]?(\d+)\.[\da-fA-F]{1,8}\.[LH](\d+)(?:\.[\da-fA-F]{1,2}){0,6}$/.exec(id);
  if (hevc && Number(hevc[1]) <= 31 && Number(hevc[2]) <= 255) return 'video';
  const vp9 = /^vp09\.0([0-3])\.(?:[1-4][01]|[56][0-2])\.(08|10|12)(?:\.0([0-3])\.\d{2}\.\d{2}\.(\d{2})\.0[01])?$/.exec(id);
  if (vp9 && (Number(vp9[1]) < 2) === (vp9[2] === '08') &&
      (vp9[3] === undefined || ((Number(vp9[1]) % 2 === 0) === (Number(vp9[3]) < 2) &&
        (vp9[4] !== '00' || vp9[3] === '3')))) return 'video';
  const av1 = /^av01\.[0-2]\.(\d{2})([MmHh])\.(?:0?8|10|12)(?:\.[01](?:\.[01][01][0-3](?:\.\d{1,3}){0,3}(?:\.[01])?)?)?$/.exec(id);
  if (av1 && Number(av1[1]) <= 31 && (Number(av1[1]) >= 8 || av1[2].toLowerCase() === 'm')) return 'video';
}

function trackInfo(
  input: Record<string, unknown>, root: string[], sources: Map<string, InitSource>,
): CatalogTrack {
  if ('parentName' in input || 'parentNamespace' in input) invalid();
  const name = resolveName(root, input.namespace, input.name);
  const packaging = string(input.packaging);
  if (typeof input.isLive !== 'boolean' || packaging === 'cmaf') invalid();
  if ((packaging === 'eventtimeline') !== ('eventType' in input)) invalid();
  if ('eventType' in input) string(input.eventType);
  if ('depends' in input) {
    for (const dep of list(input.depends)) {
      if (typeof dep !== 'string' && !Number.isSafeInteger(dep)) invalid();
    }
  }
  if (packaging === 'mediatimeline' && !list(input.depends).length) invalid();
  for (const key of ['renderGroup', 'altGroup']) {
    if (key in input && !Number.isSafeInteger(input[key])) invalid();
  }
  for (const key of ['width', 'height', 'samplerate', 'timescale', 'bitrate', 'avgBitrate']) {
    if (key in input && (!Number.isSafeInteger(input[key]) || Number(input[key]) <= 0)) invalid();
  }
  if ('accessibleWindowTime' in input) milliseconds(input.accessibleWindowTime);
  if ('targetLatency' in input) milliseconds(input.targetLatency);
  if ('buffers' in input) {
    if ('targetLatency' in input) invalid();
    const buffers = record(input.buffers);
    for (const key of ['target', 'min', 'max']) if (key in buffers) milliseconds(buffers[key]);
  }
  const role = input.role === undefined ? undefined : string(input.role);
  const inferred = input.codec === undefined ? undefined : codecRole(string(input.codec));
  const video = role === 'video' || role === 'signlanguage';
  const audio = role === 'audio' || role === 'audiodescription';
  if (packaging === 'loc') {
    if ((video || audio) && input.codec === undefined) invalid();
    if (video && input.framerate === undefined) invalid();
    if (role === 'audiodescription') string(input.lang);
  }
  if (input.framerate !== undefined) positive(input.framerate);
  if (role === 'video' || role === 'audio' || inferred) positive(input.bitrate);
  if (audio || inferred === 'audio') {
    positive(input.samplerate);
    string(input.channelConfig);
  }
  if (input.isLive && 'trackDuration' in input) invalid();
  if (input.encryptionScheme !== undefined) string(input.encryptionScheme);
  const selected = role ?? inferred;
  const mediaRole = packaging === 'loc' && input.encryptionScheme === undefined &&
    (selected === 'video' || selected === 'audio') ? selected : undefined;
  const init = input.initRef === undefined ? undefined : sources.get(string(input.initRef));
  if (input.initRef !== undefined && !init) invalid();
  if (init && init.type !== 'inline') {
    const property = Number.parseInt(init.data, 16);
    if (![LOC_PROP_VIDEO_CONFIG, LOC_PROP_AUDIO_CONFIG].includes(property) ||
        (mediaRole && property !== (mediaRole === 'video' ? LOC_PROP_VIDEO_CONFIG : LOC_PROP_AUDIO_CONFIG))) invalid();
  }
  const mapping = streamMapping(input.packagingMetadata, packaging);
  return { ...name, identity: Symbol(), descriptor: input as unknown as MsfTrackDescriptor, mediaRole, init, mapping };
}

/** Catalog group zero-object snapshots and strictly ordered, transactional deltas (§5). */
export class MsfCatalog {
  private readonly root: string[];
  private entries = new Map<string, CatalogTrack>();
  private publish = new Map<string, CatalogTrack>();
  private sources = new Map<string, InitSource>();
  private position?: Location;
  private complete = false;

  constructor(namespace: string[]) { this.root = namespace; }

  get tracks() { return [...this.entries.values()]; }
  get isComplete() { return this.complete; }

  apply(position: Location, payload: Uint8Array): 'applied' | 'stale' | 'gap' {
    const { groupId, objectId } = position;
    const previous = this.position;
    if (previous && (groupId < previous.groupId ||
      (groupId === previous.groupId && objectId <= previous.objectId))) return 'stale';
    if (objectId > 0n && (!previous || previous.groupId !== groupId || previous.objectId + 1n !== objectId)) return 'gap';
    if (payload.length > MAX_CATALOG_BYTES) invalid();
    let body: Record<string, unknown>;
    try { body = record(JSON.parse(catalogUtf8.decode(payload))); }
    catch { return invalid(); }
    if (body.generatedAt !== undefined && (!Number.isSafeInteger(body.generatedAt) || Number(body.generatedAt) < 0)) invalid();
    const snapshot = objectId === 0n;
    const complete = snapshot ? body.isComplete === true : this.complete;
    const sources = snapshot ? initialization(body.initDataList) : this.sources;
    const tracks = snapshot ? new Map<string, CatalogTrack>() : new Map(this.entries);
    const publish = snapshot ? new Map<string, CatalogTrack>() : this.publish;
    const ended = new Set<string>();
    for (const prior of [...this.entries.values(), ...this.publish.values()]) {
      if (!prior.descriptor.isLive) ended.add(prior.key);
    }
    const install = (track: CatalogTrack, destination: Map<string, CatalogTrack>, prior?: CatalogTrack) => {
      if (tracks.has(track.key) || publish.has(track.key) || tracks.size + publish.size >= MAX_TRACKS) invalid();
      if (this.complete && (!complete || track.key !== prior?.key)) invalid();
      if (track.descriptor.isLive && (complete || ended.has(track.key))) invalid();
      if (!track.descriptor.isLive) ended.add(track.key);
      if (prior) {
        if ((!prior.descriptor.isLive && track.descriptor.isLive) ||
          JSON.stringify(prior.descriptor.template) !== JSON.stringify(track.descriptor.template)) invalid();
        if (prior.key === track.key) track.identity = prior.identity;
      }
      destination.set(track.key, track);
    };
    if (snapshot) {
      if (body.version !== MSF_VERSION || 'deltaUpdate' in body || (this.complete && !complete) ||
          ('isComplete' in body && body.isComplete !== true)) invalid();
      for (const input of list(body.tracks)) {
        const track = trackInfo(record(input), this.root, sources);
        install(track, tracks, this.entries.get(track.key));
      }
      if ('publishTracks' in body) for (const input of list(body.publishTracks)) {
        const track = trackInfo(record(input), this.root, sources);
        install(track, publish, this.publish.get(track.key));
      }
    } else {
      if (!('generatedAt' in body) || Object.keys(body).length !== 2) invalid();
      const updates = list(body.deltaUpdate);
      if (!updates.length) invalid();
      // A rename changes the map key but not the rendition's position.
      // Remove + add has a new position and never inherits the old identity.
      const slots = [...tracks.keys()];
      let edits = 0;
      let expansion = 0;
      for (const update of updates) {
        const { op, tracks: changes } = record(update);
        if (op !== 'add' && op !== 'remove' && op !== 'clone' && op !== 'update') invalid();
        for (const change of list(changes)) {
          if (++edits > MAX_DELTA_EDITS) invalid();
          const patch = record(change);
          if (op === 'remove') {
            if (Object.keys(patch).some(key => key !== 'name' && key !== 'namespace')) invalid();
            const { key } = resolveName(this.root, patch.namespace, patch.name);
            if (!tracks.delete(key)) invalid();
            slots.splice(slots.indexOf(key), 1);
            continue;
          }
          if (op === 'add') {
            const info = trackInfo(patch, this.root, sources);
            install(info, tracks);
            slots.push(info.key);
            continue;
          }
          const { parentName, parentNamespace, ...attributes } = patch;
          const source = resolveName(this.root, parentNamespace, parentName);
          const parent = tracks.get(source.key);
          if (!parent) invalid();
          const info = trackInfo({ ...parent.descriptor, ...attributes }, this.root, sources);
          if (op === 'clone') {
            if (!('name' in attributes)) invalid();
            expansion += encodeUtf8(JSON.stringify(info.descriptor)).length;
            if (expansion > MAX_CATALOG_BYTES) invalid();
            install(info, tracks);
            slots.push(info.key);
          } else {
            tracks.delete(source.key);
            install(info, tracks, parent);
            slots[slots.indexOf(source.key)] = info.key;
          }
        }
      }
      for (const key of slots) {
        const track = tracks.get(key)!;
        tracks.delete(key);
        tracks.set(key, track);
      }
    }
    // Resolve only after the whole transaction. A string denotes a unique
    // track name, a signed integer a render group, even for numeric names.
    const names = new Map<string, number>();
    const renderGroups = new Map<number, MsfTrackDescriptor>();
    const altGroups = new Map<number, MsfTrackDescriptor>();
    const all = [...tracks.values(), ...publish.values()];
    let bytes = encodeUtf8(JSON.stringify([...sources.values()])).length;
    for (const { descriptor } of all) {
      bytes += encodeUtf8(JSON.stringify(descriptor)).length;
      if (bytes > MAX_CATALOG_BYTES) invalid();
      names.set(descriptor.name, (names.get(descriptor.name) ?? 0) + 1);
      registerGroup(renderGroups, 'renderGroup', descriptor);
      registerGroup(altGroups, 'altGroup', descriptor);
    }
    for (const { descriptor } of all) for (const dep of descriptor.depends ?? []) {
      if (typeof dep === 'number' ? !renderGroups.has(dep) : dep === descriptor.name || names.get(dep) !== 1) invalid();
    }
    this.entries = tracks;
    this.publish = publish;
    this.sources = sources;
    this.complete = complete;
    this.position = { groupId, objectId };
    return 'applied';
  }
}

/** MSF-02 §12.1. Count decompressed bytes before retaining each chunk. */
export async function msfPayload(object: MoqObject, track: Properties, catalog: boolean) {
  const max = catalog ? MAX_CATALOG_BYTES : MAX_OBJECT_BYTES;
  if (object.payload.length > max) invalid();
  if (object.properties.has(MSF_COMPRESSION) && track.has(MSF_COMPRESSION)) invalid();
  const coding = object.properties.get(MSF_COMPRESSION) ?? track.get(MSF_COMPRESSION);
  if (coding === undefined || coding === 0n) return object.payload;
  if (coding !== 1n) throw new RangeError('Unknown MSF compression');
  const reader = new Blob([object.payload as BlobPart]).stream().pipeThrough(new DecompressionStream('gzip')).getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return concatBytes(...chunks);
      total += value.length;
      if (total > max) invalid();
      chunks.push(value);
    }
  } finally {
    void reader.cancel().catch(() => {});
  }
}
