import type { HttpOutputs, LatencyStats, StallStats } from './common';

// ============================================================================
// Shared RTP Track Snapshots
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
  rtx_ssrc?: number;
  rtx_payload_type?: number;
  rtx_packets_rx?: number;
  rtx_bytes_rx?: number;
  rtx_repaired_pkts?: number;
  rtx_padding_pkts?: number;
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
  rtx_ssrc?: number;
  rtx_payload_type?: number;
  rtx_packets_tx?: number;
  rtx_bytes_tx?: number;
}

// ============================================================================
// WebRTC (`kind = "webrtc_session"`)
// ============================================================================
export interface WebRtcExtMapSnapshot {
  mid?: number;
  abs_send_time?: number;
  transport_wide_cc?: number;
  rtp_stream_id?: number;
  repaired_rtp_stream_id?: number;
}

export interface SimulcastLayerSnapshot {
  rid: string;
  paused: boolean;
  ssrc?: number;
  rtx_ssrc?: number;
  width?: number;
  height?: number;
  bitrate_kbps: number;
  packets_rx: number;
}

export interface WebRtcSignalingSnapshot {
  dtls_setup?: string;
  transport_cc?: boolean;
  extmap?: WebRtcExtMapSnapshot;
  msid_semantic?: string;
  simulcast_rids?: string[];
  video_mid?: string;
  video_codec?: string;
  video_pt?: number;
  video_ssrc?: number;
  video_rtx_pt?: number;
  video_rtx_ssrc?: number;
  video_msid?: string;
  audio_mid?: string;
  audio_codec?: string;
  audio_pt?: number;
  audio_ssrc?: number;
  audio_msid?: string;
  candidate_ips: string[];
}

export interface ChecklistPairSummary {
  local: string;
  remote: string;
  local_type: string;
  remote_type: string;
  state: 'waiting' | 'in_progress' | 'succeeded' | 'failed' | string;
  nominated: boolean;
}

export interface ChecklistSnapshot {
  waiting: number;
  in_progress: number;
  succeeded: number;
  failed: number;
  pairs: ChecklistPairSummary[];
}

export interface IceLiteSnapshot {
  mode?: 'lite' | 'full' | string;
  role?: 'controlling' | 'controlled' | string;
  state?: 'new' | 'checking' | 'connected' | 'completed' | 'disconnected' | 'failed' | string;
  peer_addr?: string;
  selected_transport?: 'udp' | 'tcp' | 'turn_relay' | string;
  selected_pair_types?: string;
  nominated?: boolean;
  stun_rx: number;
  stun_tx: number;
  auth_fail: number;
  restart_count?: number;
  tcp_tx_dropped?: number;
  bind_latency_ms?: number;
  consent_age_ms?: number;
  stun_rtt?: LatencyStats;
  checklist?: ChecklistSnapshot;
}

export type DtlsStageSnapshot =
  | { stage: 'new' }
  | { stage: 'handshaking' }
  | {
      stage: 'connected';
      profile: string;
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
      simulcast_layers?: SimulcastLayerSnapshot[];
      tracks: RtpInboundTrackSnapshot[];
    }
  | {
      mode: 'whep_play';
      tx_bitrate_kbps: number;
      pipeline_latency: LatencyStats;
      pli_freeze_recovery: LatencyStats;
      delivery_stall?: StallStats;
      available_layers?: string[];
      active_layer?: string;
      target_layer?: string;
      layer_switches?: number;
      tracks: RtpOutboundTrackSnapshot[];
    };

