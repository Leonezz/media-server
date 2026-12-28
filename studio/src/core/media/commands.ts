import { HTTP_PLAYBACK, mediaUrl, playbackQuery, streamPath, type PlaybackOptions, type StreamTarget } from './media-request.ts';
import { flvMode, frameAudioCodec, playbackIssue, type PlaybackMedia } from './audio-codec.ts';
import { MediaFailure, type MediaIssue } from './media-error.ts';

export type CliKind =
  | 'rtmp_pub'
  | 'rtsp_tcp'
  | 'rtsp_udp'
  | 'obs'
  | 'rtsp_play'
  | 'rtmp_play'
  | 'cmaf_pub'
  | `${keyof typeof HTTP_PLAYBACK}_play`;
export type CliSourceKind = 'lavfi' | 'mp4' | 'camera';
export type CliResolution = '1920x1080' | '1280x720' | '960x540' | '640x360';
export type CliVideoCodec = 'h264' | 'hevc' | 'vp8' | 'vp9' | 'av1';
export type CliProfile = 'baseline' | 'main' | 'high';
export const CLI_AUDIO = {
  aac_128k: { label: 'AAC 48kHz 128k 立体声', flags: '-c:a aac -ar 48000 -ac 2 -b:a 128k' },
  aac_64k_mono: { label: 'AAC 44.1kHz 64k 单声道', flags: '-c:a aac -ar 44100 -ac 1 -b:a 64k' },
  opus_128k: { label: 'Opus 48kHz 128k 立体声', flags: '-c:a libopus -ar 48000 -ac 2 -b:a 128k -application lowdelay' },
  opus_64k_mono: { label: 'Opus 48kHz 64k 单声道', flags: '-c:a libopus -ar 48000 -ac 1 -b:a 64k -application lowdelay' },
  mp3_128k: { label: 'MP3 44.1kHz 128k 立体声', flags: '-c:a libmp3lame -ar 44100 -ac 2 -b:a 128k' },
  ac3_192k: { label: 'AC-3 48kHz 192k 立体声', flags: '-c:a ac3 -ar 48000 -ac 2 -b:a 192k' },
  none: { label: '无音频 (-an 纯视频)', flags: '-an' },
};
export type CliAudioSpec = keyof typeof CLI_AUDIO;

export const httpPlaybackCommands = (Object.keys(HTTP_PLAYBACK) as (keyof typeof HTTP_PLAYBACK)[]).map(protocol => ({
  id: `${protocol}_play` as const, protocol, label: HTTP_PLAYBACK[protocol].label,
}));

export function shellQuote(value: string) {
  return "'" + value.replaceAll("'", "'\\''") + "'";
}

export function cmafLiveCommand(target: StreamTarget) {
  return `yam_client pipe -i synthetic -o ${shellQuote(mediaUrl('cmaf', target))} --out-protocol cmaf --size 640x360 --gop 30`;
}

interface CommandOptions {
  app: string;
  stream: string;
  endpoints: { httpBaseUrl: string; host: string; rtspPort: number; rtmpPort: number };
  cliKind: CliKind;
  cliSource: CliSourceKind;
  cliFilePath: string;
  cliRes: CliResolution;
  cliFps: number;
  cliKbps: number;
  cliVideoCodec: CliVideoCodec;
  cliProfile: CliProfile;
  cliGopSec: number;
  cliAudio: CliAudioSpec;
  media?: PlaybackMedia;
  cliPlayLowDelay: boolean;
  playback?: PlaybackOptions;
}

export function commandMediaIssue(
  kind: CliKind, preset: CliAudioSpec, media?: PlaybackMedia, playback?: PlaybackOptions,
): MediaIssue | undefined {
  if (kind === 'cmaf_pub' && preset === 'mp3_128k') return 'cmafMp3';
  if ((kind === 'rtsp_tcp' || kind === 'rtsp_udp') && preset === 'ac3_192k') return 'ffmpegRtpAc3';
  const protocol = kind === 'rtsp_play' ? 'rtsp' : kind === 'rtmp_play' ? 'rtmp'
    : httpPlaybackCommands.find(entry => entry.id === kind)?.protocol;
  if (protocol) return playbackIssue(protocol, media, playback, 'ffplay');
}

