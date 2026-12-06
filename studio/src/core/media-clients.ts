/**
 * Browser-native media protocol clients for YAMS, organized under `@/core/media/*`:
 * - WebRTC WHIP Publisher (`whip-client.ts`)
 * - WebRTC WHEP Player (`whep-client.ts`)
 * - HTTP-FLV Player via `mpegts.js` (`httpflv-client.ts`)
 * - WebAudio Stereo VU Meter (`audio-meter.ts`)
 */
export * from './media/webrtc-utils';
export * from './media/whip-client';
export * from './media/whep-client';
export * from './media/httpflv-client';
export * from './media/moq-publish-client';
export * from './media/moq-play-client';
export * from './media/audio-meter';
