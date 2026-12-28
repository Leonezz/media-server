import type { StreamSnapshot } from '../../types/stream';
import type { MediaIssue } from './media-error.ts';
import type { FlvMode, PlaybackOptions, PlayProto } from './media-request.ts';

// RFC 6716 §§3.1–3.2. Validate packet framing before using its duration
// as a clock source. A zero-length coded frame (DTX) still consumes time.
const SILK_FRAME_US = [10_000, 20_000, 40_000, 60_000];
const HYBRID_FRAME_US = [10_000, 20_000];
const CELT_FRAME_US = [2_500, 5_000, 10_000, 20_000];
const MAX_OPUS_FRAME_BYTES = 1275;
const MAX_OPUS_PACKET_US = 120_000;

/** One ordinary Opus packet, without Appendix B multistream framing. */
export function opusPacketDurationUs(packet: Uint8Array): number | null {
  if (!packet.length) return null;
  const toc = packet[0];
  const config = toc >>> 3;
  const frameUs = config < 12 ? SILK_FRAME_US[config % 4]
    : config < 16 ? HYBRID_FRAME_US[config % 2] : CELT_FRAME_US[config % 4];
  const code = toc & 3;
  let offset = 1;
  let end = packet.length;
  let count = code === 0 ? 1 : 2;
  let variable = code === 2;
  if (code === 3) {
    if (offset >= end) return null;
    const control = packet[offset++];
    count = control & 0x3f;
    if (!count || count * frameUs > MAX_OPUS_PACKET_US) return null;
    variable = (control & 0x80) !== 0;
    if (control & 0x40) {
      for (;;) {
        if (offset >= end) return null;
        const part = packet[offset++];
        end -= part === 255 ? 254 : part;
        if (end < offset) return null;
        if (part !== 255) break;
      }
    }
  }
  if (variable) {
    // The final frame consumes the rest. Each encoded length already
    // implies a maximum of 255 + 4 × 255 bytes.
    for (let i = 1; i < count; i++) {
      if (offset >= end) return null;
      let size = packet[offset++];
      if (size >= 252) {
        if (offset >= end) return null;
        size += 4 * packet[offset++];
      }
      end -= size;
      if (end < offset) return null;
    }
    if (end - offset > MAX_OPUS_FRAME_BYTES) return null;
  } else {
    const remaining = end - offset;
    if (remaining % count || remaining / count > MAX_OPUS_FRAME_BYTES) return null;
  }
  return count * frameUs;
}

// MP4 OTIs identify the MPEG Audio family, not a particular layer.
export function frameAudioCodec(codec?: string) {
  if (typeof codec !== 'string') return;
  switch (codec.toLowerCase()) {
    case 'mp3':
    case '.mp3':
      return 'MP3';
    case 'mp4a.6b':
    case 'mp4a.69':
      return 'MPEG Audio';
    case 'ac3':
    case 'ac-3':
      return 'AC-3';
    case 'eac3':
    case 'e-ac-3':
    case 'ec-3':
      return 'E-AC-3';
  }
}

export interface PlaybackMedia {
  audioCodec?: string;
  audioSampleRate?: number;
  videoCodec?: string;
}

export function playbackMedia(snapshot?: StreamSnapshot): PlaybackMedia {
  const { audio_config, video_config, metadata } = snapshot ?? {};
  return {
    audioCodec: audio_config?.codec ?? metadata?.audio_codec,
    audioSampleRate: audio_config?.sample_rate ?? metadata?.audio_sample_rate,
    videoCodec: video_config?.codec ?? metadata?.video_codec,
  };
}

function needsEnhancedVideo(media: PlaybackMedia, options: PlaybackOptions) {
  return options.tracks !== 'audio' && ['HEVC', 'AV1', 'VP8', 'VP9'].includes(media.videoCodec?.toUpperCase() ?? '');
}

// Standard FLV can silently drop non-AVC video. Only prefer it for MP3
// when it preserves all selected tracks.
export function flvMode(media: PlaybackMedia = {}, options: PlaybackOptions = {}): FlvMode {
  if (options.flv) return options.flv;
  return options.tracks !== 'video' && frameAudioCodec(media.audioCodec) === 'MP3' && !needsEnhancedVideo(media, options)
    ? 'standard' : 'enhanced';
}

// hls.js accepts MPEG audio in TS when the browser supports either
// elementary MPEG audio or an MP3 track remuxed into an MP4 SourceBuffer.
function transportAudioIssue(audio: string | undefined): MediaIssue | undefined {
  const browser = globalThis as typeof globalThis & {
    ManagedMediaSource?: typeof MediaSource;
    WebKitMediaSource?: typeof MediaSource;
  };
  const mse = browser.ManagedMediaSource ?? browser.MediaSource ?? browser.WebKitMediaSource;
  if (!mse?.isTypeSupported) return;
  if ((audio === 'MP3' || audio === 'MPEG Audio') &&
      !mse.isTypeSupported('audio/mpeg') && !mse.isTypeSupported('audio/mp4; codecs="mp3"')) return 'tsMp3Browser';
  if (audio === 'AC-3' && !mse.isTypeSupported('audio/mp4; codecs="ac-3"')) return 'tsAc3Browser';
}

