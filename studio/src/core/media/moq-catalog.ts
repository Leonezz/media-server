import {
  encodeFullTrackName, decodeUtf8, encodeUtf8, concatBytes, MSF_COMPRESSION, MAX_OBJECT_BYTES,
  LOC_PROP_AUDIO_CONFIG, LOC_PROP_VIDEO_CONFIG,
  type Location, type MoqObject, type Properties, type TrackName,
} from './moq-wire.ts';

export const MSF_VERSION = 'draft-02';
const MAX_CATALOG_BYTES = 1024 * 1024;
const MAX_TRACKS = 512;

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
}

export interface InitSource {
  id: string;
  type: 'inline' | 'track-property' | 'object-property';
  data: string;
}

export interface MsfCatalogSnapshot {
  version: typeof MSF_VERSION;
  tracks: MsfTrackDescriptor[];
  initDataList?: InitSource[];
  isComplete?: true;
}

export interface CatalogTrack extends TrackName {
  key: string;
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
  if (namespace[0] === '.session') invalid();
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
  if (typeof input.isLive !== 'boolean') invalid();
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
  if (init && init.type !== 'inline' && mediaRole) {
    const property = Number.parseInt(init.data, 16);
    if (property !== (mediaRole === 'video' ? LOC_PROP_VIDEO_CONFIG : LOC_PROP_AUDIO_CONFIG)) invalid();
  }
  const mapping = streamMapping(input.packagingMetadata, packaging);
  return { ...name, descriptor: input as unknown as MsfTrackDescriptor, mediaRole, init, mapping };
}

/** Catalog group zero-object snapshots and strictly ordered, transactional deltas (§5). */
export class MsfCatalog {
  private readonly root: string[];
  private entries = new Map<string, CatalogTrack>();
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
    if (payload.length > MAX_CATALOG_BYTES || this.complete) invalid();
    const body = record(JSON.parse(decodeUtf8(payload)));
    if (body.generatedAt !== undefined && (!Number.isSafeInteger(body.generatedAt) || Number(body.generatedAt) < 0)) invalid();
    const sources = objectId === 0n ? initialization(body.initDataList) : this.sources;
    const tracks = objectId === 0n ? new Map<string, CatalogTrack>() : new Map(this.entries);
    const add = (input: Record<string, unknown>) => {
      const info = trackInfo(input, this.root, sources);
      if (tracks.has(info.key) || tracks.size === MAX_TRACKS) invalid();
      tracks.set(info.key, info);
    };
    if (objectId === 0n) {
      if (body.version !== MSF_VERSION || 'deltaUpdate' in body ||
          ('isComplete' in body && body.isComplete !== true)) invalid();
      for (const input of list(body.tracks)) add(record(input));
    } else {
      // Delta roots consist solely of generatedAt + deltaUpdate. Never mutate
      // live bindings while applying operations to this candidate snapshot.
      if (!('generatedAt' in body) || Object.keys(body).length !== 2) invalid();
      const updates = list(body.deltaUpdate);
      if (!updates.length) invalid();
      for (const update of updates) {
        const { op, tracks: changes } = record(update);
        if (op !== 'add' && op !== 'remove' && op !== 'clone' && op !== 'update') invalid();
        for (const change of list(changes)) {
          const patch = record(change);
          if (op === 'add') { add(patch); continue; }
          if (op === 'remove') {
            if (Object.keys(patch).some(key => key !== 'name' && key !== 'namespace')) invalid();
            if (!tracks.delete(resolveName(this.root, patch.namespace, patch.name).key)) invalid();
            continue;
          }
          const { parentName, parentNamespace, ...attributes } = patch;
          const source = resolveName(this.root, parentNamespace, parentName);
          const parent = tracks.get(source.key);
          if (!parent) invalid();
          const result = { ...parent.descriptor, ...attributes };
          if (op === 'clone') {
            if (!('name' in attributes)) invalid();
            add(result);
          } else {
            const info = trackInfo(result, this.root, sources);
            if (info.key !== source.key || (!parent.descriptor.isLive && info.descriptor.isLive)) invalid();
            tracks.set(info.key, info);
          }
        }
      }
    }
    // A bounded delta can still grow an effective catalog indefinitely via
    // merges and clones. Charge the resulting snapshot before committing it.
    let bytes = 0;
    for (const [key, entry] of tracks) {
      bytes += encodeUtf8(JSON.stringify(entry.descriptor)).length;
      if (bytes > MAX_CATALOG_BYTES) invalid();
      if (entry.descriptor.isLive && (body.isComplete || this.entries.get(key)?.descriptor.isLive === false)) invalid();
    }
    this.entries = tracks;
    this.sources = sources;
    this.complete = body.isComplete === true;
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
