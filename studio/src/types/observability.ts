/**
 * 1:1 TypeScript definitions mirroring YAMS Rust observability & protocol snapshots.
 */

export interface ProtocolEndpointInfo {
  enabled: boolean;
  port: number;
}

export interface ObservabilityCapabilities {
  prometheus: boolean;
  cpu_stats: boolean;
  cpu_profiling: boolean;
  otlp?: boolean;
}

export interface MonitoringEndpointsInfo {
  service_name: string;
  otlp_enable: boolean;
  otlp_endpoint: string;
  prometheus_url: string;
  grafana_url: string;
  grafana_embed_url: string;
  jaeger_url: string;
}

export interface ServerProtocolsInfo {
  version: string;
  http: ProtocolEndpointInfo;
  rtmp: ProtocolEndpointInfo;
  rtsp: ProtocolEndpointInfo;
  webrtc_udp: ProtocolEndpointInfo;
  capabilities?: ObservabilityCapabilities;
  monitoring?: MonitoringEndpointsInfo;
}

export interface CpuOverheadSnapshot {
  total_cpu_pct: number;
  normalized_cpu_pct: number;
  user_cpu_pct: number;
  system_cpu_pct: number;
  user_time_ms: number;
  system_time_ms: number;
  rss_bytes: number;
  peak_rss_bytes: number;
  thread_count: number;
  voluntary_csw_per_sec: number;
  involuntary_csw_per_sec: number;
  logical_cores: number;
}

export interface CpuModuleShare {
  module: string;
  label: string;
  samples: number;
  pct: number;
}

export interface CpuFunctionHotspot {
  symbol: string;
  module: string;
  self_samples: number;
  self_pct: number;
  cumulative_samples: number;
  cumulative_pct: number;
}

export interface CpuThreadShare {
  thread_name: string;
  samples: number;
  pct: number;
}

export interface CpuProfileReport {
  captured_at_unix_ms: number;
  duration_ms: number;
  frequency_hz: number;
  total_samples: number;
  idle: boolean;
  cpu_before?: CpuOverheadSnapshot | null;
  cpu_after?: CpuOverheadSnapshot | null;
  module_breakdown: CpuModuleShare[];
  top_functions: CpuFunctionHotspot[];
  thread_breakdown: CpuThreadShare[];
  flamegraph_svg: string;
  folded_stacks: string;
  firefox_profile?: Record<string, unknown> | null;
}

export interface OverviewReport {
  uptime_ms: number;
  active_nodes_by_kind: Record<string, number>;
  closed_archived_nodes: number;
  total_events_emitted: number;
  recent_warn_events: number;
  recent_error_events: number;
  cpu?: CpuOverheadSnapshot | null;
}

export type EventLevel = 'info' | 'warn' | 'error';

export interface EventRecord {
  seq: number;
  timestamp_unix_ms: number;
  last_seen_unix_ms: number;
  level: EventLevel;
  domain: string;
  kind: string;
  node?: string;
  stream?: string;
  occurrences: number;
  fields: Record<string, unknown>;
}

export interface NodeMeta {
  id: number;
  kind: string;
  key: string;
  labels?: Record<string, string>;
  created_unix_ms: number;
}

export type NodeLifecycle =
  | { state: 'active' }
  | { state: 'closed'; closed_unix_ms: number; reason: string };

export interface NodeReport<TSnapshot = unknown> {
  meta: NodeMeta;
  uptime_ms: number;
  lifecycle: NodeLifecycle;
  snapshot: TSnapshot;
  recent_events: EventRecord[];
}

export interface StallStats {
  stall_count: number;
  total_stall_ms: number;
  max_stall_ms: number;
  current_freeze_ms: number;
  stall_ratio_60s: number;
}

export interface LatencyStats {
  count: number;
  last_ms: number;
  min_ms: number;
  avg_ms: number;
  p95_ms: number;
  max_ms: number;
}

// ============================================================================
// 1. StreamCenter (`kind = "stream"`)
// ============================================================================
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
  chroma_format?: string;
  bit_depth_luma: number;
  width: number;
  height: number;
  fps_from_sps?: number;
  sps_bits: number;
  pps_present: boolean;
  update_count: number;
}

export interface AudioConfigSnapshot {
  codec: string;
  sample_rate: number;
  channels: number;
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
  ingest_stall: StallStats;
  topology: StreamTopologySnapshot;
  video_config?: VideoConfigSnapshot;
  audio_config?: AudioConfigSnapshot;
  metadata?: MetadataSnapshot;
  gop_and_sync: GopSyncSnapshot;
}

