import type { MediaIssue } from './media-error.ts';
import type { FlvMode, PlaybackOptions, PlayProto, TrackSelection } from './media-request.ts';

// YAMS reports MP3/AC3 in stream snapshots and uses FourCC or RFC 6381
// identifiers in catalogs and MP4 initialization segments.
export function frameAudioCodec(codec?: string) {
  if (typeof codec !== 'string') return;
  switch (codec.toLowerCase()) {
    case 'mp3':
    case '.mp3':
    case 'mp4a.6b':
    case 'mp4a.69':
      return 'MP3';
    case 'ac3':
    case 'ac-3':
      return 'AC-3';
  }
}

// mpegts.js only recognizes the legacy MP3 SoundFormat. Enhanced FLV
// from YAMS uses the .mp3 FourCC, even without ModEx.
export function defaultFlvMode(codec?: string, tracks?: TrackSelection): FlvMode {
  return tracks !== 'video' && frameAudioCodec(codec) === 'MP3' ? 'standard' : 'enhanced';
}

// Only reject known combinations. The fMP4 player probes the actual track
// combination with MediaSource after parsing the initialization segment.
export function audioPlaybackIssue(
  protocol: PlayProto, codec?: string, options: PlaybackOptions = {}, player: 'studio' | 'ffplay' = 'studio',
): MediaIssue | undefined {
  if (options.tracks === 'video') return;
  const audio = frameAudioCodec(codec);
  if (!audio) return;
  switch (protocol) {
    case 'whep':
    case 'moq':
      return audio === 'MP3' ? 'realtimeMp3' : 'realtimeAc3';
    case 'dash':
    case 'hls':
      return audio === 'MP3' ? 'cmafMp3' : undefined;
    case 'httpflv':
      if (audio === 'MP3') {
        return player === 'studio' && options.flv && options.flv !== 'standard' ? 'flvMp3Demux' : undefined;
      }
      if (options.flv === 'standard') return 'standardFlvAc3';
      // mpegts.js decodes AC-3 in TS, but its Enhanced FLV demuxer does not.
      return player === 'studio' ? 'flvAc3Demux' : undefined;
  }
}