// dash.js appends the MP4 track as declared. Unlike TS playback there is
// no remux to audio/mpeg or a different MP4 sample entry when an OTI fails.
function dashMpegAudioIssue(media: PlaybackMedia): MediaIssue | undefined {
  const mse = globalThis.MediaSource;
  if (!mse?.isTypeSupported) return;
  const supported = (codec: string) => mse.isTypeSupported(`audio/mp4; codecs="${codec}"`);
  const declared = media.audioCodec?.toLowerCase();
  if (declared === 'mp4a.69' || declared === 'mp4a.6b') return supported(declared) ? undefined : 'dashIsoffBrowser';
  const rate = media.audioSampleRate ?? 0;
  if ([16000, 22050, 24000].includes(rate)) return supported('mp4a.69') ? undefined : 'dashIsoffBrowser';
  if ([32000, 44100, 48000].includes(rate)) return supported('mp4a.6b') ? undefined : 'dashIsoffBrowser';
  if (!supported('mp4a.69') && !supported('mp4a.6b')) return 'dashIsoffBrowser';
}

function telephonyCodec(name?: string) {
  const codec = name?.toUpperCase();
  // Stream snapshots report the G.711 law as part of the codec name.
  return codec?.startsWith('G711') || codec === 'G722' || codec === 'PCMA' || codec === 'PCMU';
}

// Reject only known incompatibilities. The fMP4 player probes the actual
// combination with MediaSource after parsing the initialization segment.
export function playbackIssue(
  protocol: PlayProto | 'rtmp' | 'rtsp', media: PlaybackMedia = {}, options: PlaybackOptions = {},
  player: 'studio' | 'ffplay' = 'studio',
): MediaIssue | undefined {
  if (options.tracks !== 'audio') {
    switch (media.videoCodec?.toUpperCase()) {
      case 'VVC':
        if (protocol === 'hls-ts') {
          if (player === 'studio') return 'tsVvcBrowser';
        } else if (protocol !== 'rtsp') return 'playbackVvc';
        break;
      case 'AV2': return 'playbackAv2';
    }
  }
  const audio = options.tracks === 'video' ? undefined : frameAudioCodec(media.audioCodec);
  switch (protocol) {
    case 'whep':
    case 'moq':
      if (audio === 'MPEG Audio') return 'realtimeMpegAudio';
      if (audio === 'MP3') return 'realtimeMp3';
      if (audio === 'AC-3') return 'realtimeAc3';
      if (audio === 'E-AC-3') return 'realtimeEac3';
      return;
    case 'hls-ts': {
      if (options.tracks !== 'audio' && ['AV1', 'VP8', 'VP9'].includes(media.videoCodec?.toUpperCase() ?? '')) return 'tsVideo';
      const codec = options.tracks === 'video' ? undefined : media.audioCodec?.toUpperCase();
      if (audio === 'E-AC-3' || telephonyCodec(codec)) return 'tsAudio';
      if (player === 'ffplay') return;
      if (codec === 'OPUS') return 'tsOpusBrowser';
      return transportAudioIssue(audio);
    }
    case 'dash':
    case 'hls':
      if (audio === 'MPEG Audio') return 'cmafMpegAudio';
      if (audio === 'E-AC-3') return 'cmafEac3';
      return audio === 'MP3' ? 'cmafMp3' : undefined;
    case 'dash-isoff':
    case 'httpfmp4':
      if (audio === 'MP3' && [8000, 11025, 12000].includes(media.audioSampleRate ?? 0)) return 'mp4Mpeg25';
      if (protocol === 'dash-isoff' && options.tracks !== 'video') {
        if (audio === 'E-AC-3' || telephonyCodec(media.audioCodec)) return 'dashIsoffAudio';
        if (player === 'studio' && (audio === 'MP3' || audio === 'MPEG Audio')) return dashMpegAudioIssue(media);
      }
      return;
    case 'httpflv': {
      const standard = flvMode(media, options) === 'standard';
      if (standard && audio === 'AC-3') return 'standardFlvAc3';
      if (standard && audio === 'E-AC-3') return 'standardFlvEac3';
      if (standard && options.tracks !== 'video' && media.audioCodec?.toUpperCase() === 'OPUS') return 'standardFlvOpus';
      if (standard && needsEnhancedVideo(media, options)) return 'standardFlvVideo';
      if (player === 'ffplay') return;
      // mpegts.js handles legacy SoundFormat 2, not 14 (8 kHz) or .mp3.
      if (audio === 'MP3') {
        if (media.audioSampleRate === 8000) return 'flvMp38k';
        if (needsEnhancedVideo(media, options)) return 'flvMp3Video';
        if (!standard) return 'flvMp3Demux';
      }
      if (audio === 'AC-3') return 'flvAc3Demux';
      if (audio === 'E-AC-3') return 'flvEac3Demux';
      if (options.tracks !== 'audio' && ['VP8', 'VP9'].includes(media.videoCodec?.toUpperCase() ?? '')) return 'flvVp';
    }
  }
}