// ============================================================================
// 2. Shared RTP Track Snapshots
// ============================================================================
export interface RtpInboundTrackSnapshot {
  ssrc: number;
  payload_type?: number;
  codec?: string;
  clock_rate: number;
  packets_rx: number;
  bytes_rx: number;
  bitrate_kbps: number;
  fraction_lost: number;
  cumulative_lost: number;
  extended_max_seq: number;
  jitter_ms: number;
  rr_tx_count: number;
  sr_rx_count: number;
  nack_tx_count: number;
  pli_tx_count: number;
  remb_tx_bps?: number;
}

export interface RtpOutboundTrackSnapshot {
  ssrc: number;
  payload_type?: number;
  codec?: string;
  clock_rate: number;
  packets_tx: number;
  bytes_tx: number;
  bitrate_kbps: number;
  history_buffered_pkts: number;
  sr_tx_count: number;
  rr_rx_count: number;
  peer_reported_fraction_lost?: number;
  peer_reported_cumulative_lost?: number;
  rtt_ms?: number;
  nack_rx_count: number;
  retransmitted_pkts: number;
  pli_rx_count: number;
  fir_rx_count: number;
}

// ============================================================================
// 3. WebRTC (`kind = "webrtc_session"`)
// ============================================================================
export interface WebRtcExtMapSnapshot {
  mid?: number;
  abs_send_time?: number;
  transport_wide_cc?: number;
}

export interface WebRtcSignalingSnapshot {
  etag: string;
  dtls_setup?: string;
  transport_cc?: boolean;
  extmap?: WebRtcExtMapSnapshot;
  video_mid?: string;
  video_pt?: number;
  video_ssrc?: number;
  video_fmtp?: string;
  audio_mid?: string;
  audio_pt?: number;
  audio_ssrc?: number;
  audio_fmtp?: string;
  candidate_ips: string[];
}

export interface IceLiteSnapshot {
  local_ufrag: string;
  remote_ufrag: string;
  peer_addr?: string;
  stun_rx: number;
  stun_tx: number;
  auth_fail: number;
  bind_latency_ms?: number;
}

export type DtlsStageSnapshot =
  | { stage: 'new' }
  | { stage: 'handshaking' }
  | {
      stage: 'connected';
      profile: string;
      peer_fingerprint?: string;
      fingerprint_verified: boolean;
      handshake_ms: number;
    }
  | { stage: 'closed' };

export interface SrtpSnapshot {
  profile: string;
  rtp_ok: number;
  rtp_auth_fail: number;
  rtcp_ok: number;
  rtcp_auth_fail: number;
}

export type WebRtcMediaModeSnapshot =
  | {
      mode: 'whip_publish';
      rx_bitrate_kbps: number;
      sps_pps_updates: number;
      twcc_pkts_rx?: number;
      twcc_feedback_tx?: number;
      tracks: RtpInboundTrackSnapshot[];
    }
  | {
      mode: 'whep_play';
      tx_bitrate_kbps: number;
      pipeline_latency: LatencyStats;
      pli_freeze_recovery: LatencyStats;
      delivery_stall: StallStats;
      tracks: RtpOutboundTrackSnapshot[];
    };

export interface LocalWhipStatsSnapshot {
  sampledAtMs: number;
  maxBitrateKbps: number;
  // Capture source (`media-source`)
  captureWidth?: number;
  captureHeight?: number;
  captureFps?: number;
  // Transport / GCC BWE (`candidate-pair`)
  availableOutgoingBitrateKbps?: number;
  rttMs?: number;
  localCandidateType?: string;
  // Video encoder (`outbound-rtp` video)
  encodedWidth?: number;
  encodedHeight?: number;
  encodeFps: number;
  videoBitrateKbps: number;
  targetBitrateKbps?: number;
  qualityLimitationReason: 'none' | 'bandwidth' | 'cpu' | 'other' | string;
  qualityLimitationDurations?: Record<string, number>;
  qualityLimitationResolutionChanges?: number;
  encoderImplementation?: string;
  avgEncodeMs?: number;
  framesEncoded: number;
  keyFramesEncoded: number;
  pliCount: number;
  firCount: number;
  nackCount: number;
  retransmittedPacketsSent: number;
  packetsSent: number;
  // Audio encoder (`outbound-rtp` audio)
  audioBitrateKbps: number;
  audioPacketsSent: number;
  // Negotiated SDP summary
  negotiatedTwcc: boolean;
  offerSdp?: string;
  answerSdp?: string;
}

