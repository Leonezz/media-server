import type { StallStats } from './common';

export interface PublisherEndpointSnapshot {
  protocol: string;
  session_id?: string;
  peer_addr?: string;
}

export interface SubscriberEndpointSnapshot {
  subscribe_id: string;
  protocol: string;
  session_id?: string;
  peer_addr?: string;
  video_frames_sent: number;
  audio_frames_sent: number;
  script_frames_sent: number;
  send_failures: number;
  queue_backlog?: number;
  queue_capacity?: number;
  first_video_ms?: number;
  first_audio_ms?: number;
}

export interface StreamTopologySnapshot {
  publisher: PublisherEndpointSnapshot;
  subscribers: SubscriberEndpointSnapshot[];
}

export interface VideoConfigSnapshot {
  codec: string;
  profile_idc: number;
  profile_name: string;
  level_idc: number;
  level_label?: string;
  tier?: string;
  chroma_format?: string;
  bit_depth_luma: number;
  width: number;
  height: number;
  fps_from_sps?: number;
  sps_bits: number;
  vps_present?: boolean;
  pps_present: boolean;
  update_count: number;
}

export interface AudioConfigSnapshot {
  codec: string;
  sample_rate: number;
  channels: number;
  channel_layout?: string;
  samples_per_frame?: number;
  bit_depth: number;
  profile: string;
  update_count: number;
}

export interface MetadataSnapshot {
  video_codec?: string;
  audio_codec?: string;
  width?: number;
  height?: number;
  frame_rate?: number;
  video_data_rate?: number;
  audio_data_rate?: number;
  audio_sample_rate?: number;
  audio_channels?: number;
}

export interface GopSyncSnapshot {
  cached_gops: number;
  buffered_video_frames: number;
  buffered_audio_frames: number;
  current_gop_duration_ms: number;
  last_keyframe_ms_ago?: number;
  av_skew_ms?: number;
  mix_queue_len: number;
  mix_queue_peak?: number;
  ingest_queue_len?: number;
  ingest_queue_capacity?: number;
  ingest_queue_peak?: number;
  subscriber_queue_max_backlog?: number;
  av_sync_adjustments_video: number;
  av_sync_adjustments_audio: number;
  non_keyframe_drops: number;
  keyframe_requests_forwarded: number;
  keyframe_requests_throttled: number;
}

export interface StreamSnapshot {
  publication_id: string;
  app: string;
  stream_name: string;
  video_fps: number;
  video_bitrate_kbps: number;
  video_frames_total: number;
  audio_fps: number;
  audio_bitrate_kbps: number;
  audio_frames_total: number;
  first_video_frame_ms?: number;
  first_keyframe_ms?: number;
  first_audio_frame_ms?: number;
  ingest_stall?: StallStats;
  topology: StreamTopologySnapshot;
  video_config?: VideoConfigSnapshot;
  audio_config?: AudioConfigSnapshot;
  metadata?: MetadataSnapshot;
  gop_and_sync: GopSyncSnapshot;
}