export interface LocalWhipStatsSnapshot {
  sampledAtMs: number;
  maxBitrateKbps: number;
  captureWidth?: number;
  captureHeight?: number;
  captureFps?: number;
  availableOutgoingBitrateKbps?: number;
  rttMs?: number;
  localCandidateType?: string;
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
  audioBitrateKbps: number;
  audioPacketsSent: number;
  negotiatedTwcc: boolean;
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
// RTSP (`kind = "rtsp_session"`)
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

export type RtspUdpDropReason = 'queue_expired' | 'send_timeout' | 'short' | 'failed';

export interface RtspUdpDropSample {
  reason: RtspUdpDropReason;
  track_index: number;
  is_rtcp: boolean;
  ssrc?: number;
  sequence_number?: number;
  rtp_timestamp?: number;
  queue_age_ms: number;
  queue_depth: number;
  enqueued_depth: number;
}

export interface RtspUdpDropStats {
  queue_expired: number;
  send_timeout: number;
  short: number;
  failed: number;
  last_drop?: RtspUdpDropSample;
}

export type RtspTrackDirectionSnapshot =
  | {
      direction: 'record';
      rtp?: RtpInboundTrackSnapshot;
      inband_config_updates: number;
      udp_drops?: RtspUdpDropStats;
    }
  | {
      direction: 'play';
      rtp?: RtpOutboundTrackSnapshot;
      pipeline_latency: LatencyStats;
      delivery_stall?: StallStats;
      udp_drops?: RtspUdpDropStats;
    };

export interface RtspTrackSnapshot {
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
// RTMP (`kind = "rtmp_session"`)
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
  object_encoding: string;
  four_cc_list?: string[];
}

export type RtmpModeSnapshot =
  | { mode: 'idle' }
  | {
      mode: 'publish';
      stream_id: string;
      video_codec?: string;
      audio_codec?: string;
      enhanced_flv?: boolean;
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
      video_codec?: string;
      audio_codec?: string;
      enhanced_flv?: boolean;
      video_fps_tx: number;
      audio_fps_tx: number;
      pipeline_latency: LatencyStats;
      delivery_stall?: StallStats;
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
// HTTP-FLV (`kind = "httpflv_session"`)
// ============================================================================
export interface HttpFlvSessionSnapshot {
  publication_id?: string;
  stream_id: string;
  subscribe_id?: string;
  chunk_size: number;
  has_video: boolean;
  has_audio: boolean;
  video_codec?: string;
  audio_codec?: string;
  enhanced_flv?: boolean;
  mod_ex_enabled?: boolean;
  video_sh_sent: boolean;
  audio_sh_sent: boolean;
  tx_bitrate_kbps: number;
  tx_bytes_total: number;
  video_tags: number;
  audio_tags: number;
  script_tags: number;
  pipeline_latency: LatencyStats;
  delivery_stall?: StallStats;
  channel_closed_errors: number;
}

// ============================================================================
// TURN (`kind = "turn_allocation"`)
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

// ============================================================================
// TURN Client (`kind = "turn_client"`)
// ============================================================================
export interface TurnClientSnapshot {
  server_addr: string;
  state: 'idle' | 'allocating' | 'active' | 'refreshing' | 'deallocating' | 'closed' | 'failed' | string;
  relayed_addr?: string;
  mapped_addr?: string;
  lifetime_remaining_s: number;
  stun_rtt: LatencyStats;
  tx_kbps: number;
  rx_kbps: number;
  tx_total_bytes: number;
  rx_total_bytes: number;
  bound_channels: TurnChannelBindingSnapshot[];
}

// ============================================================================
// STUN Server (`kind = "stun_server"`)
// ============================================================================
export interface StunServerSnapshot {
  listen_addr: string;
  transport: 'udp' | 'tcp' | string;
  rx_kbps: number;
  tx_kbps: number;
  rx_total_bytes: number;
  tx_total_bytes: number;
  binding_ok: number;
  err_400: number;
  err_401: number;
  err_403?: number;
  err_420: number;
  err_438: number;
  dropped_bad_fingerprint: number;
  dropped_malformed: number;
  dropped_non_request: number;
}

// ============================================================================
// Media over QUIC (`kind = "moq_session"`)
// ============================================================================
export type MoqUnderlayKind = 'webtransport' | 'raw_quic';
export type MoqSessionRole = 'connecting' | 'publish' | 'play' | 'bidirectional';

export interface MoqTransportSnapshot {
  underlay: MoqUnderlayKind;
  alpn: string;
  negotiated_version: string;
  peer_addr: string;
  path?: string;
  peer_implementation?: string;
  rtt_ms: number;
  cwnd_bytes: number;
  lost_packets: number;
  sent_packets: number;
  congestion_events: number;
  udp_rx_bytes: number;
  udp_tx_bytes: number;
}

export interface MoqControlSnapshot {
  setup_completed: boolean;
  setup_ms?: number;
  requests_rx: number;
  requests_tx: number;
  active_subscriptions: number;
  active_publications: number;
  announced_namespaces: string[];
  groups_reset_dropped: number;
}

export interface MoqTrackSnapshot {
  name: string;
  direction: 'inbound' | 'outbound' | string;
  alias: number;
  codec?: string;
  groups_total: number;
  objects_total: number;
  bytes_total: number;
}

export interface MoqSessionSnapshot {
  tx_bitrate_kbps: number;
  rx_bitrate_kbps: number;
  role: MoqSessionRole;
  stream_id?: string;
  transport: MoqTransportSnapshot;
  control: MoqControlSnapshot;
  bitrate_kbps: number;
  pipeline_latency: LatencyStats;
  delivery_stall?: StallStats;
  tracks: MoqTrackSnapshot[];
}

interface CmafTrackSnapshot {
  stream_id: string;
  publication_id?: string;
  video_codec?: string;
  audio_codec?: string;
  video_frames: number;
  audio_frames: number;
}

export interface CmafIngestSessionSnapshot extends CmafTrackSnapshot {
  rx_bitrate_kbps: number;
  rx_bytes_total: number;
}

export interface HttpFmp4SessionSnapshot extends CmafTrackSnapshot {
  subscribe_id?: string;
  has_video: boolean;
  has_audio: boolean;
  init_sent: boolean;
  tx_bitrate_kbps: number;
  tx_bytes_total: number;
  chunks_sent: number;
  pipeline_latency: LatencyStats;
  delivery_stall?: StallStats;
  channel_closed_errors: number;
}

export interface CmafPackagerSnapshot {
  segment_format?: 'cmaf' | 'mpegts' | 'dash-isoff';
  stream_id: string;
  instance_id: string;
  publication_id: string;
  subscribe_id?: string;
  layer?: string;
  selected_layer?: string;
  tracks: 'auto' | 'audio' | 'video';
  has_video?: boolean;
  has_audio?: boolean;
  init_ready: boolean;
  first_msn?: number;
  current_msn: number;
  latest_msn?: number;
  latest_part?: { msn: number; part_index: number };
  segments_produced: number;
  parts_produced: number;
  bytes_produced: number;
  ended: boolean;
  failed: boolean;
  closed: boolean;
  failure_reason?: string;
  delivery: Pick<HttpOutputs, 'hls' | 'dash'>;
}

interface DatagramSessionSnapshot {
  publication_id: string | null;
  peer_addr: string;
  role: 'publish' | 'play';
  packets_rx: number;
  packets_tx: number;
}

export interface SrtSessionSnapshot extends DatagramSessionSnapshot {
  stream_id: string | null;
  encrypted: boolean;
  latency_ms: number;
  dropped_too_late: number;
}

export interface RistSessionSnapshot extends DatagramSessionSnapshot {
  stream_id?: string;
  profile: string;
  packets_rexmit: number;
  packets_repaired: number;
}

export interface Gb28181SessionSnapshot {
  peer_addr: string;
  stream_id: string;
  publication_id: string;
  role: 'publish';
  transport: 'udp' | 'tcp-active' | 'tcp-passive';
  established: boolean;
  ssrc: number | null;
}
