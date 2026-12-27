import type { StreamSnapshot } from '../../types/stream';
import type { MediaIssue } from './media-error.ts';
import type { FlvMode, PlaybackOptions, PlayProto } from './media-request.ts';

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

// Reject only known incompatibilities. The fMP4 player probes the actual
// combination with MediaSource after parsing the initialization segment.
export function playbackIssue(
  protocol: PlayProto | 'rtmp' | 'rtsp', media: PlaybackMedia = {}, options: PlaybackOptions = {},
  player: 'studio' | 'ffplay' = 'studio',
): MediaIssue | undefined {
  if (options.tracks !== 'audio') {
    switch (media.videoCodec?.toUpperCase()) {
      case 'VVC':
        if (protocol !== 'rtsp') return 'playbackVvc';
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
      return;
    case 'dash':
    case 'hls':
      if (audio === 'MPEG Audio') return 'cmafMpegAudio';
      return audio === 'MP3' ? 'cmafMp3' : undefined;
    case 'httpfmp4':
      if (audio === 'MP3' && [8000, 11025, 12000].includes(media.audioSampleRate ?? 0)) return 'mp4Mpeg25';
      return;
    case 'httpflv': {
      const standard = flvMode(media, options) === 'standard';
      if (standard && needsEnhancedVideo(media, options)) return 'standardFlvVideo';
      if (standard && audio === 'AC-3') return 'standardFlvAc3';
      if (standard && options.tracks !== 'video' && media.audioCodec?.toUpperCase() === 'OPUS') return 'standardFlvOpus';
      if (player === 'ffplay') return;
      // mpegts.js handles legacy SoundFormat 2, not 14 (8 kHz) or .mp3.
      if (audio === 'MP3') {
        if (media.audioSampleRate === 8000) return 'flvMp38k';
        if (needsEnhancedVideo(media, options)) return 'flvMp3Video';
        if (!standard) return 'flvMp3Demux';
      }
      if (audio === 'AC-3') return 'flvAc3Demux';
      if (options.tracks !== 'audio' && ['VP8', 'VP9'].includes(media.videoCodec?.toUpperCase() ?? '')) return 'flvVp';
    }
  }
}