export function buildMediaCommand({
  app, stream, endpoints, cliKind, cliSource, cliFilePath, cliRes, cliFps, cliKbps,
  cliVideoCodec, cliProfile, cliGopSec, cliAudio, cliPlayLowDelay, playback, media,
}: CommandOptions): string {
  const issue = commandMediaIssue(cliKind, cliAudio, media, playback);
  if (issue) throw new MediaFailure(issue);
  if ((cliKind.startsWith('rtmp') || cliKind === 'obs') && !endpoints.rtmpPort) return 'RTMP 服务不可用';
  if (cliKind.startsWith('rtsp') && !endpoints.rtspPort) return 'RTSP 服务不可用';
  const target = { httpBaseUrl: endpoints.httpBaseUrl, app, stream };
  const path = streamPath(app, stream);
  const gopFrames = cliFps * cliGopSec;
  const bufKbps = cliKbps * 2;
  const [resW, resH] = cliRes.split('x');

  let inputClause = '';
  if (cliSource === 'lavfi') {
    const videoIn = `-re -f lavfi -i "testsrc2=size=${cliRes}:rate=${cliFps}"`;
    const audioIn =
      cliAudio === 'none'
        ? ''
        : ` \\\n  -re -f lavfi -i "sine=frequency=1000:sample_rate=48000"`;
    inputClause = `${videoIn}${audioIn}`;
  } else if (cliSource === 'mp4') {
    const safePath = cliFilePath.trim() || './sample.mp4';
    inputClause = `-re -stream_loop -1 -i ${shellQuote(safePath)} \\\n  -vf "scale=${resW}:${resH},fps=${cliFps}"`;
  } else {
    const devSpec = cliAudio === 'none' ? '0:none' : '0:0';
    inputClause = `-f avfoundation -framerate ${cliFps} -video_size ${cliRes} -i "${devSpec}"`;
  }

  let videoEnc: string;
  switch (cliVideoCodec) {
    case 'hevc':
      videoEnc = `-c:v libx265 -pix_fmt yuv420p -preset ultrafast -tune zerolatency \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -x265-params "keyint=${gopFrames}:min-keyint=${gopFrames}:bframes=0:repeat-headers=1"`;
      break;
    case 'vp8':
      videoEnc = `-c:v libvpx -pix_fmt yuv420p -deadline realtime -cpu-used 5 \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -keyint_min ${gopFrames}`;
      break;
    case 'vp9':
      videoEnc = `-c:v libvpx-vp9 -pix_fmt yuv420p -deadline realtime -cpu-used 6 -row-mt 1 \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -keyint_min ${gopFrames}`;
      break;
    case 'av1':
      videoEnc = `-c:v libsvtav1 -pix_fmt yuv420p -preset 10 -svtav1-params "lp=2:pred-struct=1" \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames}`;
      break;
    default:
      videoEnc = `-c:v libx264 -pix_fmt yuv420p -preset ultrafast -profile:v ${cliProfile} -tune zerolatency \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -keyint_min ${gopFrames} -sc_threshold 0`;
      break;
  }

  const audioEnc = CLI_AUDIO[cliAudio].flags;
  // FFmpeg derives dac3 from the first AC-3 packet and cannot write moov before it.
  const moov = cliAudio === 'ac3_192k' ? 'delay_moov' : 'empty_moov';

  const playFlags = cliPlayLowDelay ? '-fflags nobuffer -flags low_delay -framedrop ' : '';

  switch (cliKind) {
    case 'cmaf_pub':
      if (cliVideoCodec === 'vp8') throw new RangeError('FFmpeg MP4 output does not support VP8');
      return [
        `ffmpeg ${inputClause} \\`,
        `  ${videoEnc} \\`,
        `  ${audioEnc} \\`,
        `  -movflags +${moov}+default_base_moof+frag_keyframe -f mp4 -method POST ${shellQuote(mediaUrl('cmaf', target))}`,
      ].join('\n');
    case 'rtmp_pub':
      return [
        `ffmpeg ${inputClause} \\`,
        `  ${videoEnc} \\`,
        `  ${audioEnc} \\`,
        `  -f flv ${cliAudio === 'ac3_192k' ? '-rtmp_enhanced_codecs ac-3 ' : ''}"rtmp://${endpoints.host}:${endpoints.rtmpPort}/${path}"`,
      ].join('\n');
    case 'rtsp_tcp':
      return [
        `ffmpeg ${inputClause} \\`,
        `  ${videoEnc} \\`,
        `  ${audioEnc} \\`,
        `  -f rtsp -rtsp_transport tcp "rtsp://${endpoints.host}:${endpoints.rtspPort}/${path}"`,
      ].join('\n');
    case 'rtsp_udp':
      return [
        `ffmpeg ${inputClause} \\`,
        `  ${videoEnc} \\`,
        `  ${audioEnc} \\`,
        `  -f rtsp -rtsp_transport udp "rtsp://${endpoints.host}:${endpoints.rtspPort}/${path}"`,
      ].join('\n');
    case 'obs':
      return [
        `[OBS -> 设置 -> 直播 (Enhanced RTMP v2 — 支持 H.264 / HEVC / AV1 / Opus / AAC)]`,
        `服务      : 自定义`,
        `服务器    : rtmp://${endpoints.host}:${endpoints.rtmpPort}/${encodeURIComponent(app)}`,
        `串流密钥  : ${encodeURIComponent(stream)}`,
        ``,
        `[OBS -> 设置 -> 直播 (WHIP 超低延迟 — 支持 H.264 / HEVC / VP8 / VP9 / AV1 + Opus)]`,
        `服务      : WHIP`,
        `服务器    : ${mediaUrl('whip', target)}`,
        ``,
        `[推荐编码参数 (${cliRes.replace('x', '×')} @ ${cliFps}fps)]`,
        `视频编码  : ${cliVideoCodec.toUpperCase()} | 码率控制: CBR ${cliKbps} Kbps | 关键帧间隔: ${cliGopSec} s`,
        `低延迟建议: B帧=0${cliVideoCodec === 'h264' ? ` | Profile: ${cliProfile} | Tune: zerolatency` : ''}`,
      ].join('\n');
    case 'rtsp_play':
      return `ffplay -rtsp_transport tcp ${playFlags}"rtsp://${endpoints.host}:${endpoints.rtspPort}/${path}?${playbackQuery(playback)}"`;
    case 'rtmp_play': {
      const codec = playback?.tracks === 'video' ? undefined : frameAudioCodec(media?.audioCodec);
      const fourcc = codec === 'AC-3' ? 'ac-3' : codec === 'E-AC-3' ? 'ec-3' : undefined;
      const enhanced = fourcc ? `-rtmp_enhanced_codecs ${fourcc} ` : '';
      return `ffplay ${enhanced}${playFlags}"rtmp://${endpoints.host}:${endpoints.rtmpPort}/${path}?${playbackQuery(playback)}"`;
    }
    default: {
      const protocol = httpPlaybackCommands.find(entry => entry.id === cliKind)?.protocol;
      if (!protocol) throw new RangeError('Unknown playback command');
      const options = protocol === 'httpflv' ? { ...playback, flv: flvMode(media, playback) } : playback;
      return `ffplay ${playFlags}${shellQuote(mediaUrl(protocol, target, options))}`;
    }
  }
}