export interface WebRtcSessionSnapshot {
  role: 'whip_publish' | 'whep_play' | string;
  stream_id: string;
  signaling: WebRtcSignalingSnapshot;
  ice: IceLiteSnapshot;
  dtls: DtlsStageSnapshot;
  srtp?: SrtpSnapshot;
  media: WebRtcMediaModeSnapshot;
}

// ============================================================================
// 4. RTSP (`kind = "rtsp_session"`)
// ============================================================================
export type RtspStandardState = 'init' | 'ready' | 'playing' | 'recording' | 'closed';

export interface RtspMethodCountersSnapshot {
  options: number;
  describe: number;
  announce: number;
  setup: number;
  play: number;
  record: number;
  teardown: number;
  errors: number;
}

export type RtspTrackTransportSnapshot =
  | {
      transport: 'udp';
      client_rtp_port?: number;
      client_rtcp_port?: number;
      server_rtp_port?: number;
      server_rtcp_port?: number;
    }
  | {
      transport: 'tcp_interleaved';
      rtp_channel: number;
      rtcp_channel: number;
    };

export type RtspTrackDirectionSnapshot =
  | {
      direction: 'record';
      rtp?: RtpInboundTrackSnapshot;
      inband_config_updates: number;
    }
  | {
      direction: 'play';
      rtp?: RtpOutboundTrackSnapshot;
      pipeline_latency: LatencyStats;
      delivery_stall: StallStats;
    };

export interface RtspTrackSnapshot {
  control_uri: string;
  media_type: string;
  codec: string;
  payload_type: number;
  transport: RtspTrackTransportSnapshot;
  media: RtspTrackDirectionSnapshot;
}

export interface RtspSessionSnapshot {
  rtsp_session_id?: string;
  peer_addr: string;
  stream_id?: string;
  state: RtspStandardState;
  methods: RtspMethodCountersSnapshot;
  tracks: RtspTrackSnapshot[];
}

// ============================================================================
// 5. RTMP (`kind = "rtmp_session"`)
// ============================================================================
export interface RtmpHandshakeSnapshot {
  completed: boolean;
  handshake_ms?: number;
}

export interface RtmpChunkSnapshot {
  in_chunk_size: number;
  out_chunk_size: number;
  window_ack_size?: number;
  peer_bandwidth?: number;
}

export interface RtmpConnectSnapshot {
  app: string;
  tc_url: string;
  flash_version: string;
  object_encoding: string;
  four_cc_list?: string[];
}

export type RtmpModeSnapshot =
  | { mode: 'idle' }
  | {
      mode: 'publish';
      stream_id: string;
      video_sh_rx: number;
      audio_sh_rx: number;
      metadata_rx: number;
      video_fps_rx: number;
      audio_fps_rx: number;
    }
  | {
      mode: 'play';
      stream_id: string;
      subscribe_id: string;
      video_fps_tx: number;
      audio_fps_tx: number;
      pipeline_latency: LatencyStats;
      delivery_stall: StallStats;
    };

export interface RtmpSessionSnapshot {
  peer_addr?: string;
  handshake: RtmpHandshakeSnapshot;
  chunk: RtmpChunkSnapshot;
  connect?: RtmpConnectSnapshot;
  io_rx_kbps: number;
  io_tx_kbps: number;
  mode: RtmpModeSnapshot;
}

// ============================================================================
// 6. HTTP-FLV (`kind = "httpflv_session"`)
// ============================================================================
export interface HttpFlvSessionSnapshot {
  stream_id: string;
  subscribe_id?: string;
  chunk_size: number;
  has_video: boolean;
  has_audio: boolean;
  video_sh_sent: boolean;
  audio_sh_sent: boolean;
  tx_bitrate_kbps: number;
  tx_bytes_total: number;
  video_tags: number;
  audio_tags: number;
  script_tags: number;
  pipeline_latency: LatencyStats;
  delivery_stall: StallStats;
  channel_closed_errors: number;
}

// ============================================================================
// 7. TURN (`kind = "turn_allocation"`)
// ============================================================================
export interface TurnChannelBindingSnapshot {
  channel_number: number;
  peer_addr: string;
}

export interface TurnSubTablesSnapshot {
  permitted_peer_ips: string[];
  channel_bindings: TurnChannelBindingSnapshot[];
}

export interface TurnAllocationSnapshot {
  five_tuple: string;
  relayed_addr: string;
  username: string;
  expiry_epoch_ms: number;
  lifetime_remaining_s: number;
  sub_tables: TurnSubTablesSnapshot;
  client_to_peer_send_kbps: number;
  client_to_peer_channel_kbps: number;
  client_to_peer_total_bytes: number;
  peer_to_client_kbps: number;
  peer_to_client_total_bytes: number;
  dropped_unauthorized_peer: number;
}
