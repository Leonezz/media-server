mod rtp_parameters;
mod ts_parameters;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ops::Range,
    time::Instant,
};

use analyzer_core::{RtpUnitLinks, TapUnitBinding, TapUnitKind};
use analyzer_inputs::{
    AnalysisSession, AnalyzerError, ByteSource, ClockDomain, CodecKind, DeliveryEvidence,
    DeliverySource, DeliveryStep, DemuxedVideo, FrameId, FrameKind, FrameTime, HttpPartKind,
    InputFormat, InspectTarget, MediaFrame, MediaTrack, PacketId, PacketRecord, RtpCodec,
    RtpDecision, RtpEvidence, RtpMediaKind, SessionBuilder, SessionOrigin, SignalingEvent,
    SignalingId, TrackId, TrackKind, TransportEvent, TransportId, VideoInput, WireMediaMapping,
    WireRecord,
    ingest::{
        IngestDraft, LocalDelivery, RtpConflict, RtpObservation, RtpUpdate,
        flv::FlvTagIndexer,
        moq::{self, MoqSignaling},
        mp4::{self, LocatedFrame, Mp4BoxPosition, Mp4Delivery, Mp4Stream},
        mpegts::{VvcIdentity, VvcTransport},
        signaling::redacted_rtsp_message,
    },
    source::ByteSourceBuilder,
};
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        HttpBodyKind, HttpResponseLane, ManifestKind, TapBoxPosition, TapDeliveryStep, TapDir,
        TapEvent, TapFrameSource, TapHandshakeEvent, TapMoqDelivery, TapQosEvent, TapRtpCodec,
        TapRtpSource, TapSignalingEvent, TapTransportKind, TapUnitId,
    },
};
use flv_formats::{file, header::FLVHeader, tag::flv_tag_header::FLVTagType};
use httpflv_client::engine::FlvStreamDemuxConfig;
use media_core::MediaFrame as StreamMediaFrame;
use tokio_util::bytes::{BufMut, Bytes, BytesMut};
use wire_codec::{ByteWriter, WireEncode};
use yams_diagnostics::{ContextError, Diagnostic, FailureCount, frame, log_failure};

fn wire_direction(direction: TapDir) -> analyzer_core::WireDirection {
    match direction {
        TapDir::Rx => analyzer_core::WireDirection::Rx,
        TapDir::Tx => analyzer_core::WireDirection::Tx,
    }
}

fn summarize_rtcp(direction: TapDir, payload: &[u8]) -> String {
    use rtp_formats::rtcp::{
        RtcpPacket,
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        feedback::RtcpFeedbackPacket,
    };
    let dir = match direction {
        TapDir::Tx => "Tx",
        TapDir::Rx => "Rx",
    };
    let Ok(compound) =
        RtcpCompoundPacket::decode_exact_with_mode(payload, RtcpValidationMode::ReducedSize)
    else {
        return format!("RTCP {dir} Compound ({}B)", payload.len());
    };
    let mut labels = Vec::with_capacity(compound.packets().len());
    for pkt in compound.packets() {
        let label = match pkt {
            RtcpPacket::SenderReport(_) => "SR",
            RtcpPacket::ReceiverReport(_) => "RR",
            RtcpPacket::SourceDescription(_) => "SDES",
            RtcpPacket::Bye(_) => "BYE",
            RtcpPacket::App(_) => "APP",
            RtcpPacket::TransportFeedback(fb) | RtcpPacket::PayloadFeedback(fb) => match fb {
                RtcpFeedbackPacket::Nack(_) => "NACK",
                RtcpFeedbackPacket::Twcc(_) => "TWCC",
                RtcpFeedbackPacket::Pli(_) => "PLI",
                RtcpFeedbackPacket::Fir(_) => "FIR",
                RtcpFeedbackPacket::Remb(_) => "REMB",
                RtcpFeedbackPacket::Unknown { .. } => "FB",
            },
        };
        labels.push(label);
    }
    format!("RTCP {dir} [{}] ({}B)", labels.join("+"), payload.len())
}

/// The sink and the wire tap can publish in either order. Session-local IDs refer to
/// different address spaces, and one packet can be shared by several media frames.
#[derive(Default)]
struct PendingFrame {
    frame: Option<FrameId>,
    units: Option<Vec<TapUnitId>>,
    missing_fragments: u16,
    source: Option<TapFrameSource>,
}

impl PendingFrame {
    fn ts_pid(&self) -> Option<u16> {
        match &self.source {
            Some(TapFrameSource::MpegTsVideo(video)) => Some(video.pid),
            Some(TapFrameSource::MpegTsVvc(vvc)) => Some(vvc.pid),
            Some(TapFrameSource::MpegTsVvcConfig { pid, .. }) => Some(*pid),
            _ => None,
        }
    }
}

/// Only the sink establishes delivery order. A lineage by itself may belong
/// to a frame filtered by the client. Each pending video in the capture
/// budget owns one sequence number, either awaiting its PID or in that PID's
/// queue. No second copy of the frame or of its source is retained.
#[derive(Default)]
struct TsDeliveries {
    frames: HashMap<u64, StreamMediaFrame>,
    awaiting_pid: VecDeque<u64>,
    by_pid: BTreeMap<Option<u16>, VecDeque<u64>>,
    last_video_config: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TsStage {
    Collecting,
    EndOfCapture,
}

#[derive(Default)]
struct Lineage {
    units: HashMap<TapUnitId, TapUnitBinding<PacketId>>,
    frames: HashMap<u64, PendingFrame>,
    // Only frames awaiting their source. Neither published media nor dropped
    // ABR probe samples need a second copy of an access unit.
    mp4_media: HashMap<u64, StreamMediaFrame>,
    waiting: HashMap<TapUnitId, Vec<u64>>,
    waiting_rtp: HashMap<TapUnitId, Vec<TransportId>>,
    // CaptureWriter enqueues the accepted frame before start_send returns.
    // The driver has exactly one in-flight submission. Never search an older
    // frame with the same sequence when a retained config is replayed.
    accepted: Option<(u64, FrameId)>,
    flushing: Option<(u64, u64, FrameId)>,
}

impl Lineage {
    fn binding(&self, unit: TapUnitId) -> TapUnitBinding<PacketId> {
        self.units.get(&unit).copied().unwrap_or_default()
    }

    /// An earlier decision may reserve a receiver without a packet.
    fn packet(&self, unit: &TapUnitId) -> Option<PacketId> {
        self.units.get(unit).and_then(TapUnitBinding::observed)
    }
}

/// Checked before appending bytes, committed only after the packet record.
struct PreparedPacket {
    unit: TapUnitId,
    binding: TapUnitBinding<PacketId>,
}

impl PreparedPacket {
    fn id(&self) -> PacketId {
        self.binding.observed().expect("prepared physical unit")
    }
}

/// Appending a batch never mutates the bytes seen by previously published sessions.
/// Only the small reconstructed FLV preamble changes as new tracks appear.
#[derive(Default)]
struct CaptureBytes {
    flv_header: Option<FLVHeader>,
    frozen: ByteSourceBuilder,
    pending: BytesMut,
}

impl CaptureBytes {
    fn len(&self) -> usize {
        self.flv_header.map_or(0, |_| file::MIN_PREAMBLE_LEN)
            + self.frozen.len()
            + self.pending.len()
    }

    fn append(&mut self, data: &[u8]) -> Range<usize> {
        let start = self.len();
        self.pending.extend_from_slice(data);
        start..self.len()
    }

    fn append_shared(&mut self, bytes: Bytes) -> Range<usize> {
        let start = self.len();
        if !self.pending.is_empty() {
            self.frozen.push(self.pending.split().freeze());
        }
        self.frozen.push(bytes);
        start..self.len()
    }

    fn snapshot(&mut self, name: &str) -> ByteSource {
        if !self.pending.is_empty() {
            self.frozen.push(self.pending.split().freeze());
        }
        let header = self.flv_header.map_or_else(Bytes::new, |h| {
            let mut bytes = BytesMut::with_capacity(file::MIN_PREAMBLE_LEN);
            let mut writer = ByteWriter::new(&mut bytes);
            h.encode(&mut writer).expect("fixed-width FLV header");
            writer.write_u32_be(0);
            bytes.freeze()
        });
        self.frozen.snapshot(name, header)
    }
}

fn http_head(
    direction: TapDir,
    status_code: Option<u16>,
    raw_head: &[u8],
) -> (HttpPartKind, String) {
    if direction == TapDir::Tx {
        let method = raw_head
            .split(|&b| b == b' ')
            .next()
            .and_then(|token| std::str::from_utf8(token).ok())
            .filter(|method| {
                matches!(
                    *method,
                    "GET" | "POST" | "HEAD" | "OPTIONS" | "PUT" | "PATCH" | "DELETE" | "CONNECT"
                )
            });
        (
            HttpPartKind::Request,
            method.map_or_else(
                || "Request".to_owned(),
                |method| format!("{method} request"),
            ),
        )
    } else {
        (
            HttpPartKind::Response,
            status_code.map_or_else(
                || "Invalid or incomplete response".to_owned(),
                |status| format!("{status} response"),
            ),
        )
    }
}

/// Keep references to the observed fragments until the boundary arrives. A
/// declared size is untrusted and must never determine allocation capacity.
struct PendingChunk {
    timestamp_us: i64,
    declared: usize,
    line: Bytes,
    data: Vec<Bytes>,
    data_len: usize,
}

impl PendingChunk {
    fn join(self, suffix: Bytes) -> (Bytes, Range<usize>) {
        let data_range = self.line.len()..self.line.len() + self.data_len;
        if self.data.is_empty() && suffix.is_empty() {
            return (self.line, data_range);
        }
        let mut bytes = BytesMut::with_capacity(data_range.end + suffix.len());
        bytes.extend_from_slice(&self.line);
        for part in self.data {
            bytes.extend_from_slice(&part);
        }
        bytes.extend_from_slice(&suffix);
        (bytes.freeze(), data_range)
    }
}

/// Box completion and chunk completion can arrive in either order. Keep a
/// descriptor until all its bytes are in complete (or terminal) HTTP records.
struct PendingBox {
    timestamp_us: i64,
    id: TapUnitId,
    box_type: [u8; 4],
    position: Option<TapBoxPosition>,
    range: Range<usize>,
}

struct PendingTsPacket {
    timestamp_us: i64,
    id: TapUnitId,
    range: Range<usize>,
    pid: u16,
    cc: u8,
    pusi: bool,
    discontinuity: bool,
}

enum PendingMedia {
    Box(PendingBox),
    TsPacket(PendingTsPacket),
}

struct MediaResponse {
    window: Range<usize>,
    base_offset: usize,
    next_box: usize,
    pending: VecDeque<PendingMedia>,
}

#[derive(Default)]
struct LivePsiAssembler {
    buf: Vec<u8>,
    ranges: Vec<Range<usize>>,
    active: bool,
}

impl LivePsiAssembler {
    fn clear(&mut self) {
        self.buf.clear();
        self.ranges.clear();
        self.active = false;
    }

    fn push(
        &mut self,
        payload: &[u8],
        payload_start: usize,
        pusi: bool,
    ) -> Vec<(Bytes, Vec<Range<usize>>)> {
        let mut completed = Vec::new();
        let max_len = usize::from(mpegts_formats::MAX_PSI_SECTION_LEN) + 3;
        if pusi {
            let Ok((filler, rest)) = mpegts_formats::strip_psi_pointer(payload) else {
                self.clear();
                return completed;
            };
            let rest_start = payload_start + 1 + filler.len();
            if self.active && !filler.is_empty() && self.buf.len() + filler.len() <= max_len {
                self.buf.extend_from_slice(filler);
                self.ranges
                    .push((payload_start + 1)..(payload_start + 1 + filler.len()));
                if let Ok(Some(total)) = mpegts_formats::psi_section_total_len(&self.buf)
                    && self.buf.len() >= total
                {
                    let sec = Bytes::copy_from_slice(&self.buf[..total]);
                    let ranges = trim_byte_ranges(&self.ranges, total);
                    completed.push((sec, ranges));
                }
            }
            self.clear();
            let mut cursor = 0usize;
            while cursor < rest.len() && rest[cursor] != 0xFF {
                let avail = &rest[cursor..];
                if avail.len() < 3 {
                    self.active = true;
                    self.buf.extend_from_slice(avail);
                    self.ranges
                        .push((rest_start + cursor)..(rest_start + rest.len()));
                    break;
                }
                let Ok(Some(total)) = mpegts_formats::psi_section_total_len(avail) else {
                    self.clear();
                    break;
                };
                if total > max_len {
                    self.clear();
                    break;
                }
                if avail.len() >= total {
                    completed.push((
                        Bytes::copy_from_slice(&avail[..total]),
                        std::iter::once((rest_start + cursor)..(rest_start + cursor + total))
                            .collect(),
                    ));
                    cursor += total;
                } else {
                    self.active = true;
                    self.buf.extend_from_slice(avail);
                    self.ranges
                        .push((rest_start + cursor)..(rest_start + rest.len()));
                    break;
                }
            }
            return completed;
        }
        if !self.active || self.buf.len() + payload.len() > max_len {
            if self.buf.len() + payload.len() > max_len {
                self.clear();
            }
            return completed;
        }
        self.buf.extend_from_slice(payload);
        self.ranges
            .push(payload_start..(payload_start + payload.len()));
        if let Ok(Some(total)) = mpegts_formats::psi_section_total_len(&self.buf)
            && self.buf.len() >= total
        {
            let sec = Bytes::copy_from_slice(&self.buf[..total]);
            let ranges = trim_byte_ranges(&self.ranges, total);
            self.clear();
            completed.push((sec, ranges));
        }
        completed
    }
}

fn trim_byte_ranges(ranges: &[Range<usize>], max_bytes: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut remaining = max_bytes;
    for r in ranges {
        if remaining == 0 {
            break;
        }
        let take = r.len().min(remaining);
        if take > 0 {
            out.push(r.start..(r.start + take));
            remaining -= take;
        }
    }
    out
}

#[derive(Default)]
struct HttpProgress {
    chunk: usize,
    pending: Option<PendingChunk>,
    body_offset: usize,
    /// Only a successful HTTP-FLV response is demuxed. Its header can straddle
    /// several HTTP records and carry an extended data_offset.
    flv_header: Option<[u8; FLVHeader::LEN]>,
    media: Option<MediaResponse>,
}

/// Concurrent responses share the arrival-ordered wire log, never a body
/// cursor. These queues retain only references to already admitted records.
#[derive(Default)]
struct PairedHttp {
    chunk: usize,
    open_chunk: Option<(TransportId, usize)>,
    body_offset: usize,
    window: Option<Range<usize>>,
    parts: VecDeque<(TransportId, Range<usize>)>,
    selected: usize,
    boxes: VecDeque<PendingBox>,
    stream: Option<TapUnitId>,
}

impl HttpProgress {
    fn map_payload(
        &mut self,
        bytes: &Bytes,
        data_range: Range<usize>,
        source: &mut CaptureBytes,
    ) -> Option<WireMediaMapping> {
        let start = self.body_offset;
        self.body_offset += data_range.len();
        if let Some(media) = &self.media {
            let first = start.max(media.window.start);
            let end = self.body_offset.min(media.window.end);
            if first >= end {
                return None;
            }
            let wire_start = data_range.start + (first - start);
            let selected = bytes.slice(wire_start..wire_start + (end - first));
            return Some(WireMediaMapping {
                wire_start,
                source: source.append_shared(selected),
            });
        }
        let data = &bytes[data_range.clone()];
        let header = self.flv_header.as_mut()?;
        if data.is_empty() {
            return None;
        }
        if start < header.len() {
            let n = data.len().min(header.len() - start);
            header[start..start + n].copy_from_slice(&data[..n]);
        }
        if self.body_offset < header.len() {
            return None;
        }
        let record = file::preamble(header).ok()??;
        if record.prefix.data_offset() > FlvStreamDemuxConfig::default().max_header_data_offset {
            return None;
        }
        // Only the suffix after the original preamble maps to the reconstructed
        // source. Its synthetic header has no extension.
        let preamble = record.wire_len();
        let reconstructed = file::MIN_PREAMBLE_LEN;
        (self.body_offset > preamble).then(|| WireMediaMapping {
            wire_start: data_range.start + preamble.saturating_sub(start),
            source: reconstructed + start.saturating_sub(preamble)
                ..reconstructed + (self.body_offset - preamble),
        })
    }
}

#[derive(Default)]
struct VideoState {
    demuxed: DemuxedVideo,
    // LiveBacklog only retains the latest header. The sequence identifies
    // the original delivery even when another publication has identical bytes.
    rtp_configuration: Option<(u64, FrameId)>,
}

/// Incrementally index a single capture. The client supplies actual FLV tags for
/// HTTP-FLV. Other transports retain packets and reconstructed media separately.
pub struct LiveSessionAccumulator {
    flv_failures: FailureCount,
    delivery_failures: FailureCount,
    observation_failures: FailureCount,
    mp4_failures: SampleFailures,
    name: String,
    format: InputFormat,
    origin: SessionOrigin,
    wire_buf: CaptureBytes,
    start_instant: Instant,
    draft: IngestDraft,
    builder: SessionBuilder,
    flv: FlvTagIndexer,
    mp4: Mp4Delivery,
    mp4_streams: HashMap<TapUnitId, Mp4Stream>,
    ts_epoch: u64,
    ts_vvc: analyzer_inputs::ingest::mpegts::VvcIndex,
    ts_video_tracks: HashMap<(u16, CodecKind), TrackId>,
    ts_parameters: ts_parameters::VideoSources,
    ts_delivered: usize,
    ts_pmt_pid: Option<u16>,
    ts_pat_asm: LivePsiAssembler,
    ts_pmt_asm: LivePsiAssembler,
    ts_media: TsDeliveries,
    ts_video_cfg: HashMap<TrackId, FrameId>,
    ts_audio_cfg: HashMap<TrackId, FrameId>,
    ts_audio_tracks: HashMap<CodecKind, TrackId>,
    ts_audio_cursors: HashMap<TrackId, Option<(PacketId, usize)>>,
    http: HttpProgress,
    paired: HashMap<HttpResponseLane, PairedHttp>,
    lineage: Lineage,
    video_track_idx: Option<usize>,
    rtsp_video_tracks: HashMap<String, TrackId>,
    video_states: HashMap<TrackId, VideoState>,
    audio_track_idx: Option<usize>,
    audio: analyzer_inputs::DemuxedAudio,
    sig_track_idx: Option<usize>,
    gop_index: u32,
    published_frames: usize,
    published_packets: usize,
    published_transport: usize,
}

// A live viewer can keep the next sample. A local recording must account
// for every delivered frame and return the first indexing error to its owner.
enum SampleFailures {
    Live(FailureCount),
    Recording(Option<AnalyzerError>),
}

impl LiveSessionAccumulator {
    pub(crate) fn recording(name: impl Into<String>) -> Self {
        Self {
            mp4_failures: SampleFailures::Recording(None),
            ..Self::new(name, analyzer_inputs::formats::MP4)
        }
    }

    pub(crate) fn check_recording(&mut self) -> analyzer_core::AnalyzerResult<()> {
        if let SampleFailures::Recording(error) = &mut self.mp4_failures
            && let Some(error) = error.take()
        {
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn for_capture(
        name: impl Into<String>,
        protocol: analyzer_core::LiveProtocol,
        transport: analyzer_core::CaptureTransport,
        delivery: analyzer_core::CaptureDelivery,
    ) -> Self {
        use analyzer_inputs::formats::{FLV, MP4, MPEG_TS};

        let format = protocol.input_format();
        let mut live = Self::new(name, format);
        live.draft.live_source = Some(analyzer_core::LiveSource {
            protocol,
            transport,
            delivery,
            // HLS chooses between ISO BMFF and TS once media arrives.
            container: (protocol != analyzer_inputs::protocols::HLS
                && [FLV, MP4, MPEG_TS].contains(&format))
            .then_some(format),
        });
        live
    }

    pub fn new(name: impl Into<String>, format: InputFormat) -> Self {
        let name = name.into();
        let name = if name.contains("://") {
            crate::capture::redact_url(&name)
        } else {
            name
        };
        let mut draft = IngestDraft::default();
        let mut wire_buf = CaptureBytes::default();
        let origin = if format == analyzer_inputs::formats::FLV {
            // The HTTP client consumes the preamble. Reconstruct the standard nine-byte
            // header and PreviousTagSize0, updating the audio/video bits as tags arrive.
            wire_buf.flv_header = Some(FLVHeader::new(false, false));
            draft.container_header_range = Some(0..FLVHeader::LEN);
            SessionOrigin::Reconstructed
        } else {
            SessionOrigin::LiveTransport
        };
        if format == analyzer_inputs::formats::MPEG_TS {
            analyzer_inputs::ingest::mpegts::install_live_mpegts(&mut draft);
        }
        Self {
            name,
            format,
            origin,
            wire_buf,
            start_instant: Instant::now(),
            draft,
            builder: SessionBuilder::new(format, origin),
            flv: FlvTagIndexer::default(),
            mp4: Mp4Delivery::default(),
            mp4_streams: HashMap::new(),
            ts_epoch: 0,
            ts_vvc: Default::default(),
            ts_video_tracks: HashMap::new(),
            ts_parameters: Default::default(),
            ts_delivered: 0,
            ts_pmt_pid: None,
            ts_pat_asm: LivePsiAssembler::default(),
            ts_pmt_asm: LivePsiAssembler::default(),
            ts_media: TsDeliveries::default(),
            ts_video_cfg: HashMap::new(),
            ts_audio_cfg: HashMap::new(),
            ts_audio_tracks: HashMap::new(),
            ts_audio_cursors: HashMap::new(),
            flv_failures: FailureCount::default(),
            delivery_failures: FailureCount::default(),
            observation_failures: FailureCount::default(),
            mp4_failures: SampleFailures::Live(FailureCount::default()),
            http: HttpProgress::default(),
            paired: HashMap::new(),
            lineage: Lineage::default(),
            video_track_idx: None,
            rtsp_video_tracks: HashMap::new(),
            video_states: HashMap::new(),
            audio_track_idx: None,
            audio: analyzer_inputs::DemuxedAudio::default(),
            sig_track_idx: None,
            gop_index: 0,
            published_frames: 0,
            published_packets: 0,
            published_transport: 0,
        }
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        (
            self.draft.frames.len(),
            self.draft.packets.len(),
            self.wire_buf.len(),
        )
    }

    fn resolve_mp4(&mut self, seq: u64) {
        let Some(pending) = self.lineage.frames.get(&seq) else {
            return;
        };
        let (Some(TapFrameSource::IsoBmff(source)), Some(units)) =
            (pending.source.as_ref(), pending.units.as_ref())
        else {
            return;
        };
        let source = *source;
        let Some(init) = self.lineage.packet(&source.init) else {
            return;
        };
        if !self.lineage.mp4_media.contains_key(&seq) {
            return;
        }
        let Some(packets) = units
            .iter()
            .map(|p| self.lineage.packet(p))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let frame = self
            .lineage
            .mp4_media
            .remove(&seq)
            .expect("pending MP4 frame");
        self.lineage.frames.remove(&seq);
        let located = LocatedFrame {
            init,
            source: source.sample,
            discontinuity_sequence: source.discontinuity_sequence,
            packets,
            frame,
        };
        match self.mp4.attach(&mut self.draft, located) {
            Ok(id)
                if self.draft.frames[id.0 as usize]
                    .packet_ids
                    .iter()
                    .any(|p| (p.0 as usize) < self.published_packets) =>
            {
                // A late client alignment changes the derived clocks,
                // but never the stored SampleClock or an earlier snapshot.
                self.builder.reset_diagnostics();
            }
            Ok(_) => {}
            Err(error) => match &mut self.mp4_failures {
                SampleFailures::Live(failures) => {
                    if let Some(count) = failures.record() {
                        log_failure!(
                            WARN,
                            "analyzer.index_mp4",
                            &error,
                            error.diagnostic_or("mp4.sample"),
                            "Skipped ISO BMFF sample with invalid source",
                            count = count,
                            frame_seq = seq,
                            track_id = source.sample.track_id,
                            init = init.0
                        );
                    }
                }
                SampleFailures::Recording(first) => {
                    first.get_or_insert_with(|| {
                        let context = frame!(
                            "recording.index_sample",
                            frame_seq = seq,
                            track_id = source.sample.track_id,
                            init = init.0
                        )
                        .with_reason(error.diagnostic());
                        ContextError::with_frame(error, context)
                            .into_variant(AnalyzerError::RecordingSample)
                    });
                }
            },
        }
    }

    fn record_box(
        &mut self,
        prepared: PreparedPacket,
        box_type: [u8; 4],
        range: Range<usize>,
        ts_us: i64,
        position: Option<TapBoxPosition>,
    ) {
        let packet = mp4::push_box(&mut self.draft, box_type, range, ts_us);
        debug_assert_eq!(packet, prepared.id());
        let id = prepared.unit;
        let source = self.wire_buf.snapshot("");
        let stream = position.map_or(TapUnitId(0), |p| p.stream);
        let packet_for = |unit| {
            if unit == id {
                Some(packet)
            } else {
                self.lineage.packet(&unit)
            }
        };
        let position = position.map(|p| Mp4BoxPosition {
            stream: packet_for(p.stream).unwrap_or(packet),
            init: p.init.and_then(packet_for),
            epoch: p.discontinuity_sequence,
            offset: p.offset,
        });
        let first = self.draft.frames.len();
        if let Err(error) = self.mp4_streams.entry(stream).or_default().index_box(
            &mut self.draft,
            &source,
            packet,
            position,
            &mut (),
        ) {
            match &mut self.mp4_failures {
                SampleFailures::Live(failures) => {
                    if let Some(count) = failures.record() {
                        log_failure!(
                            WARN,
                            "analyzer.index_mp4_box",
                            &error,
                            error.diagnostic_or("mp4.box"),
                            "Cannot index captured ISO BMFF box",
                            count = count,
                            packet_id = packet.0
                        );
                    }
                }
                SampleFailures::Recording(first) => {
                    first.get_or_insert(error);
                }
            }
        }
        if self.draft.frames.range(first..).any(|frame| {
            frame
                .packet_ids
                .iter()
                .any(|p| (p.0 as usize) < self.published_packets)
        }) {
            self.builder.mark_prefix_changed();
        }
        // Resolve callbacks only after publishing every sample in the box.
        self.record_packet(prepared);
    }

    fn prepare_packet(&mut self, unit: TapUnitId, kind: TapUnitKind) -> Option<PreparedPacket> {
        let packet = PacketId(self.observation_id(self.draft.packets.len())?);
        let binding = self
            .lineage
            .binding(unit)
            .observe(kind, packet)
            .inspect_err(|error| self.reject_observation(error, "tap.unit_conflict"))
            .ok()?;
        self.draft
            .container_configs
            .record_rtp_packet(&binding)
            .inspect_err(|error| self.reject_observation(error, "rtp.unit_conflict"))
            .ok()?;
        Some(PreparedPacket { unit, binding })
    }

    fn record_packet(&mut self, prepared: PreparedPacket) {
        let packet = prepared.id();
        let PreparedPacket { unit, binding } = prepared;
        self.lineage.units.insert(unit, binding);
        if let Some(records) = self.lineage.waiting_rtp.remove(&unit) {
            for id in records {
                self.draft
                    .container_configs
                    .link_rtp_packet(id, unit.0, packet);
            }
            self.builder.mark_prefix_changed();
        }
        for seq in self.lineage.waiting.remove(&unit).unwrap_or_default() {
            self.resolve_frame(seq);
        }
    }

    fn ensure_mpegts(&mut self) {
        if self.format == analyzer_inputs::formats::MPEG_TS {
            return;
        }
        if self.draft.frames.is_empty() && self.draft.packets.is_empty() {
            self.format = analyzer_inputs::formats::MPEG_TS;
            if let Some(source) = &mut self.draft.live_source {
                source.container = Some(self.format);
            }
            self.builder = SessionBuilder::new(analyzer_inputs::formats::MPEG_TS, self.origin);
            analyzer_inputs::ingest::mpegts::install_live_mpegts(&mut self.draft);
        }
    }

    fn resolve_ts(&mut self, seq: u64) {
        let Some(media) = self.ts_media.frames.get(&seq) else {
            return;
        };
        if !media.is_video() {
            self.try_resolve_ts(seq, TsStage::Collecting);
            return;
        }
        if self.ts_media.awaiting_pid.front() != Some(&seq) {
            // A late packet only wakes the head of its own track.
            if let Some(pending) = self.lineage.frames.get(&seq) {
                let pid = pending.ts_pid();
                if self.ts_media.by_pid.get(&pid).and_then(VecDeque::front) == Some(&seq) {
                    self.drain_ts_video(pid, TsStage::Collecting);
                }
            }
            return;
        }

        // The sink can precede FrameLineage. Assign the contiguous prefix
        // before letting packets from unrelated PIDs progress independently.
        while let Some(&next) = self.ts_media.awaiting_pid.front()
            && let Some(pending) = self.lineage.frames.get(&next)
        {
            let pid = pending.ts_pid();
            self.ts_media.awaiting_pid.pop_front();
            // In-order capture needs no per-track queue.
            if self.ts_media.by_pid.contains_key(&pid)
                || !self.try_resolve_ts(next, TsStage::Collecting)
            {
                self.ts_media.by_pid.entry(pid).or_default().push_back(next);
            }
        }
    }

    fn drain_ts_video(&mut self, pid: Option<u16>, stage: TsStage) {
        let mut queue = self.ts_media.by_pid.remove(&pid).unwrap_or_default();
        while let Some(&seq) = queue.front() {
            if !self.try_resolve_ts(seq, stage) {
                self.ts_media.by_pid.insert(pid, queue);
                return;
            }
            queue.pop_front();
        }
    }

    fn try_resolve_ts(&mut self, seq: u64, stage: TsStage) -> bool {
        self.lineage.inherit_ts_parameters(seq, &self.ts_media);
        let Some(pending) = self.lineage.frames.get(&seq) else {
            return false;
        };
        let Some(units) = pending.units.as_ref() else {
            return false;
        };
        let mut links_published_prefix = false;
        // At EOF index_parameter_pes accounts for missing observations.
        // A missing parameter packet does not truncate the picture.
        for unit in ts_parameters::standalone_packets(&pending.source) {
            if let Some(packet) = self.lineage.packet(unit) {
                links_published_prefix |= (packet.0 as usize) < self.published_packets;
            } else if stage == TsStage::Collecting {
                return false;
            }
        }
        let ids = units.iter().map(|u| self.lineage.packet(u));
        let packets = if stage == TsStage::EndOfCapture
            && matches!(pending.source, Some(TapFrameSource::MpegTsVideo(_)))
            && self.ts_media.frames[&seq].is_sequence_header()
        {
            // A synthesized configuration can reference the same missing
            // parameter packet. It has no physical sample bytes of its own.
            ids.flatten().collect()
        } else {
            let Some(packets) = ids.collect::<Option<Vec<_>>>() else {
                return false;
            };
            packets
        };
        self.commit_ts(seq, packets, links_published_prefix);
        true
    }

    fn commit_ts(&mut self, seq: u64, packets: Vec<PacketId>, mut links_published_prefix: bool) {
        let pending = self.lineage.frames.remove(&seq).expect("pending TS frame");
        let source_pid = pending.ts_pid();
        let mut missing_fragments = pending.missing_fragments;
        let origin = pending.source;
        let media = self
            .ts_media
            .frames
            .remove(&seq)
            .expect("delivered TS frame");
        let track_id = match &media {
            StreamMediaFrame::VideoConfig { config, .. } => {
                let codec = match codec_common::video::VideoCodecCommon::from(config.as_ref()) {
                    codec_common::video::VideoCodecCommon::AVC => analyzer_inputs::codecs::AVC,
                    codec_common::video::VideoCodecCommon::HEVC => analyzer_inputs::codecs::HEVC,
                    codec_common::video::VideoCodecCommon::VVC => analyzer_inputs::codecs::VVC,
                    other => CodecKind::Unknown(format!("{other:?}")),
                };
                self.ts_video_track(&codec, source_pid)
            }
            StreamMediaFrame::Video { frame_info, .. } => {
                let codec = match frame_info.codec_id {
                    codec_common::video::VideoCodecCommon::AVC => analyzer_inputs::codecs::AVC,
                    codec_common::video::VideoCodecCommon::HEVC => analyzer_inputs::codecs::HEVC,
                    codec_common::video::VideoCodecCommon::VVC => analyzer_inputs::codecs::VVC,
                    other => CodecKind::Unknown(format!("{other:?}")),
                };
                self.ts_video_track(&codec, source_pid)
            }
            StreamMediaFrame::AudioConfig { config, .. } => {
                let codec = analyzer_inputs::ingest::mpegts::audio_codec_from_config(config);
                *self
                    .ts_audio_tracks
                    .entry(codec.clone())
                    .or_insert_with(|| {
                        Self::add_track(
                            &mut self.draft.tracks,
                            TrackKind::Audio,
                            codec.clone(),
                            format!("Live Audio ({})", codec.short_name()),
                        )
                    })
            }
            StreamMediaFrame::Audio { frame_info, .. } => {
                let codec = match frame_info.codec_id {
                    codec_common::audio::AudioCodecCommon::AAC => analyzer_inputs::codecs::AAC,
                    codec_common::audio::AudioCodecCommon::OPUS => analyzer_inputs::codecs::OPUS,
                    codec_common::audio::AudioCodecCommon::MP3 => analyzer_inputs::codecs::MP3,
                    codec_common::audio::AudioCodecCommon::AC3 => analyzer_inputs::codecs::AC3,
                    codec_common::audio::AudioCodecCommon::EAC3 => analyzer_inputs::codecs::EAC3,
                    other => CodecKind::Unknown(format!("{other:?}")),
                };
                *self
                    .ts_audio_tracks
                    .entry(codec.clone())
                    .or_insert_with(|| {
                        Self::add_track(
                            &mut self.draft.tracks,
                            TrackKind::Audio,
                            codec.clone(),
                            format!("Live Audio ({})", codec.short_name()),
                        )
                    })
            }
            StreamMediaFrame::Metadata { .. } => return,
        };
        let is_video_cfg = matches!(media, StreamMediaFrame::VideoConfig { .. })
            && !matches!(origin, Some(TapFrameSource::MpegTsVvcConfig { .. }));
        let is_audio_cfg = matches!(media, StreamMediaFrame::AudioConfig { .. });
        let source = self.wire_buf.snapshot("");
        links_published_prefix |= packets
            .iter()
            .any(|id| (id.0 as usize) < self.published_packets);
        let (mut video, origin) = if let Some(TapFrameSource::MpegTsVideo(video)) = origin {
            if video.missing_packets != 0 {
                missing_fragments = missing_fragments
                    .saturating_add(u16::try_from(video.missing_packets).unwrap_or(u16::MAX));
            }
            (Some(*video), None)
        } else {
            (None, origin)
        };
        let sample = if matches!(media, StreamMediaFrame::Video { .. })
            && matches!(
                self.draft.tracks[track_id.0 as usize].codec,
                analyzer_inputs::codecs::AVC | analyzer_inputs::codecs::HEVC
            ) {
            // Only replay an already visible prefix. Regular parameter-only
            // records in a new batch can use the incremental index.
            links_published_prefix |= self
                .ts_parameters
                .has_published_configuration(track_id, self.published_frames);
            Some(self.ts_parameters.sample(
                &mut self.draft,
                track_id,
                video.take(),
                &self.lineage,
                &source,
            ))
        } else {
            None
        };
        let frame_id = FrameId(self.draft.frames.len() as u32);
        let publication = match &media {
            StreamMediaFrame::VideoConfig { config, .. } if video.is_some() => {
                analyzer_inputs::ingest::mpegts::ParameterPublication::from_config(frame_id, config)
            }
            _ => None,
        };
        let vcfg = self.ts_video_cfg.get(&track_id).copied();
        let acfg = self.ts_audio_cfg.get(&track_id).copied();
        let audio_cursor = self.ts_audio_cursors.entry(track_id).or_default();
        let result = match origin {
            Some(TapFrameSource::MpegTsVvc(origin)) => {
                let origin = *origin;
                let transport = VvcTransport {
                    media: &media,
                    packet_ids: packets,
                    identity: VvcIdentity {
                        pid: origin.pid,
                        physical_pid: origin.physical_pid,
                        config_generation: origin.config_generation,
                        discontinuity_sequence: origin.discontinuity_sequence,
                        after_discontinuity: origin.after_discontinuity,
                    },
                    pts_ticks_rel: origin.pts_ticks_rel,
                    dts_ticks_rel: origin.dts_ticks_rel,
                    packet_seqs: &origin.packet_seqs,
                    framed_slices: &origin.framed_slices,
                    source: origin.source,
                };
                self.ts_vvc
                    .index(&mut self.draft, track_id, transport, &|r| {
                        source.slice_bytes(r)
                    })
            }
            Some(TapFrameSource::MpegTsVvcConfig {
                pid,
                physical_pid,
                config_generation,
                discontinuity_sequence,
                after_discontinuity,
            }) => self.ts_vvc.index_configuration(
                &mut self.draft,
                track_id,
                &media,
                packets,
                VvcIdentity {
                    pid,
                    physical_pid,
                    config_generation,
                    discontinuity_sequence,
                    after_discontinuity,
                },
                &|r| source.slice_bytes(r),
            ),
            _ => analyzer_inputs::ingest::mpegts::index_delivered_ts_frame(
                &mut self.draft,
                frame_id,
                media,
                packets,
                |r| source.slice_bytes(r),
                &mut self.audio,
                track_id,
                self.ts_epoch,
                missing_fragments,
                vcfg,
                acfg,
                audio_cursor,
            ),
        };
        if result.is_err()
            && self.draft.tracks[track_id.0 as usize].codec == analyzer_inputs::codecs::VVC
        {
            // A rejected AU may have replaced a parameter set. Do not
            // attribute later pictures to the previous physical occurrence.
            self.ts_vvc.discard_origins();
        }
        match result {
            Ok(_) => {
                if links_published_prefix {
                    self.builder.mark_prefix_changed();
                }
                self.ts_delivered += 1;
                if let Some(pes) = sample {
                    analyzer_inputs::ingest::mpegts::record_video_parameters(
                        &mut self.draft,
                        frame_id,
                        pes,
                        &|r| source.slice_bytes(r),
                    );
                }
                if is_video_cfg {
                    if let (Some(origin), Some(publication)) = (video, publication) {
                        self.ts_parameters
                            .configuration(track_id, publication, origin);
                    }
                    self.ts_video_cfg.insert(track_id, frame_id);
                } else if is_audio_cfg {
                    self.ts_audio_cfg.insert(track_id, frame_id);
                }
            }
            Err(error) => match &mut self.mp4_failures {
                SampleFailures::Live(failures) => {
                    if let Some(count) = failures.record() {
                        log_failure!(
                            WARN,
                            "analyzer.index_mpegts",
                            &error,
                            error.diagnostic_or("mpegts.sample"),
                            "Skipped MPEG-TS frame with invalid source",
                            count = count,
                            frame_seq = seq,
                        );
                    }
                }
                SampleFailures::Recording(first) => {
                    first.get_or_insert(error);
                }
            },
        }
    }

    fn resolve_frame(&mut self, seq: u64) {
        if self.format == analyzer_inputs::formats::MP4 {
            self.resolve_mp4(seq);
            return;
        }
        if self.format == analyzer_inputs::formats::MPEG_TS {
            self.resolve_ts(seq);
            return;
        }
        let Some(PendingFrame {
            frame: Some(id),
            units: Some(units),
            missing_fragments,
            source,
        }) = self.lineage.frames.get(&seq)
        else {
            return;
        };
        let rtp_video = if let Some(TapFrameSource::RtpVideo(source)) = source {
            let record = rtp_parameters::resolve(source, units, |unit| {
                self.lineage.packet(unit).filter(|packet| {
                    self.draft.packets[packet.0 as usize].inspect_target
                        == analyzer_inputs::targets::RTP_PACKET
                })
            });
            self.draft
                .container_configs
                .record_rtp_parameters(*id, Some(record));
            // A late SDP declaration can change ownership without adding a
            // packet link. Rebuild just as for a newly resolved packet.
            if (id.0 as usize) < self.published_frames {
                self.builder.mark_prefix_changed();
            }
            true
        } else {
            false
        };
        let frame = &mut self.draft.frames[id.0 as usize];
        if *missing_fragments > 0 && !frame.is_corrupted {
            frame.is_corrupted = true;
            // A late loss report can change diagnostics for the rest of this GOP.
            if frame.index < self.published_frames {
                self.builder.reset_diagnostics();
            }
        }
        // A new frame can refer to a previously published packet and vice versa.
        // Invalidate the incremental indexes only when an old record actually changed.
        let old_links =
            (frame.index < self.published_frames).then(|| std::mem::take(&mut frame.packet_ids));
        frame.packet_ids.clear();
        let mut complete =
            rtp_parameters::change_packets(source).all(|unit| self.lineage.packet(unit).is_some());
        for unit in units {
            let Some(packet_id) = self.lineage.packet(unit) else {
                complete = false;
                continue;
            };
            let pkt = &mut self.draft.packets[packet_id.0 as usize];
            if rtp_video && pkt.inspect_target != analyzer_inputs::targets::RTP_PACKET {
                continue;
            }
            frame.packet_ids.push(packet_id);
            match pkt.frame_id {
                None => pkt.frame_id = Some(*id),
                Some(first) if first != *id && !pkt.extra_frame_ids.contains(id) => {
                    pkt.extra_frame_ids.push(*id);
                }
                _ => continue,
            }
            if pkt.index < self.published_packets {
                self.builder.mark_prefix_changed();
            }
        }
        if old_links.is_some_and(|links| links != frame.packet_ids) {
            self.builder.mark_prefix_changed();
        }
        if complete {
            self.lineage.frames.remove(&seq);
        }
    }

    fn push_flv_tag(&mut self, ts_us: i64, tag: &Bytes) {
        let offset = self.wire_buf.len();
        let kind = match self.flv.push_tag(&mut self.draft, tag, offset) {
            Ok(kind) => kind,
            Err(err) => {
                // Only successfully parsed whole tags belong to the reconstructed file.
                if let Some(count) = self.flv_failures.record() {
                    log_failure!(
                        WARN,
                        "analyzer.index_flv",
                        &err,
                        err.diagnostic_or("flv.tag"),
                        "Skipped unindexable FLV tag",
                        count = count,
                        offset = offset,
                        bytes = tag.len()
                    );
                }
                return;
            }
        };
        let header = self
            .wire_buf
            .flv_header
            .as_mut()
            .expect("initialized FLV header");
        *header = FLVHeader::new(
            header.has_audio() || kind == FLVTagType::Audio,
            header.has_video() || kind == FLVTagType::Video,
        );
        self.wire_buf.append(tag);
        self.wire_buf.pending.put_u32(tag.len() as u32);
        if let Some(packet) = self.draft.packets.last_mut() {
            packet.arrival_us = ts_us;
        }
    }

    fn push_audio(
        &mut self,
        record: analyzer_inputs::DemuxedRecord,
        range: Range<usize>,
        frame_id: FrameId,
        pts_ms: i64,
    ) {
        let tid = self.ensure_track(
            TrackKind::Audio,
            record.codec.clone(),
            &format!("Live Audio ({})", record.codec.short_name()),
        );
        let track = &mut self.draft.tracks[tid.0 as usize];
        if !record.damaged {
            track.sample_rate = Some(record.rate);
            track.channels = Some(record.channels);
        }
        let sub_units = record.index_units(&mut self.draft, frame_id, range.clone());
        self.draft.frames.push(MediaFrame {
            id: frame_id,
            track_id: tid,
            index: self.draft.frames.len(),
            kind: record.kind,
            codec: record.codec,
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: record.duration_ms,
            byte_range: range.clone(),
            payload_range: range,
            gop_index: self.gop_index,
            sub_units,
            packet_ids: Vec::new(),
            is_corrupted: record.damaged,
            is_error_propagated: false,
            summary: record.summary,
        });
    }

    fn ensure_track(&mut self, slot_kind: TrackKind, codec: CodecKind, label: &str) -> TrackId {
        let slot = match slot_kind {
            TrackKind::Video => &mut self.video_track_idx,
            TrackKind::Audio => &mut self.audio_track_idx,
            TrackKind::Script | TrackKind::Signaling | TrackKind::Unknown => {
                &mut self.sig_track_idx
            }
        };
        if let Some(idx) = *slot
            && (slot_kind != TrackKind::Audio || self.draft.tracks[idx].codec == codec)
            && (self.format != analyzer_inputs::formats::MPEG_TS
                || (self.draft.tracks[idx].codec == analyzer_inputs::codecs::VVC)
                    == (codec == analyzer_inputs::codecs::VVC))
        {
            return self.draft.tracks[idx].id;
        }
        let id = Self::add_track(&mut self.draft.tracks, slot_kind, codec, label.to_owned());
        *slot = Some(id.0 as usize);
        id
    }

    fn add_track(
        tracks: &mut Vec<MediaTrack>,
        kind: TrackKind,
        codec: CodecKind,
        label: String,
    ) -> TrackId {
        let id = TrackId(tracks.len() as u32);
        tracks.push(MediaTrack {
            id,
            kind,
            codec,
            label,
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        });
        id
    }

    fn ts_video_track(&mut self, codec: &CodecKind, pid: Option<u16>) -> TrackId {
        let Some(pid) = pid else {
            return self.video_track(codec, None);
        };
        let id = *self
            .ts_video_tracks
            .entry((pid, codec.clone()))
            .or_insert_with(|| {
                let tracks = &mut self.draft.tracks;
                let id = Self::add_track(
                    tracks,
                    TrackKind::Video,
                    codec.clone(),
                    format!("Live Video ({}, PID 0x{pid:04x})", codec.short_name()),
                );
                tracks[id.0 as usize].source_track_id = Some(pid.into());
                id
            });
        self.video_track_idx = Some(id.0 as usize);
        id
    }

    fn video_track(&mut self, codec: &CodecKind, layer: Option<String>) -> TrackId {
        // RTSP assigns a layer only to multi-video presentations. Never infer a
        // track from codec, timestamps or packet lineage (SDP configs have none).
        if self.format == analyzer_inputs::formats::RTSP
            && let Some(layer) = layer
        {
            return *self
                .rtsp_video_tracks
                .entry(layer)
                .or_insert_with_key(|layer| {
                    Self::add_track(
                        &mut self.draft.tracks,
                        TrackKind::Video,
                        codec.clone(),
                        format!("Live Video ({}, {layer})", codec.short_name()),
                    )
                });
        }
        self.ensure_track(
            TrackKind::Video,
            codec.clone(),
            &format!("Live Video ({})", codec.short_name()),
        )
    }

    pub(crate) fn push_moq_signaling(
        &mut self,
        now: Instant,
        direction: TapDir,
        transcript: MoqSignaling,
    ) {
        let ts_us = now
            .saturating_duration_since(self.start_instant)
            .as_micros() as i64;
        self.record_moq(ts_us, direction, transcript);
    }

    fn record_moq(&mut self, timestamp_us: i64, direction: TapDir, transcript: MoqSignaling) {
        let event = transcript.into_event(
            self.draft.signaling.len(),
            timestamp_us,
            wire_direction(direction),
        );
        self.draft.signaling.push(event);
    }

    pub fn push_tap_event(&mut self, now: Instant, event: TapEvent) {
        let ts_us = now
            .saturating_duration_since(self.start_instant)
            .as_micros() as i64;
        match event {
            TapEvent::Handshake(hs) => self.handle_handshake(ts_us, hs),
            TapEvent::Signaling(sig) => self.handle_signaling(ts_us, sig),
            TapEvent::TransportUnit {
                id,
                kind,
                payload,
                direction,
            } => {
                if self.format == analyzer_inputs::formats::FLV {
                    if matches!(kind, TapTransportKind::FlvTag { .. }) {
                        self.push_flv_tag(ts_us, &payload);
                    }
                    return;
                }
                let class = match (direction, &kind) {
                    (
                        TapDir::Rx,
                        TapTransportKind::Rtp {
                            ssrc,
                            seq,
                            payload_type,
                            is_rtx,
                            ..
                        },
                    ) => TapUnitKind::received_rtp(*ssrc, *seq, *payload_type, *is_rtx),
                    _ => TapUnitKind::Other,
                };
                let Some(prepared) = self.prepare_packet(id, class) else {
                    return;
                };
                if let TapTransportKind::IsobmffBox { box_type, position } = kind {
                    let range = self.wire_buf.append_shared(payload);
                    self.record_box(prepared, box_type, range, ts_us, position);
                    return;
                }
                if let TapTransportKind::MpegTsPacket {
                    pid,
                    continuity_counter,
                    payload_unit_start,
                    discontinuity,
                    ..
                } = kind
                {
                    self.ensure_mpegts();
                    let range = self.wire_buf.append_shared(payload);
                    self.push_ts_packet(
                        prepared,
                        range,
                        ts_us,
                        pid,
                        continuity_counter,
                        payload_unit_start,
                        discontinuity,
                    );
                    return;
                }
                let range = if let TapTransportKind::RtmpChunk {
                    raw_header,
                    msg_type_id,
                    ..
                } = &kind
                {
                    let start = self.wire_buf.len();
                    self.wire_buf.append(raw_header);
                    // AMF connect/play can contain credentials and a signed stream key.
                    // The same payload also appears in the AMF signaling callback.
                    if direction != TapDir::Tx || !matches!(msg_type_id, 17 | 20) {
                        self.wire_buf.append(&payload);
                    }
                    start..self.wire_buf.len()
                } else {
                    self.wire_buf.append(&payload)
                };
                let pkt_id = prepared.id();
                let (protocol, seq, inspect_target, summary) = match kind {
                    TapTransportKind::FlvTag {
                        tag_type,
                        timestamp_ms,
                        ..
                    } => (
                        "FLV-Tag".to_owned(),
                        Some(self.draft.packets.len() as u32),
                        analyzer_inputs::targets::FLV_TAG,
                        format!("Live FLV tag type={tag_type} ts={timestamp_ms}ms"),
                    ),
                    TapTransportKind::Rtp {
                        payload_type,
                        seq,
                        marker,
                        ssrc,
                        is_rtx,
                        ..
                    } => (
                        format!("RTP({ssrc:08x})"),
                        Some(seq as u32),
                        analyzer_inputs::targets::RTP_PACKET,
                        format!(
                            "RTP PT={payload_type} seq={seq}{}{}",
                            if marker { " [M]" } else { "" },
                            if is_rtx { " [RTX]" } else { "" }
                        ),
                    ),
                    TapTransportKind::Rtcp { .. } => (
                        "RTCP".to_owned(),
                        None,
                        analyzer_inputs::targets::RTCP_COMPOUND,
                        summarize_rtcp(direction, &payload),
                    ),
                    TapTransportKind::RtmpChunk {
                        msg_type_id,
                        timestamp,
                        ..
                    } => (
                        "RTMP".to_owned(),
                        Some(self.draft.packets.len() as u32),
                        InspectTarget::RawBytes,
                        format!("RTMP chunk type={msg_type_id} ts={timestamp}ms"),
                    ),
                    TapTransportKind::MoqObject {
                        request_id,
                        delivery,
                        group_id,
                        object_id,
                        status,
                        loc_header,
                    } => {
                        let route = match delivery {
                            TapMoqDelivery::Subgroup { track_alias, .. }
                            | TapMoqDelivery::Datagram { track_alias } => {
                                format!("alias={track_alias}")
                            }
                            TapMoqDelivery::Fetch { .. } => "FETCH".to_owned(),
                            TapMoqDelivery::Fill {
                                subscription_id, ..
                            } => format!("Fill subscription={subscription_id}"),
                        };
                        let mode = match delivery {
                            TapMoqDelivery::Datagram { .. } => "datagram".to_owned(),
                            _ => delivery.subgroup_id().map_or_else(
                                || "subgroup=none".to_owned(),
                                |id| format!("subgroup={id}"),
                            ),
                        };
                        let summary = format!(
                            "MOQT request={request_id} {route} group={group_id} {mode} object={object_id} status={status}"
                        );
                        if !loc_header.is_empty() {
                            moq::record_properties(
                                &mut self.draft,
                                pkt_id,
                                ts_us,
                                wire_direction(direction),
                                loc_header,
                                &summary,
                            );
                        }
                        (
                            "MOQT".to_owned(),
                            u32::try_from(object_id).ok(),
                            InspectTarget::RawBytes,
                            summary,
                        )
                    }
                    TapTransportKind::TurnData { channel_number, .. } => (
                        "TURN".to_owned(),
                        None,
                        if channel_number.is_some() {
                            analyzer_inputs::targets::TURN_CHANNEL_DATA
                        } else {
                            InspectTarget::RawBytes
                        },
                        format!("TURN Data ({}B)", payload.len()),
                    ),
                    TapTransportKind::SrtPacket {
                        is_control,
                        seq_or_type,
                        ..
                    } => (
                        "SRT".to_owned(),
                        (!is_control).then_some(seq_or_type),
                        analyzer_inputs::targets::SRT_PACKET,
                        if is_control {
                            format!("SRT Ctrl type={seq_or_type} ({}B)", payload.len())
                        } else {
                            format!("SRT Data seq={seq_or_type} ({}B)", payload.len())
                        },
                    ),
                    TapTransportKind::RistGre {
                        protocol_type,
                        src_port,
                        dst_port,
                    } => (
                        "RIST-GRE".to_owned(),
                        None,
                        analyzer_inputs::targets::RIST_GRE,
                        match (src_port, dst_port) {
                            (Some(s), Some(d)) => {
                                format!(
                                    "RIST GRE 0x{protocol_type:04x} {s}->{d} ({}B)",
                                    payload.len()
                                )
                            }
                            _ => format!("RIST GRE 0x{protocol_type:04x} ({}B)", payload.len()),
                        },
                    ),
                    TapTransportKind::Sctp {
                        local_port,
                        remote_port,
                    } => (
                        "SCTP".to_owned(),
                        None,
                        analyzer_inputs::targets::SCTP_PACKET,
                        format!("SCTP {local_port}->{remote_port} ({}B)", payload.len()),
                    ),
                    TapTransportKind::WebSocketFrame { opcode, fin } => (
                        "WS".to_owned(),
                        None,
                        analyzer_inputs::targets::WS_FRAME,
                        format!("WS op={opcode} fin={fin} ({}B)", payload.len()),
                    ),
                    TapTransportKind::IsobmffBox { .. } | TapTransportKind::MpegTsPacket { .. } => {
                        unreachable!("indexed above")
                    }
                };

                self.draft.packets.push(PacketRecord {
                    id: pkt_id,
                    index: self.draft.packets.len(),
                    arrival_us: ts_us,
                    protocol,
                    seq,
                    byte_range: range,
                    frame_id: None,
                    extra_frame_ids: Vec::new(),
                    inspect_target,
                    summary,
                });
                self.record_packet(prepared);
            }
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq,
                units,
                source,
                missing_fragments,
                ..
            }) if self.format != analyzer_inputs::formats::FLV => {
                if self.format == analyzer_inputs::formats::MP4 && source.is_none() {
                    return; // Derived stream metadata is not an encoded AMF frame.
                }
                let init = match &source {
                    Some(TapFrameSource::IsoBmff(s)) => Some(&s.init),
                    _ => None,
                };
                for &unit in units
                    .iter()
                    .chain(init)
                    .chain(ts_parameters::standalone_packets(&source))
                    .chain(rtp_parameters::change_packets(&source))
                {
                    if self.lineage.packet(&unit).is_none() {
                        let waiting = self.lineage.waiting.entry(unit).or_default();
                        if waiting.last() != Some(&frame_seq) {
                            waiting.push(frame_seq);
                        }
                    }
                }
                let pending = self.lineage.frames.entry(frame_seq).or_default();
                pending.units = Some(units.into_vec());
                pending.missing_fragments = missing_fragments;
                pending.source = source;
                self.resolve_frame(frame_seq);
            }
            TapEvent::Qos(TapQosEvent::LiveQueue(decision)) => {
                self.local_delivery_event(ts_us, LocalDelivery::Queue(decision));
            }
            TapEvent::Qos(TapQosEvent::FrameDelivery {
                frame_seq,
                submission,
                step,
            }) => {
                self.record_delivery(ts_us, frame_seq, submission, step);
            }
            TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)) => {
                let config = config.map_codec(|codec| match codec {
                    TapRtpCodec::Audio(name) => RtpCodec {
                        media: RtpMediaKind::Audio,
                        name,
                    },
                    TapRtpCodec::Video(name) => RtpCodec {
                        media: RtpMediaKind::Video,
                        name,
                    },
                });
                let summary = format!(
                    "RTP track {} configured at media {}",
                    config.track_key, config.media_index
                );
                self.rtp_transport(
                    ts_us,
                    RtpObservation::Configured(config.into()),
                    None,
                    "RTP",
                    summary,
                );
            }
            TapEvent::Qos(TapQosEvent::SequenceGap {
                source,
                expected_seq,
                actual_seq,
            }) => {
                self.record_rtp(
                    ts_us,
                    source,
                    RtpDecision::SequenceGap {
                        expected_seq,
                        actual_seq,
                    },
                );
            }
            TapEvent::Qos(TapQosEvent::RtxRecovered {
                source,
                rtx_ssrc,
                rtx_seq,
                recovered_seq,
                repaired_gap,
            }) => self.record_rtp(
                ts_us,
                source,
                RtpDecision::RtxRecovered {
                    rtx_ssrc,
                    rtx_seq,
                    recovered_seq,
                    repaired_gap,
                },
            ),
            TapEvent::Qos(TapQosEvent::RtxSkipped {
                source,
                rtx_ssrc,
                rtx_seq,
                reason,
            }) => {
                self.record_rtp(
                    ts_us,
                    source,
                    RtpDecision::RtxSkipped {
                        rtx_ssrc,
                        rtx_seq,
                        reason,
                    },
                );
            }
            TapEvent::Qos(TapQosEvent::RtpAdmission {
                source,
                seq,
                decision,
            }) => {
                self.record_rtp(
                    ts_us,
                    source,
                    RtpDecision::Admission {
                        seq,
                        outcome: decision,
                    },
                );
            }
            TapEvent::Qos(_) => {}
        }
    }

    fn record_delivery(
        &mut self,
        timestamp_us: i64,
        frame_seq: u64,
        submission: Option<u64>,
        step: TapDeliveryStep,
    ) {
        // Stage the binding alongside its receipt. A rejected event must not
        // consume the accepted frame or acknowledge the pending submission.
        let mut accepted = self.lineage.accepted;
        let mut flushing = self.lineage.flushing;
        let mut source = None;
        let record = match step {
            DeliveryStep::Offered | DeliveryStep::OfferRejected => {
                source = self.lineage.frames.get(&frame_seq).and_then(|pending| {
                    Some(DeliverySource {
                        units: pending.units.as_ref()?.iter().map(|id| id.0).collect(),
                        missing_fragments: pending.missing_fragments,
                    })
                });
                None
            }
            DeliveryStep::SubmitFailed => {
                accepted = None;
                None
            }
            DeliveryStep::Submitted => {
                flushing = accepted
                    .take()
                    .filter(|(seq, _)| *seq == frame_seq)
                    .zip(submission)
                    .map(|((seq, frame), number)| (seq, number, frame));
                flushing.map(|(_, _, frame)| frame)
            }
            DeliveryStep::Flushed
            | DeliveryStep::FlushFailed
            | DeliveryStep::FlushTimedOut
            | DeliveryStep::FlushCancelled => flushing
                .take_if(|(seq, number, _)| *seq == frame_seq && Some(*number) == submission)
                .map(|(_, _, frame)| frame),
        };
        let evidence = DeliveryEvidence {
            frame_seq,
            submission,
            step,
            record,
            source,
        };
        if self.local_delivery_event(timestamp_us, LocalDelivery::Sink(evidence)) {
            self.lineage.accepted = accepted;
            self.lineage.flushing = flushing;
        }
    }

    fn local_delivery_event(&mut self, timestamp_us: i64, event: LocalDelivery) -> bool {
        let index = self.draft.transport.len();
        let mut reject = |error: &(dyn std::error::Error + 'static), code| {
            if let Some(count) = self.delivery_failures.record() {
                log_failure!(
                    WARN,
                    "analyzer.index_delivery",
                    error,
                    yams_diagnostics::reason!(code, index)
                        .with_origin(yams_diagnostics::SourceLocation::caller()),
                    "Skipped a local delivery event with an invalid transport identity",
                    count = count,
                    index = index
                );
            }
            false
        };
        let id = match u32::try_from(index) {
            Ok(raw) => TransportId(raw),
            Err(error) => return reject(&error, "delivery.id_exhausted"),
        };
        let configs = &mut self.draft.container_configs;
        let (summary, conflict) = match &event {
            LocalDelivery::Queue(decision) => (
                format!("{:?} {:?}", decision.trigger, decision.effect),
                "delivery.queue_conflict",
            ),
            LocalDelivery::Sink(evidence) => (
                format!("Frame {} {:?}", evidence.frame_seq, evidence.step),
                "delivery.sink_conflict",
            ),
        };
        if let Err(error) = configs.record_local_delivery(id, event) {
            return reject(&error, conflict);
        }
        self.draft.transport.push(TransportEvent {
            id,
            index,
            timestamp_us,
            direction: "Local".to_owned(),
            protocol: "Delivery".to_owned(),
            summary,
            byte_range: 0..0,
            inspect_target: InspectTarget::RawBytes,
            wire: None,
        });
        true
    }

    fn record_rtp(&mut self, timestamp_us: i64, source: TapRtpSource, decision: RtpDecision) {
        // Check the input and window origin together. A bad second link or
        // rejected event ID must not claim the first unit or leave a waiter.
        let units = RtpUnitLinks::new(source.unit, source.generation);
        let links = units.try_map(|unit| {
            self.lineage.binding(unit).claim(
                source.track_key,
                source.negotiation,
                (unit == source.unit).then_some(decision),
            )
        });
        let links = match links {
            Ok(links) => links,
            Err(error) => {
                self.reject_observation(&error, "rtp.unit_conflict");
                return;
            }
        };
        let packet_id = links.input().observed();
        let (protocol, summary) = match decision {
            RtpDecision::SequenceGap {
                expected_seq,
                actual_seq,
            } => (
                "RTP",
                format!("RTP sequence gap expected={expected_seq} received={actual_seq}"),
            ),
            RtpDecision::RtxRecovered {
                rtx_seq,
                recovered_seq,
                repaired_gap,
                ..
            } => (
                "RTX",
                format!(
                    "RTX decapsulated seq={recovered_seq} via rtx_seq={rtx_seq} detector_gap_repaired={repaired_gap}"
                ),
            ),
            RtpDecision::RtxSkipped {
                rtx_seq, reason, ..
            } => ("RTX", format!("RTX skipped seq={rtx_seq} {reason:?}")),
            RtpDecision::Admission { seq, outcome } => {
                ("RTP", format!("RTP reorder seq={seq} {outcome:?}"))
            }
        };
        let Some(id) = self.rtp_transport(
            timestamp_us,
            RtpObservation::Decision(RtpEvidence {
                unit: source.unit.0,
                packet_id,
                negotiation: source.negotiation,
                track_key: source.track_key,
                media_ssrc: source.media_ssrc,
                generation: source.generation.map(|unit| unit.0),
                decision,
            }),
            Some(links),
            protocol,
            summary,
        ) else {
            return;
        };
        self.lineage.units.extend(units.links().zip(links.links()));
        if packet_id.is_none() {
            self.lineage
                .waiting_rtp
                .entry(source.unit)
                .or_default()
                .push(id);
        }
    }

    fn rtp_transport(
        &mut self,
        timestamp_us: i64,
        observation: RtpObservation,
        units: Option<RtpUnitLinks<TapUnitBinding<PacketId>>>,
        protocol: &'static str,
        summary: String,
    ) -> Option<TransportId> {
        let index = self.draft.transport.len();
        let id = TransportId(self.observation_id(index)?);
        let direction = match &observation {
            RtpObservation::Configured(_) => "Local",
            RtpObservation::Decision(_) => "Rx",
        };
        let update = self
            .draft
            .container_configs
            .record_rtp_transport(id, observation, units);
        if !self.accept_rtp_update(update) {
            return None;
        }
        self.draft.transport.push(TransportEvent {
            id,
            index,
            timestamp_us,
            direction: direction.to_owned(),
            protocol: protocol.to_owned(),
            summary,
            byte_range: 0..0,
            inspect_target: InspectTarget::RawBytes,
            wire: None,
        });
        Some(id)
    }

    fn observation_id(&mut self, index: usize) -> Option<u32> {
        u32::try_from(index)
            .inspect_err(|error| {
                self.reject_observation(error, "observation.id_exhausted");
            })
            .ok()
    }

    fn accept_rtp_update(&mut self, result: Result<RtpUpdate, RtpConflict>) -> bool {
        match result {
            Ok(RtpUpdate::Rebound) => self.builder.mark_prefix_changed(),
            Ok(RtpUpdate::Stable) => {}
            Err(error) => {
                self.reject_observation(&error, "rtp.event_conflict");
                return false;
            }
        }
        true
    }

    fn reject_observation(
        &mut self,
        error: &(dyn std::error::Error + 'static),
        code: &'static str,
    ) {
        if let Some(count) = self.observation_failures.record() {
            log_failure!(
                WARN,
                "analyzer.index_observation",
                error,
                yams_diagnostics::reason!(code)
                    .with_origin(yams_diagnostics::SourceLocation::caller()),
                "Skipped a transport or signaling observation with an invalid identity",
                count = count
            );
        }
    }

    fn handle_handshake(&mut self, ts_us: i64, hs: TapHandshakeEvent) {
        let (protocol, direction, summary, control) = match hs {
            TapHandshakeEvent::TcpConnected {
                local_addr,
                peer_addr,
                duration,
            } => (
                "TCP".to_owned(),
                "HANDSHAKE".to_owned(),
                format!(
                    "TCP connected {local_addr} -> {peer_addr} ({:.1}ms)",
                    duration.as_secs_f64() * 1000.0
                ),
                None,
            ),
            TapHandshakeEvent::TlsEstablished {
                protocol_version,
                cipher_suite,
                ..
            } => (
                "TLS".to_owned(),
                "HANDSHAKE".to_owned(),
                format!("TLS {protocol_version} ({cipher_suite})"),
                None,
            ),
            TapHandshakeEvent::SrtEstablished {
                local_addr,
                peer_addr,
                latency_ms,
                encrypted,
                ..
            } => (
                "SRT".to_owned(),
                "HANDSHAKE".to_owned(),
                format!(
                    "SRT established {local_addr} <-> {peer_addr} (latency={latency_ms}ms encrypted={encrypted})"
                ),
                None,
            ),
            TapHandshakeEvent::StunTransaction {
                direction,
                peer_addr,
                raw,
                ..
            } => (
                "STUN".to_owned(),
                format!("{direction:?}"),
                format!("STUN peer={peer_addr} ({}B)", raw.len()),
                Some((raw, analyzer_inputs::targets::STUN_MESSAGE)),
            ),
            TapHandshakeEvent::RtmpHandshake {
                step,
                direction,
                raw,
            } => (
                "RTMP".to_owned(),
                format!("{direction:?}"),
                format!("RTMP Handshake {step} ({}B)", raw.len()),
                Some((raw, InspectTarget::RawBytes)),
            ),
            TapHandshakeEvent::IcePairCheck {
                local_cand,
                remote_cand,
                direction,
                ..
            } => (
                "ICE".to_owned(),
                format!("{direction:?}"),
                format!("ICE check {local_cand} <-> {remote_cand}"),
                None,
            ),
            TapHandshakeEvent::DtlsEstablished {
                protocol_version,
                srtp_profile,
                peer_fingerprint,
                peer_cert_len,
                ..
            } => (
                "DTLS".to_owned(),
                "HANDSHAKE".to_owned(),
                match peer_cert_len {
                    Some(len) => format!(
                        "{protocol_version} ({srtp_profile}) fp={peer_fingerprint} cert={len}B"
                    ),
                    None => format!("{protocol_version} ({srtp_profile}) fp={peer_fingerprint}"),
                },
                None,
            ),
            TapHandshakeEvent::QuicEstablished {
                underlay,
                alpn,
                remote_addr,
                ..
            } => (
                "QUIC".to_owned(),
                "HANDSHAKE".to_owned(),
                format!("QUIC/{underlay} ALPN={alpn} -> {remote_addr}"),
                None,
            ),
            TapHandshakeEvent::TurnLifecycle {
                stage,
                server_addr,
                detail,
                ..
            } => (
                "TURN".to_owned(),
                "HANDSHAKE".to_owned(),
                format!("TURN {stage} {server_addr}: {detail}"),
                None,
            ),
        };
        // STUN transactions and RTMP C/S messages are inspectable protocol
        // controls. Connection state changes have no protocol message bytes.
        if let Some((raw, inspect_target)) = control {
            let index = self.draft.signaling.len();
            self.draft.signaling.push(SignalingEvent {
                id: SignalingId(index as u32),
                index,
                timestamp_us: ts_us,
                direction,
                protocol,
                summary,
                byte_range: self.wire_buf.append(&raw),
                frame_id: None,
                inspect_target,
                evidence: analyzer_core::SignalingEvidence::Metadata,
            });
            return;
        }
        let index = self.draft.transport.len();
        self.draft.transport.push(TransportEvent {
            id: TransportId(index as u32),
            index,
            timestamp_us: ts_us,
            direction,
            protocol,
            summary,
            byte_range: 0..0,
            inspect_target: InspectTarget::RawBytes,
            wire: None,
        });
    }

    /// A partial chunk stays private across snapshots. Return whether a whole
    /// transport event became visible, so a fragment alone need not publish.
    pub(crate) fn push_http_body(
        &mut self,
        now: Instant,
        kind: HttpBodyKind,
        bytes: Bytes,
    ) -> bool {
        let ts_us = now
            .saturating_duration_since(self.start_instant)
            .as_micros() as i64;
        match kind {
            HttpBodyKind::Body => {
                let summary = format!("Body +{} · {} B", self.http.body_offset, bytes.len());
                self.record_http(ts_us, HttpPartKind::Body, summary, 0..bytes.len(), bytes);
                true
            }
            HttpBodyKind::ChunkSize { size } => {
                self.http.chunk += 1;
                self.http.pending = Some(PendingChunk {
                    timestamp_us: ts_us,
                    declared: size,
                    line: bytes,
                    data: Vec::new(),
                    data_len: 0,
                });
                false
            }
            HttpBodyKind::ChunkData => {
                if let Some(chunk) = &mut self.http.pending {
                    chunk.data_len += bytes.len();
                    chunk.data.push(bytes);
                }
                false
            }
            HttpBodyKind::ChunkDelimiter | HttpBodyKind::Trailers => {
                self.finish_chunk(bytes, false)
            }
            HttpBodyKind::IncompleteChunk => {
                if self.http.pending.is_some() {
                    return self.finish_chunk(bytes, true);
                }
                // The size line itself failed. No parsed size or payload exists.
                self.http.chunk += 1;
                let issue = if bytes.ends_with(b"\r\n") {
                    "invalid"
                } else {
                    "incomplete"
                };
                let summary = format!("Chunk #{} · {issue} size line", self.http.chunk);
                self.record_http(ts_us, HttpPartKind::Chunk, summary, 0..0, bytes);
                true
            }
        }
    }

    pub(crate) fn finish_http(&mut self) -> bool {
        let mut changed = self.finish_chunk(Bytes::new(), true);
        changed |= self.finish_paired(HttpResponseLane::Primary);
        changed |= self.finish_paired(HttpResponseLane::Companion);
        changed | self.finish_mp4(None)
    }

    fn finish_mp4(&mut self, only: Option<TapUnitId>) -> bool {
        let mut changed = false;
        if !self.mp4_streams.is_empty() {
            let source = self.wire_buf.snapshot("");
            let first = self.draft.frames.len();
            for (id, stream) in &mut self.mp4_streams {
                if only.is_some_and(|selected| selected != *id) {
                    continue;
                }
                match stream.finish(&mut self.draft, &source, &mut ()) {
                    Ok(released) => changed |= released,
                    Err(error) => match &mut self.mp4_failures {
                        SampleFailures::Live(failures) => {
                            if let Some(count) = failures.record() {
                                log_failure!(
                                    WARN,
                                    "analyzer.finish_mp4_stream",
                                    &error,
                                    error.diagnostic_or("mp4.finish"),
                                    "Cannot finish captured ISO BMFF stream",
                                    count = count
                                );
                            }
                        }
                        SampleFailures::Recording(first) => {
                            first.get_or_insert(error);
                        }
                    },
                }
            }
            if self.draft.frames.len() != first {
                self.builder.mark_prefix_changed();
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn push_http_head(
        &mut self,
        lane: HttpResponseLane,
        now: Instant,
        direction: TapDir,
        status: Option<u16>,
        raw: Bytes,
    ) {
        if self.paired.is_empty() {
            // The initializations preceding a pair were serial requests.
            self.finish_http();
            self.http = HttpProgress::default();
        }
        self.finish_paired(lane);
        self.paired.insert(lane, PairedHttp::default());
        let (kind, summary) = http_head(direction, status, &raw);
        self.append_http(
            now.saturating_duration_since(self.start_instant)
                .as_micros() as i64,
            format!("{lane:?} · {summary}"),
            WireRecord {
                kind: kind.wire(),
                chunk_number: None,
                bytes: raw,
                data_range: 0..0,
                media: Vec::new(),
            },
        );
    }

    pub(crate) fn begin_paired_media(&mut self, lane: HttpResponseLane, window: Range<usize>) {
        self.paired.entry(lane).or_default().window = Some(window);
    }

    pub(crate) fn push_paired_body(
        &mut self,
        lane: HttpResponseLane,
        now: Instant,
        kind: HttpBodyKind,
        raw: Bytes,
    ) {
        // A size line and its delimiter can have another response's bytes
        // between them. Keep each observation in its own physical record.
        let state = self.paired.entry(lane).or_default();
        let len = raw.len();
        let (part, summary) = match kind {
            HttpBodyKind::Body => (
                HttpPartKind::Body,
                format!("Body +{} · {len} B", state.body_offset),
            ),
            HttpBodyKind::ChunkSize { size } => {
                state.chunk += 1;
                (
                    HttpPartKind::ChunkSize,
                    format!("Chunk #{} · declared {size} B", state.chunk),
                )
            }
            HttpBodyKind::ChunkData => (
                HttpPartKind::ChunkData,
                format!("Chunk #{} · data {len} B", state.chunk),
            ),
            HttpBodyKind::ChunkDelimiter => (
                HttpPartKind::ChunkDelimiter,
                format!("Chunk #{} · delimiter", state.chunk),
            ),
            HttpBodyKind::Trailers => (
                HttpPartKind::Trailers,
                format!("Last chunk #{} · trailers", state.chunk),
            ),
            HttpBodyKind::IncompleteChunk => {
                let part = match state.open_chunk {
                    Some((_, 0)) => HttpPartKind::Trailers,
                    Some(_) => HttpPartKind::ChunkDelimiter,
                    None => {
                        state.chunk += 1;
                        HttpPartKind::ChunkSize
                    }
                };
                (part, format!("Chunk #{} · incomplete", state.chunk))
            }
        };
        let data_len = if matches!(kind, HttpBodyKind::Body | HttpBodyKind::ChunkData) {
            len
        } else {
            0
        };
        let chunk_number = (kind != HttpBodyKind::Body).then_some(state.chunk);
        let id = self.append_http(
            now.saturating_duration_since(self.start_instant)
                .as_micros() as i64,
            format!("{lane:?} · {summary}"),
            WireRecord {
                kind: part.wire(),
                chunk_number,
                bytes: raw,
                data_range: 0..data_len,
                media: Vec::new(),
            },
        );
        let state = self.paired.get_mut(&lane).unwrap();
        match kind {
            HttpBodyKind::ChunkSize { size } => state.open_chunk = Some((id, size)),
            HttpBodyKind::ChunkDelimiter
            | HttpBodyKind::Trailers
            | HttpBodyKind::IncompleteChunk => {
                state.open_chunk = None;
            }
            HttpBodyKind::Body | HttpBodyKind::ChunkData => {
                let start = state.body_offset;
                state.body_offset += data_len;
                let Some(window) = &state.window else {
                    return;
                };
                let first = start.max(window.start);
                let end = state.body_offset.min(window.end);
                if first < end {
                    state.parts.push_back((id, first - start..end - start));
                    state.selected += end - first;
                    self.drain_paired(lane, false);
                }
            }
        }
    }

    pub(crate) fn push_paired_box(
        &mut self,
        lane: HttpResponseLane,
        now: Instant,
        id: TapUnitId,
        box_type: [u8; 4],
        len: usize,
        position: Option<TapBoxPosition>,
    ) {
        let Some(state) = self.paired.get_mut(&lane).filter(|s| s.window.is_some()) else {
            return;
        };
        state.stream = Some(position.map_or(TapUnitId(0), |p| p.stream));
        state.boxes.push_back(PendingBox {
            timestamp_us: now
                .saturating_duration_since(self.start_instant)
                .as_micros() as i64,
            id,
            box_type,
            position,
            range: 0..len,
        });
        self.drain_paired(lane, false);
    }

    fn drain_paired(&mut self, lane: HttpResponseLane, closing: bool) -> bool {
        // Commit each complete box immediately, even when the same read
        // already contains the start of another box. A different response
        // may complete a box before that remaining prefix is consumed.
        let mut changed = false;
        while let Some(state) = self.paired.get_mut(&lane) {
            let complete = state
                .boxes
                .front()
                .is_some_and(|b| b.range.len() <= state.selected);
            if !complete && (!closing || state.selected == 0) {
                break;
            }
            let next = if complete {
                state.boxes.pop_front()
            } else {
                None
            };
            let mut remaining = next.as_ref().map_or(state.selected, |b| b.range.len());
            state.selected -= remaining;
            let start = self.wire_buf.len();
            while remaining != 0 {
                // selected counts the unconsumed suffixes of these records.
                let (id, part) = state.parts.front_mut().unwrap();
                let index = id.0 as usize;
                if index < self.published_transport {
                    self.builder.mark_prefix_changed();
                }
                let wire = self.draft.transport[index].wire.as_mut().unwrap();
                let len = part.len().min(remaining);
                let local = part.start..part.start + len;
                let source = self.wire_buf.append_shared(wire.bytes.slice(local.clone()));
                if let Some(last) = wire.media.last_mut()
                    && last.source.end == source.start
                    && last.wire_start + last.source.len() == local.start
                {
                    last.source.end = source.end;
                } else {
                    wire.media.push(WireMediaMapping {
                        wire_start: local.start,
                        source,
                    });
                }
                remaining -= len;
                part.start = local.end;
                if Range::is_empty(part) {
                    state.parts.pop_front();
                }
            }
            changed = true;
            let Some(b) = next else {
                // Terminal bytes of an incomplete box have no packet.
                break;
            };
            if let Some(prepared) = self.prepare_packet(b.id, TapUnitKind::Other) {
                self.record_box(
                    prepared,
                    b.box_type,
                    start..self.wire_buf.len(),
                    b.timestamp_us,
                    b.position,
                );
            }
        }
        changed
    }

    fn finish_paired(&mut self, lane: HttpResponseLane) -> bool {
        let mut changed = self.drain_paired(lane, true);
        let Some(state) = self.paired.remove(&lane) else {
            return false;
        };
        if let Some((id, _)) = state.open_chunk {
            let index = id.0 as usize;
            if index < self.published_transport {
                self.builder.mark_prefix_changed();
            }
            self.draft.transport[index].summary.push_str(" · truncated");
            changed = true;
        }
        if let Some(stream) = state.stream {
            changed |= self.finish_mp4(Some(stream));
        }
        changed
    }

    pub(crate) fn begin_http_media(&mut self, window: Range<usize>) {
        let base_offset = self.wire_buf.len();
        self.http.media = Some(MediaResponse {
            window,
            base_offset,
            next_box: base_offset,
            pending: VecDeque::new(),
        });
    }

    pub(crate) fn push_http_box(
        &mut self,
        now: Instant,
        id: TapUnitId,
        box_type: [u8; 4],
        len: usize,
        position: Option<TapBoxPosition>,
    ) {
        let Some(media) = &mut self.http.media else {
            return;
        };
        let Some(end) = media.next_box.checked_add(len) else {
            return;
        };
        if let Some(source) = &mut self.draft.live_source {
            source.container = Some(analyzer_inputs::formats::MP4);
        }
        media.pending.push_back(PendingMedia::Box(PendingBox {
            timestamp_us: now
                .saturating_duration_since(self.start_instant)
                .as_micros() as i64,
            id,
            box_type,
            position,
            range: media.next_box..end,
        }));
        media.next_box = end;
        self.drain_http_boxes();
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_http_ts_packet(
        &mut self,
        now: Instant,
        id: TapUnitId,
        len: usize,
        pid: u16,
        cc: u8,
        pusi: bool,
        discontinuity: bool,
        stream_offset: u64,
    ) {
        self.ensure_mpegts();
        let Some(media) = &mut self.http.media else {
            return;
        };
        let Some(start) = media.base_offset.checked_add(stream_offset as usize) else {
            return;
        };
        let Some(end) = start.checked_add(len) else {
            return;
        };
        media.next_box = media.next_box.max(end);
        media
            .pending
            .push_back(PendingMedia::TsPacket(PendingTsPacket {
                timestamp_us: now
                    .saturating_duration_since(self.start_instant)
                    .as_micros() as i64,
                id,
                range: start..end,
                pid,
                cc,
                pusi,
                discontinuity,
            }));
        self.drain_http_boxes();
    }

    #[allow(clippy::too_many_arguments)]
    fn push_ts_packet(
        &mut self,
        prepared: PreparedPacket,
        range: Range<usize>,
        ts_us: i64,
        pid: u16,
        cc: u8,
        pusi: bool,
        discontinuity: bool,
    ) {
        if discontinuity {
            self.ts_epoch += 1;
        }
        let (protocol, inspect_target) = match range.len() {
            mpegts_formats::M2TS_PACKET_LEN => ("M2TS", analyzer_inputs::targets::M2TS_PACKET),
            mpegts_formats::TS_204_PACKET_LEN => ("TS204", analyzer_inputs::targets::TS204_PACKET),
            _ => ("MPEG-TS", analyzer_inputs::targets::MPEGTS_PACKET),
        };
        let pkt_id = prepared.id();
        self.draft.packets.push(PacketRecord {
            id: pkt_id,
            index: self.draft.packets.len(),
            arrival_us: ts_us,
            protocol: protocol.to_owned(),
            seq: Some(u32::from(cc)),
            byte_range: range.clone(),
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target,
            summary: format!(
                "PID=0x{pid:04x} CC={cc}{}",
                if pusi { " [PUSI]" } else { "" }
            ),
        });
        self.maybe_index_ts_psi(ts_us, pid, pusi, range);
        self.record_packet(prepared);
    }

    fn maybe_index_ts_psi(&mut self, ts_us: i64, pid: u16, pusi: bool, range: Range<usize>) {
        use wire_codec::WireDecode;
        if pid != 0 && self.ts_pmt_pid != Some(pid) {
            return;
        }
        let source = self.wire_buf.snapshot("");
        let Ok(raw) = source.slice_bytes(range.clone()) else {
            return;
        };
        let (ts, shift) = if raw.len() == mpegts_formats::M2TS_PACKET_LEN {
            match mpegts_formats::M2tsPacket::decode_exact(raw) {
                Ok(m) => (m.packet, 4usize),
                Err(_) => return,
            }
        } else if raw.len() == mpegts_formats::TS_204_PACKET_LEN {
            match mpegts_formats::Ts204Packet::decode_exact(raw) {
                Ok(t) => (t.packet, 0usize),
                Err(_) => return,
            }
        } else {
            match mpegts_formats::TsPacket::decode_exact(raw) {
                Ok(t) => (t, 0usize),
                Err(_) => return,
            }
        };
        if !ts.adaptation_field_control.has_payload() {
            return;
        }
        let payload_start = range.start + shift + ts.payload_offset();
        let sections = if pid == 0 {
            self.ts_pat_asm.push(&ts.payload, payload_start, pusi)
        } else {
            self.ts_pmt_asm.push(&ts.payload, payload_start, pusi)
        };
        for (sec_bytes, ranges) in sections {
            if pid == 0 {
                if let Ok((pat, rem)) = mpegts_formats::PatSection::decode_prefix(sec_bytes.clone())
                {
                    let trimmed_len = sec_bytes.len() - rem.len();
                    let trimmed = sec_bytes.slice(..trimmed_len);
                    let trimmed_ranges = trim_byte_ranges(&ranges, trimmed_len);
                    if let Some(prog) = pat.programs.iter().find(|p| p.program_number != 0)
                        && self.ts_pmt_pid != Some(prog.pid.get())
                    {
                        self.ts_pmt_pid = Some(prog.pid.get());
                        self.ts_pmt_asm.clear();
                    }
                    let sig_id = SignalingId(self.draft.signaling.len() as u32);
                    let byte_range = match trimmed_ranges.as_slice() {
                        [single] => single.clone(),
                        [] => 0..0,
                        _ => {
                            let span = trimmed_ranges.first().unwrap().start
                                ..trimmed_ranges.last().unwrap().end;
                            analyzer_inputs::ingest::mpegts::record_live_psi(
                                &mut self.draft,
                                sig_id,
                                trimmed,
                                trimmed_ranges,
                            );
                            span
                        }
                    };
                    self.draft.signaling.push(SignalingEvent {
                        id: sig_id,
                        index: self.draft.signaling.len(),
                        timestamp_us: ts_us,
                        direction: "Rx".to_owned(),
                        protocol: "PAT".to_owned(),
                        summary: format!(
                            "PAT TSID=0x{:04x} v{} ({} programs)",
                            pat.transport_stream_id,
                            pat.version_number,
                            pat.programs.len()
                        ),
                        byte_range,
                        frame_id: None,
                        inspect_target: analyzer_inputs::targets::MPEGTS_PAT,
                        evidence: analyzer_core::SignalingEvidence::Metadata,
                    });
                }
            } else if let Ok((pmt, rem)) =
                mpegts_formats::PmtSection::decode_prefix(sec_bytes.clone())
            {
                let trimmed_len = sec_bytes.len() - rem.len();
                let trimmed = sec_bytes.slice(..trimmed_len);
                let trimmed_ranges = trim_byte_ranges(&ranges, trimmed_len);
                let sig_id = SignalingId(self.draft.signaling.len() as u32);
                let byte_range = match trimmed_ranges.as_slice() {
                    [single] => single.clone(),
                    [] => 0..0,
                    _ => {
                        let span = trimmed_ranges.first().unwrap().start
                            ..trimmed_ranges.last().unwrap().end;
                        analyzer_inputs::ingest::mpegts::record_live_psi(
                            &mut self.draft,
                            sig_id,
                            trimmed,
                            trimmed_ranges,
                        );
                        span
                    }
                };
                self.draft.signaling.push(SignalingEvent {
                    id: sig_id,
                    index: self.draft.signaling.len(),
                    timestamp_us: ts_us,
                    direction: "Rx".to_owned(),
                    protocol: "PMT".to_owned(),
                    summary: format!(
                        "PMT PID=0x{pid:04x} prog={} PCR=0x{:04x} ({} ES)",
                        pmt.program_number,
                        pmt.pcr_pid.get(),
                        pmt.streams.len()
                    ),
                    byte_range,
                    frame_id: None,
                    inspect_target: analyzer_inputs::targets::MPEGTS_PMT,
                    evidence: analyzer_core::SignalingEvidence::Metadata,
                });
            }
        }
    }

    fn drain_http_boxes(&mut self) {
        loop {
            let next = {
                let Some(media) = &mut self.http.media else {
                    break;
                };
                let ready = media.pending.front().is_some_and(|item| match item {
                    PendingMedia::Box(b) => b.range.end <= self.wire_buf.len(),
                    PendingMedia::TsPacket(p) => p.range.end <= self.wire_buf.len(),
                });
                if !ready {
                    break;
                }
                media.pending.pop_front()
            };
            match next {
                Some(PendingMedia::Box(b)) => {
                    if let Some(prepared) = self.prepare_packet(b.id, TapUnitKind::Other) {
                        self.record_box(prepared, b.box_type, b.range, b.timestamp_us, b.position);
                    }
                }
                Some(PendingMedia::TsPacket(p)) => {
                    let Some(prepared) = self.prepare_packet(p.id, TapUnitKind::Other) else {
                        continue;
                    };
                    self.push_ts_packet(
                        prepared,
                        p.range,
                        p.timestamp_us,
                        p.pid,
                        p.cc,
                        p.pusi,
                        p.discontinuity,
                    );
                }
                None => break,
            }
        }
    }

    pub(crate) fn push_manifest(&mut self, now: Instant, sig_kind: ManifestKind, raw: Bytes) {
        let (protocol, summary, inspect_target) = match sig_kind {
            ManifestKind::HlsPlaylist => (
                "HLS".to_owned(),
                format!("HLS Playlist ({}B)", raw.len()),
                analyzer_inputs::targets::HLS_PLAYLIST,
            ),
            ManifestKind::DashMpd => (
                "DASH".to_owned(),
                format!("DASH MPD ({}B)", raw.len()),
                analyzer_inputs::targets::DASH_MPD,
            ),
        };
        let range = self.wire_buf.append_shared(raw);
        let index = self.draft.signaling.len();
        self.draft.signaling.push(SignalingEvent {
            id: SignalingId(index as u32),
            index,
            timestamp_us: now
                .saturating_duration_since(self.start_instant)
                .as_micros() as i64,
            direction: "Rx".to_owned(),
            protocol,
            summary,
            byte_range: range,
            frame_id: None,
            inspect_target,
            evidence: analyzer_core::SignalingEvidence::Metadata, // Local-only URI text is borrowed from the captured bytes.
        });
    }

    fn finish_chunk(&mut self, suffix: Bytes, truncated: bool) -> bool {
        let Some(chunk) = self.http.pending.take() else {
            return false;
        };
        let number = self.http.chunk;
        let summary = if truncated && chunk.declared == 0 {
            format!("Last chunk #{number} · truncated trailers")
        } else if truncated && chunk.data_len == chunk.declared {
            let issue = if suffix.len() == 2 {
                "invalid"
            } else {
                "truncated"
            };
            format!("Chunk #{number} · {issue} delimiter")
        } else if truncated || chunk.data_len != chunk.declared {
            format!(
                "Chunk #{number} · truncated · {} of {} B",
                chunk.data_len, chunk.declared
            )
        } else if chunk.declared == 0 {
            if suffix.len() > 2 {
                format!("Last chunk #{number} · trailers")
            } else {
                format!("Last chunk #{number} · 0 B")
            }
        } else {
            format!("Chunk #{number} · {} B", chunk.data_len)
        };
        let ts_us = chunk.timestamp_us;
        let (bytes, data_range) = chunk.join(suffix);
        self.record_http(ts_us, HttpPartKind::Chunk, summary, data_range, bytes);
        true
    }

    // Only body bytes advance the response cursor. MP4 keeps a shared slice
    // into the same allocation as the original HTTP record.
    fn record_http(
        &mut self,
        timestamp_us: i64,
        kind: HttpPartKind,
        summary: String,
        data_range: Range<usize>,
        bytes: Bytes,
    ) {
        let media = self
            .http
            .map_payload(&bytes, data_range.clone(), &mut self.wire_buf);
        self.append_http(
            timestamp_us,
            summary,
            WireRecord {
                kind: kind.wire(),
                chunk_number: (kind == HttpPartKind::Chunk).then_some(self.http.chunk),
                bytes,
                data_range,
                media: media.into_iter().collect(),
            },
        );
        self.drain_http_boxes();
    }

    fn append_http(&mut self, timestamp_us: i64, summary: String, wire: WireRecord) -> TransportId {
        let index = self.draft.transport.len();
        let id = TransportId(index as u32);
        self.draft.transport.push(TransportEvent {
            id,
            index,
            timestamp_us,
            direction: match wire.kind.direction {
                analyzer_core::WireDirection::Tx => "Tx",
                analyzer_core::WireDirection::Rx => "Rx",
            }
            .to_owned(),
            protocol: "HTTP".to_owned(),
            summary,
            byte_range: 0..0,
            inspect_target: wire.kind.target,
            wire: Some(wire),
        });
        id
    }

    fn handle_signaling(&mut self, ts_us: i64, sig: TapSignalingEvent) {
        use analyzer_core::SignalingEvidence;
        let mut remote_sdp = None;
        let (protocol, direction, summary, bytes_opt, target, evidence) = match sig {
            TapSignalingEvent::SipControl {
                direction,
                status_code,
                bytes,
            } => (
                "SIP".to_owned(),
                format!("{direction:?}"),
                match status_code {
                    Some(code) => format!("SIP {code} ({bytes}B)"),
                    None => format!("SIP request ({bytes}B)"),
                },
                None,
                InspectTarget::RawBytes,
                SignalingEvidence::Withheld,
            ),
            TapSignalingEvent::HttpRawHead {
                direction,
                status_code,
                raw_head,
            } => {
                self.finish_http();
                self.http = HttpProgress {
                    flv_header: (self.format == analyzer_inputs::formats::FLV
                        && direction == TapDir::Rx
                        && status_code == Some(200))
                    .then_some([0; FLVHeader::LEN]),
                    ..HttpProgress::default()
                };
                let (kind, summary) = http_head(direction, status_code, &raw_head);
                return self.record_http(ts_us, kind, summary, 0..0, raw_head);
            }
            TapSignalingEvent::Sdp {
                negotiation,
                kind,
                direction,
                sdp_text,
            } => {
                if direction == TapDir::Rx {
                    remote_sdp = negotiation;
                }
                let b = Bytes::copy_from_slice(sdp_text.as_bytes());
                let is_frag = kind.contains("sdpfrag") || kind.contains("ice-restart");
                let target = if is_frag {
                    analyzer_inputs::targets::TRICKLE_ICE_SDPFRAG
                } else {
                    analyzer_inputs::targets::SDP_SESSION
                };
                (
                    if is_frag { "ICE-FRAG" } else { "SDP" }.to_owned(),
                    format!("{direction:?}"),
                    format!("SDP ({kind})"),
                    Some(b),
                    target,
                    SignalingEvidence::Metadata,
                )
            }
            TapSignalingEvent::RtspControl {
                direction,
                raw_bytes,
                ..
            } => {
                let (summary, transcript) = redacted_rtsp_message(&raw_bytes)
                    .map(|(summary, text)| (summary, Some(text)))
                    .unwrap_or_else(|| ("RTSP control".to_owned(), None));
                (
                    "RTSP".to_owned(),
                    format!("{direction:?}"),
                    summary,
                    None,
                    InspectTarget::RawBytes,
                    transcript.map_or(SignalingEvidence::Withheld, SignalingEvidence::Redacted),
                )
            }
            TapSignalingEvent::RtmpAmfCommand {
                direction,
                name,
                transaction_id,
                raw_payload,
                ..
            } => (
                "RTMP-AMF".to_owned(),
                format!("{direction:?}"),
                match name.as_ref() {
                    "connect" | "createStream" | "deleteStream" | "closeStream" | "close"
                    | "play" | "play2" | "receiveAudio" | "receiveVideo" | "publish" | "seek"
                    | "pause" | "_result" | "_error" | "onStatus" => {
                        format!("AMF `{name}` (tx={transaction_id})")
                    }
                    _ => format!("AMF command (tx={transaction_id})"),
                },
                (direction == TapDir::Rx).then_some(raw_payload),
                InspectTarget::RawBytes,
                if direction == TapDir::Rx {
                    SignalingEvidence::Metadata
                } else {
                    SignalingEvidence::Withheld
                },
            ),
            TapSignalingEvent::MoqtControl {
                direction,
                stream_id,
                raw_bytes,
                ..
            } => {
                return self.record_moq(
                    ts_us,
                    direction,
                    MoqSignaling::capture(stream_id, raw_bytes),
                );
            }
            TapSignalingEvent::MsfCatalog {
                direction,
                raw_json,
                ..
            } => {
                return self.record_moq(ts_us, direction, MoqSignaling::catalog(raw_json));
            }
        };

        let Some(id) = self.observation_id(self.draft.signaling.len()) else {
            return;
        };
        let sig_id = SignalingId(id);
        if let Some(negotiation) = remote_sdp {
            let update = self
                .draft
                .container_configs
                .record_rtp_description(sig_id, negotiation);
            if !self.accept_rtp_update(update) {
                return;
            }
        }
        let range = bytes_opt
            .as_ref()
            .filter(|_| self.format != analyzer_inputs::formats::FLV)
            .map(|b| self.wire_buf.append(b))
            .unwrap_or(0..0);
        self.draft.signaling.push(SignalingEvent {
            id: sig_id,
            index: self.draft.signaling.len(),
            timestamp_us: ts_us,
            direction,
            protocol,
            summary,
            byte_range: range,
            frame_id: None,
            inspect_target: target,
            evidence,
        });
    }

    pub fn push_media_frame(&mut self, item: SequencedMediaFrame) {
        // For HTTP-FLV each container tag is indexed once by the common file
        // indexer. Never concatenate demuxed bytes with the original tag data.
        if self.format == analyzer_inputs::formats::FLV {
            return;
        }
        if self.format == analyzer_inputs::formats::MP4 {
            if !item.frame.is_metadata() {
                self.lineage.mp4_media.insert(item.frame_seq, item.frame);
                self.resolve_mp4(item.frame_seq);
            }
            return;
        }
        if self.format == analyzer_inputs::formats::MPEG_TS {
            if !item.frame.is_metadata() {
                // LiveBacklog may submit its retained header again on
                // recovery. That submission has no new demux observation.
                if matches!(item.frame, StreamMediaFrame::VideoConfig { .. })
                    && self.ts_media.last_video_config.replace(item.frame_seq)
                        == Some(item.frame_seq)
                {
                    self.ts_delivered += 1;
                    return;
                }
                if item.frame.is_video() {
                    self.ts_media.awaiting_pid.push_back(item.frame_seq);
                }
                self.ts_media.frames.insert(item.frame_seq, item.frame);
                self.resolve_ts(item.frame_seq);
            }
            return;
        }
        let dts_ms = item.frame.get_decode_timestamp_ms() as i64;
        let pts_ms = item.frame.get_presentation_timestamp_ms() as i64;
        let cts_ms = pts_ms - dts_ms;
        let frame_id = FrameId(self.draft.frames.len() as u32);
        let pts_ns = item.frame.get_presentation_timestamp_ns();
        self.draft.frame_times.insert(
            frame_id,
            FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000_000,
                },
                ticks: pts_ns,
                elapsed_ticks: pts_ns.into(),
                numerator: 1,
                denominator: 1_000_000_000,
            },
        );

        let mut replay = None;
        match item.frame {
            video @ (StreamMediaFrame::VideoConfig { .. } | StreamMediaFrame::Video { .. }) => {
                let input = VideoInput::from_frame(&video).expect("matched video");
                let codec = input.codec(&self.draft);
                let tid = self.video_track(&codec, video.video_layer().map(str::to_owned));
                let state = self.video_states.entry(tid).or_default();
                if matches!(
                    codec,
                    analyzer_inputs::codecs::AVC | analyzer_inputs::codecs::HEVC
                ) && (self.format == analyzer_inputs::formats::RTSP
                    || self
                        .draft
                        .live_source
                        .as_ref()
                        .is_some_and(|source| source.protocol == analyzer_inputs::protocols::WHEP))
                {
                    if matches!(video, StreamMediaFrame::VideoConfig { .. }) {
                        if let Some((seq, original)) = state.rtp_configuration
                            && seq == item.frame_seq
                        {
                            replay = Some(original);
                        } else {
                            state.rtp_configuration = Some((item.frame_seq, frame_id));
                        }
                    }
                    let configs = &mut self.draft.container_configs;
                    if let Some(original) = replay {
                        configs.record_rtp_replay(frame_id, original);
                    } else {
                        configs.record_rtp_parameters(frame_id, None);
                    }
                }
                let record = state
                    .demuxed
                    .index(&mut self.draft, frame_id, input, |bytes| {
                        self.wire_buf.append(bytes)
                    });
                let track = &mut self.draft.tracks[tid.0 as usize];
                if let Some(configuration) = record.configuration {
                    track.decoder_config = Some(configuration);
                }
                if let Some((width, height)) = record.dimensions {
                    track.width = Some(width);
                    track.height = Some(height);
                }
                if self.video_track_idx == Some(tid.0 as usize) {
                    self.gop_index = record.gop_index;
                }
                let summary = match record.kind {
                    FrameKind::Config => "Live Video Config".to_owned(),
                    FrameKind::VideoKey => format!("Live {} Keyframe", codec.short_name()),
                    _ => format!("Live {} Frame", codec.short_name()),
                };
                self.draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.draft.frames.len(),
                    kind: record.kind,
                    codec,
                    dts_ms,
                    pts_ms,
                    cts_ms,
                    duration_ms: None,
                    byte_range: record.range.clone(),
                    payload_range: record.range,
                    gop_index: record.gop_index,
                    sub_units: record.units,
                    packet_ids: Vec::new(),
                    is_corrupted: record.damaged,
                    is_error_propagated: false,
                    summary,
                });
            }
            StreamMediaFrame::AudioConfig {
                audio_format,
                config,
                ..
            } => {
                // A negotiated configuration consumes no bytes in the recording.
                let record = self
                    .audio
                    .configure(&mut self.draft, frame_id, audio_format, *config);
                self.push_audio(record, 0..0, frame_id, pts_ms);
            }
            StreamMediaFrame::Audio {
                frame_info,
                payload,
            } => {
                let record = self.audio.sample(&self.draft, &frame_info, &payload);
                let range = self.wire_buf.append(&payload);
                self.push_audio(record, range, frame_id, pts_ms);
            }
            StreamMediaFrame::Metadata { .. } => {
                let tid = self.ensure_track(
                    TrackKind::Script,
                    CodecKind::Unknown("AMF".to_owned()),
                    "Live Metadata",
                );
                self.draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.draft.frames.len(),
                    kind: FrameKind::Script,
                    codec: CodecKind::Unknown("AMF".to_owned()),
                    dts_ms,
                    pts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: 0..0,
                    payload_range: 0..0,
                    gop_index: self.gop_index,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: "Live Stream Metadata".to_owned(),
                });
            }
        }
        self.lineage.accepted = Some((item.frame_seq, frame_id));
        if replay.is_none() {
            self.lineage.frames.entry(item.frame_seq).or_default().frame = Some(frame_id);
            self.resolve_frame(item.frame_seq);
        }
    }

    pub(crate) fn finish_recording(
        mut self,
        files: Vec<(std::path::PathBuf, Range<u64>)>,
        delivered: usize,
        observer: &mut dyn analyzer_core::IndexObserver,
    ) -> analyzer_core::AnalyzerResult<AnalysisSession> {
        self.check_recording()?;
        self.finish_http();
        if self.format == analyzer_inputs::formats::MPEG_TS {
            if self.ts_delivered != delivered || !self.ts_media.frames.is_empty() {
                return Err(analyzer_core::AnalyzerError::InvalidRange(
                    "a delivered sample could not be linked to its original TS packets".into(),
                ));
            }
            if !self
                .draft
                .frames
                .iter()
                .any(|f| !matches!(f.kind, FrameKind::Config | FrameKind::Unit))
            {
                return Err(analyzer_core::AnalyzerError::UnsupportedFormat(
                    "the recording contains no MPEG-TS media samples".into(),
                ));
            }
        } else {
            self.mp4.finish_batch(&mut self.draft);
            if self.mp4.delivered() != delivered || !self.lineage.mp4_media.is_empty() {
                return Err(analyzer_core::AnalyzerError::InvalidRange(
                    "a delivered sample could not be linked to its original boxes".into(),
                ));
            }
            if !self
                .draft
                .frames
                .iter()
                .any(|f| f.kind != FrameKind::Config)
            {
                return Err(analyzer_core::AnalyzerError::UnsupportedFormat(
                    "the recording contains no fMP4 media samples".into(),
                ));
            }
        }
        let source = self.wire_buf.snapshot(&self.name).with_file_ranges(files)?;
        for event in self.draft.signaling.iter_mut() {
            event.direction = "FILE".to_owned();
            if let Some((name, _)) = source.relative_file_position(event.byte_range.start) {
                event.summary = format!("{} ({}B)", name.display(), event.byte_range.len());
            }
        }
        SessionBuilder::new(self.format, SessionOrigin::Recording)
            .finish_observed(source, self.draft, observer)
    }

    fn prepare_snapshot(&mut self) -> ByteSource {
        self.mp4.finish_batch(&mut self.draft);
        if self.format == analyzer_inputs::formats::MPEG_TS {
            // These deliveries have no FrameId yet. Count only the current
            // waiters so a late join can restore complete coverage.
            let pending = self
                .ts_media
                .frames
                .values()
                .filter_map(VideoInput::from_frame)
                .filter(|video| {
                    matches!(
                        video.codec(&self.draft),
                        analyzer_inputs::codecs::AVC | analyzer_inputs::codecs::HEVC
                    )
                })
                .count();
            analyzer_inputs::ingest::mpegts::set_pending_video_records(&mut self.draft, pending);
        }
        let source = self.wire_buf.snapshot(&self.name);
        self.published_frames = self.draft.frames.len();
        self.published_packets = self.draft.packets.len();
        self.published_transport = self.draft.transport.len();
        source
    }

    pub fn snapshot(&mut self) -> analyzer_core::AnalyzerResult<AnalysisSession> {
        let source = self.prepare_snapshot();
        self.builder.snapshot_appended(source, &mut self.draft)
    }

    pub fn snapshot_final(&mut self) -> analyzer_core::AnalyzerResult<AnalysisSession> {
        if self.format == analyzer_inputs::formats::MPEG_TS {
            let pids: Vec<_> = self.ts_media.by_pid.keys().copied().collect();
            for pid in pids {
                self.drain_ts_video(pid, TsStage::EndOfCapture);
            }
        }
        let source = self.prepare_snapshot();
        self.builder.snapshot_final(source, &mut self.draft)
    }

    pub(crate) fn snapshot_capture(
        &mut self,
        boundary: analyzer_core::CaptureBoundary,
    ) -> analyzer_core::AnalyzerResult<AnalysisSession> {
        self.draft.capture = Some(boundary);
        if boundary.end.is_some() {
            self.finish_http();
            self.snapshot_final()
        } else {
            self.snapshot()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_common::audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
        SampleRate,
    };
    use codec_common::{
        FrameType,
        video::{VideoCodecCommon, VideoFrameUnit},
    };

    #[test]
    fn delivery_receipts_are_immutable_and_indexed_once_per_event() {
        use analyzer_inputs::ingest::DeliveryConflict;
        use client_utils::tap::TapDeliveryStep as Step;

        let mut live = LiveSessionAccumulator::new("delivery", analyzer_inputs::formats::RTSP);
        let now = Instant::now();
        let tap = |submission, step| {
            TapEvent::Qos(TapQosEvent::FrameDelivery {
                frame_seq: 11,
                submission,
                step,
            })
        };
        live.push_tap_event(now, tap(None, Step::Offered));
        live.push_media_frame(crate::tests::media(11));
        live.push_tap_event(now, tap(Some(1), Step::Submitted));
        let before = live.snapshot().unwrap();
        let query = before.queries();
        let offer = query.delivery_evidence(TransportId(0)).unwrap();
        let submission = query.delivery_evidence(TransportId(1)).unwrap();
        assert_eq!(offer.record, None);
        assert_eq!(submission.record, Some(FrameId(0)));

        for (id, evidence) in [(TransportId(0), offer), (TransportId(1), submission)] {
            let configs = &mut live.draft.container_configs;
            configs
                .record_local_delivery(id, LocalDelivery::Sink(evidence.clone()))
                .unwrap();
            for conflict in [
                DeliveryEvidence {
                    record: Some(FrameId(1)),
                    ..evidence.clone()
                },
                DeliveryEvidence {
                    submission: Some(2),
                    ..evidence.clone()
                },
                DeliveryEvidence {
                    source: Some(DeliverySource {
                        units: vec![8],
                        missing_fragments: 2,
                    }),
                    ..evidence.clone()
                },
            ] {
                assert_eq!(
                    configs.record_local_delivery(id, LocalDelivery::Sink(conflict)),
                    Err(DeliveryConflict(id))
                );
            }
        }
        live.push_tap_event(now, tap(Some(1), Step::Flushed));
        let after = live.snapshot().unwrap();
        for (session, events) in [
            (&before, vec![TransportId(1)]),
            (&after, vec![TransportId(1), TransportId(2)]),
        ] {
            let query = session.queries();
            assert_eq!(query.delivery_evidence(TransportId(0)), Some(offer));
            assert_eq!(query.delivery_evidence(TransportId(1)), Some(submission));
            assert!(
                query
                    .delivery_events(FrameId(0))
                    .unwrap()
                    .iter()
                    .eq(&events)
            );
            assert!(query.delivery_events(FrameId(1)).is_none());
        }
    }

    #[test]
    fn a_conflicting_sink_event_cannot_publish_or_consume_a_frame_binding() {
        use analyzer_core::{LiveQueueDecision, QueueEffect, QueueTrigger};
        use client_utils::tap::TapDeliveryStep as Step;

        let mut live = LiveSessionAccumulator::new("delivery", analyzer_inputs::formats::RTSP);
        let now = Instant::now();
        let decision = LiveQueueDecision {
            trigger: QueueTrigger::VideoSelected,
            effect: QueueEffect::WaitingForKeyframe,
        };
        live.push_media_frame(crate::tests::media(11));
        for step in [Step::Submitted, Step::Flushed] {
            let index = live.draft.transport.len();
            let id = TransportId(index as u32);
            live.draft
                .container_configs
                .record_local_delivery(id, LocalDelivery::Queue(decision))
                .unwrap();
            let tap = || {
                TapEvent::Qos(TapQosEvent::FrameDelivery {
                    frame_seq: 11,
                    submission: Some(1),
                    step,
                })
            };
            live.push_tap_event(now, tap());
            assert_eq!(live.draft.transport.len(), index);
            live.push_tap_event(now, TapEvent::Qos(TapQosEvent::LiveQueue(decision)));
            live.push_tap_event(now, tap());
        }
        let session = live.snapshot().unwrap();
        assert_eq!(live.delivery_failures.total(), 2);
        assert_eq!(session.transport.len(), 4);
        let query = session.queries();
        for id in [TransportId(0), TransportId(2)] {
            assert_eq!(query.live_queue_decision(id), Some(&decision));
            assert!(query.delivery_evidence(id).is_none());
        }
        assert!(
            query
                .delivery_events(FrameId(0))
                .unwrap()
                .iter()
                .copied()
                .eq([TransportId(1), TransportId(3)])
        );
    }

    fn trim(frame_seq: u64, frame: u64) -> analyzer_core::LiveQueueDecision {
        use analyzer_core::{
            LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger, RecoveryCause,
        };
        LiveQueueDecision {
            trigger: QueueTrigger::Offer { frame_seq },
            effect: QueueEffect::Frame {
                frame,
                action: QueueFrameAction::Trimmed {
                    cause: RecoveryCause::FrameLimit,
                },
            },
        }
    }

    #[test]
    fn live_queue_event_identity_keeps_both_indexes_consistent_across_snapshots() {
        use analyzer_inputs::ingest::DeliveryConflict;

        let mut live = LiveSessionAccumulator::new("queue", analyzer_inputs::formats::RTSP);
        let decision = trim(22, 11);
        let tap = || TapEvent::Qos(TapQosEvent::LiveQueue(decision));
        live.push_tap_event(Instant::now(), tap());
        let before = live.snapshot().unwrap();
        let id = before.transport[0].id;
        let configs = &mut live.draft.container_configs;
        configs
            .record_local_delivery(id, LocalDelivery::Queue(decision))
            .unwrap();
        assert_eq!(
            configs.record_local_delivery(id, LocalDelivery::Queue(trim(44, 33))),
            Err(DeliveryConflict(id))
        );

        // The same effect observed in another event is still a distinct fact.
        live.push_tap_event(Instant::now(), tap());
        let after = live.snapshot().unwrap();
        for (session, events) in [(&before, vec![id]), (&after, vec![id, TransportId(1)])] {
            let query = session.queries();
            for &event in &events {
                assert_eq!(query.live_queue_decision(event), Some(&decision));
            }
            for seq in [11, 22] {
                assert!(query.live_queue_events(seq).unwrap().iter().eq(&events));
            }
            for seq in [33, 44] {
                assert!(query.live_queue_events(seq).is_none());
            }
        }
    }

    #[test]
    fn rtp_registration_is_idempotent_and_rejects_reused_event_ids_before_publication() {
        use crate::tests::rtp_negotiation::{description, receive, selected};
        use analyzer_core::{RtpLookup, RtpNegotiationId};
        use analyzer_inputs::ingest::DeliveryConflict;

        let now = Instant::now();
        let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
        let (id, other) = (RtpNegotiationId(1), RtpNegotiationId(2));
        for event in [
            description(Some(id), TapDir::Rx),
            selected(id, 0),
            receive(Some(id), 7),
        ] {
            live.push_tap_event(now, event);
        }
        let first = live.snapshot().unwrap();
        let q = first.queries();
        let (commit, decision) = (TransportId(0), TransportId(1));
        let config = RtpObservation::Configured((*q.rtp_track_config(commit).unwrap()).into());
        let input = RtpObservation::Decision(*q.rtp_evidence(decision).unwrap());
        let c = &mut live.draft.container_configs;
        let signal = SignalingId(0);
        assert_eq!(c.record_rtp_description(signal, id), Ok(RtpUpdate::Stable));
        assert_eq!(
            c.record_rtp_description(signal, other),
            Err(RtpConflict::Signaling(signal))
        );
        for (event, observed, conflict) in [(commit, &config, &input), (decision, &input, &config)]
        {
            assert_eq!(
                c.record_rtp_transport(event, observed.clone(), None),
                Ok(RtpUpdate::Stable)
            );
            assert_eq!(
                c.record_rtp_transport(event, conflict.clone(), None),
                Err(RtpConflict::Transport(event))
            );
            assert_eq!(
                c.record_local_delivery(event, LocalDelivery::Queue(trim(9, 7))),
                Err(DeliveryConflict(event))
            );
        }
        let next = TransportId(2);
        c.record_local_delivery(next, LocalDelivery::Queue(trim(9, 7)))
            .unwrap();
        assert_eq!(
            c.record_rtp_transport(next, input, None),
            Err(RtpConflict::Transport(next))
        );
        live.push_tap_event(now, admission(22, 21, 0, other.0, 42));
        assert!(!live.lineage.waiting_rtp.contains_key(&TapUnitId(22)));
        assert_eq!(live.draft.transport.len(), 2);
        assert_eq!(live.observation_failures.total(), 1);
        // Supply the genuine queue event and ensure rejected observations
        // left neither a reverse link nor a phantom negotiation.
        live.push_tap_event(now, TapEvent::Qos(TapQosEvent::LiveQueue(trim(9, 7))));
        let session = live.snapshot().unwrap();
        assert_eq!(session.transport.len(), 3);
        let q = session.queries();
        assert_eq!(q.rtp_remote_sdp(id), RtpLookup::Unique(signal));
        assert_eq!(q.rtp_configuration(id, 0), RtpLookup::Unique(commit));
        assert!(
            q.rtp_track_events(id, Some(0))
                .unwrap()
                .iter()
                .eq(&[commit, decision])
        );
        assert!(q.rtp_track_events(other, None).is_none());
        assert!(q.live_queue_events(9).unwrap().iter().eq(&[next]));
        // Neither the input nor its generation was claimed by the failed event.
        live.push_tap_event(now, admission(22, 21, 1, id.0, 42));
        let next = live.snapshot().unwrap();
        assert_eq!(next.transport.len(), 4);
        assert_eq!(
            next.queries()
                .rtp_evidence(TransportId(3))
                .unwrap()
                .track_key,
            1
        );
    }

    fn admission(
        unit: u64,
        generation: u64,
        track_key: u64,
        negotiation: u64,
        seq: u16,
    ) -> TapEvent {
        TapEvent::Qos(TapQosEvent::RtpAdmission {
            source: TapRtpSource {
                unit: TapUnitId(unit),
                negotiation: Some(analyzer_core::RtpNegotiationId(negotiation)),
                track_key,
                media_ssrc: Some(77),
                generation: Some(TapUnitId(generation)),
            },
            seq,
            decision: analyzer_core::RtpAdmission::Accepted,
        })
    }

    fn observed_rtp(unit: u64, direction: TapDir) -> TapEvent {
        TapEvent::TransportUnit {
            id: TapUnitId(unit),
            direction,
            kind: TapTransportKind::Rtp {
                transport: client_utils::tap::RtpWireTransport::TcpInterleaved { channel: 0 },
                ssrc: 77,
                payload_type: 96,
                seq: 42,
                timestamp: 0,
                marker: true,
                is_rtx: false,
            },
            payload: Bytes::from_static(&[0x80, 0xe0, 0, 42, 0, 0, 0, 0, 0, 0, 0, 77]),
        }
    }

    fn rtx_config() -> client_utils::tap::TapRtpTrackConfig {
        use client_utils::tap::{TapRtpMapSource, TapRtpPayload, TapRtpRtx, TapRtpTrackConfig};
        TapRtpTrackConfig {
            negotiation: analyzer_core::RtpNegotiationId(1),
            track_key: 0,
            media_index: 0,
            primary: TapRtpPayload {
                payload_type: 96,
                format_index: 0,
                rtpmap: TapRtpMapSource::Attribute(1),
                fmtp_index: Some(2),
            },
            codec: TapRtpCodec::Video("H264"),
            clock_rate: 90_000,
            channels: None,
            initial_config: true,
            rtx: Some(TapRtpRtx {
                payload: TapRtpPayload {
                    payload_type: 97,
                    format_index: 1,
                    rtpmap: TapRtpMapSource::Attribute(3),
                    fmtp_index: Some(4),
                },
                apt: 96,
                rtx_time_ms: None,
            }),
        }
    }

    fn rtx_decision(skipped: bool) -> TapEvent {
        let source = TapRtpSource {
            unit: TapUnitId(89),
            negotiation: Some(analyzer_core::RtpNegotiationId(1)),
            track_key: 0,
            media_ssrc: (!skipped).then_some(77),
            generation: (!skipped).then_some(TapUnitId(88)),
        };
        TapEvent::Qos(if skipped {
            TapQosEvent::RtxSkipped {
                source,
                rtx_ssrc: 999,
                rtx_seq: 88,
                reason: analyzer_core::RtxSkip::PaddingProbe,
            }
        } else {
            TapQosEvent::RtxRecovered {
                source,
                rtx_ssrc: 999,
                rtx_seq: 88,
                recovered_seq: 43,
                repaired_gap: true,
            }
        })
    }

    fn rtx_packet(ssrc: u32, seq: u16, payload_type: u8, probe: bool) -> TapEvent {
        use rtp_formats::{
            codec::rtx::wrap_rtx_packet, header::RtpHeaderBuilder, packet::RtpTrivialPacket,
        };
        // The original SSRC and OSN are deliberately different from the
        // wire identity. An OSN without media is a padding probe.
        let primary = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96.try_into().unwrap())
                .ssrc(77)
                .sequence_number(43)
                .build(),
            if probe {
                Bytes::new()
            } else {
                Bytes::from_static(&[0x65, 0x88])
            },
        );
        let packet = wrap_rtx_packet(&primary, payload_type.try_into().unwrap(), ssrc, seq);
        TapEvent::TransportUnit {
            id: TapUnitId(89),
            direction: TapDir::Rx,
            kind: TapTransportKind::Rtp {
                transport: client_utils::tap::RtpWireTransport::TcpInterleaved { channel: 0 },
                ssrc,
                payload_type,
                seq,
                timestamp: 0,
                marker: false,
                is_rtx: true,
            },
            payload: packet.encode_to_bytes().unwrap(),
        }
    }

    #[test]
    fn rtx_header_conflicts_do_not_commit_packets_claims_or_waiters() {
        let now = Instant::now();
        for skipped in [true, false] {
            for invalid in [
                observed_rtp(89, TapDir::Rx),
                rtx_packet(77, 88, 97, skipped),
                rtx_packet(999, 43, 97, skipped),
            ] {
                let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
                live.push_tap_event(now, invalid.clone());
                live.push_tap_event(now, rtx_decision(skipped));
                assert_eq!(live.observation_failures.total(), 1);
                assert!(live.draft.transport.is_empty());
                assert!(live.lineage.waiting_rtp.is_empty());
                assert!(!live.lineage.units.contains_key(&TapUnitId(88)));

                let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
                live.push_tap_event(now, rtx_decision(skipped));
                live.push_tap_event(now, invalid);
                let pending = live.snapshot().unwrap();
                assert_eq!(live.observation_failures.total(), 1);
                assert!(pending.packets.is_empty());
                assert_eq!(pending.source.len(), 0);
                live.push_tap_event(now, rtx_packet(999, 88, 97, skipped));
                let linked = live.snapshot().unwrap();
                assert_eq!(linked.append_base_revision(), None);
                assert_eq!(pending.queries().related_packet(TransportId(0)), None);
                assert_eq!(
                    linked.queries().related_packet(TransportId(0)),
                    Some(PacketId(0))
                );
            }
        }
    }

    #[test]
    fn rtx_conflicting_decisions_do_not_replace_the_original_or_register_waiters() {
        let now = Instant::now();
        for invalid in [rtx_decision(true), admission(89, 88, 0, 1, 88)] {
            for packet_first in [false, true] {
                let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
                let packet = rtx_packet(999, 88, 97, false);
                if packet_first {
                    live.push_tap_event(now, packet.clone());
                }
                live.push_tap_event(now, rtx_decision(false));
                live.push_tap_event(now, invalid.clone());
                assert_eq!(live.observation_failures.total(), 1);
                assert_eq!(live.draft.transport.len(), 1);
                if !packet_first {
                    assert_eq!(live.lineage.waiting_rtp[&TapUnitId(89)], [TransportId(0)]);
                    live.push_tap_event(now, packet);
                }
                live.push_tap_event(now, admission(89, 88, 0, 1, 43));
                let snapshot = live.snapshot().unwrap();
                assert_eq!(snapshot.transport.len(), 2);
                for event in [TransportId(0), TransportId(1)] {
                    assert_eq!(snapshot.queries().related_packet(event), Some(PacketId(0)));
                }
                assert!(matches!(
                    snapshot
                        .queries()
                        .rtp_evidence(TransportId(1))
                        .unwrap()
                        .decision,
                    RtpDecision::Admission { seq: 43, .. }
                ));
            }
        }
    }

    #[test]
    fn rtx_configuration_is_checked_before_linking_in_any_arrival_order() {
        use analyzer_core::{RtpLookup, RtpNegotiationId};

        let now = Instant::now();
        let id = RtpNegotiationId(1);
        let mut disabled = rtx_config();
        disabled.rtx = None;
        for skipped in [true, false] {
            let mut events = [
                TapEvent::Qos(TapQosEvent::RtpTrackConfigured(disabled)),
                rtx_decision(skipped),
            ];
            for _ in 0..2 {
                let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
                for event in events.clone() {
                    live.push_tap_event(now, event);
                }
                let snapshot = live.snapshot().unwrap();
                assert_eq!(live.observation_failures.total(), 1);
                assert_eq!(snapshot.transport.len(), 1);
                assert_eq!(
                    snapshot
                        .queries()
                        .rtp_track_events(id, Some(0))
                        .unwrap()
                        .len(),
                    1
                );
                events.reverse();
            }
            let mut events = [
                TapEvent::Qos(TapQosEvent::RtpTrackConfigured(rtx_config())),
                rtx_decision(skipped),
                rtx_packet(999, 88, 98, skipped),
            ];
            for _ in 0..2 {
                for _ in 0..3 {
                    let mut live =
                        LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
                    for event in events.clone() {
                        live.push_tap_event(now, event);
                    }
                    let snapshot = live.snapshot().unwrap();
                    assert_eq!(live.observation_failures.total(), 1);
                    assert_eq!(snapshot.transport.len() + snapshot.packets.len(), 2);
                    let q = snapshot.queries();
                    assert!(
                        q.rtp_configuration(id, 0) == RtpLookup::Missing
                            || snapshot
                                .transport
                                .iter()
                                .all(|event| q.related_packet(event.id).is_none())
                    );
                    events.rotate_left(1);
                }
                events.reverse();
            }
        }
    }

    #[test]
    fn invalid_rtx_positions_cannot_claim_an_event_id_or_rebind_an_earlier_snapshot() {
        use analyzer_core::{RtpLookup, RtpNegotiationId};
        let now = Instant::now();
        let id = RtpNegotiationId(1);
        let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
        for event in [
            observed_rtp(88, TapDir::Rx),
            rtx_decision(false),
            admission(89, 88, 0, 1, 43),
            rtx_packet(999, 88, 97, false),
        ] {
            live.push_tap_event(now, event);
        }
        let mut invalid = rtx_config();
        invalid.rtx.as_mut().unwrap().payload.rtpmap = invalid.primary.rtpmap;
        live.push_tap_event(now, TapEvent::Qos(TapQosEvent::RtpTrackConfigured(invalid)));
        let before = live.snapshot().unwrap();
        assert_eq!(live.observation_failures.total(), 1);
        assert_eq!(before.transport.len(), 2);
        live.push_tap_event(
            now,
            TapEvent::Qos(TapQosEvent::RtpTrackConfigured(rtx_config())),
        );
        let after = live.snapshot().unwrap();
        assert_eq!(after.append_base_revision(), None);
        assert_eq!(
            before.queries().rtp_configuration(id, 0),
            RtpLookup::Missing
        );
        let q = after.queries();
        assert_eq!(
            q.rtp_configuration(id, 0),
            RtpLookup::Unique(TransportId(2))
        );
        assert!(q.rtp_track_events(id, Some(0)).unwrap().iter().eq(&[
            TransportId(0),
            TransportId(1),
            TransportId(2)
        ]));
        for event in [TransportId(0), TransportId(1)] {
            assert_eq!(q.related_packet(event), Some(PacketId(1)));
        }
        assert_eq!(live.observation_failures.total(), 1);
    }

    #[test]
    fn an_unscoped_rtx_claim_checks_the_same_unit_without_acquiring_a_negotiation() {
        let now = Instant::now();
        let mut unscoped = rtx_decision(false);
        let TapEvent::Qos(TapQosEvent::RtxRecovered { source, .. }) = &mut unscoped else {
            unreachable!()
        };
        source.negotiation = None;
        for enabled in [true, false] {
            let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
            let mut config = rtx_config();
            if !enabled {
                config.rtx = None;
            }
            for event in [
                TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)),
                admission(89, 88, 0, 1, 43),
                unscoped.clone(),
            ] {
                live.push_tap_event(now, event);
            }
            let snapshot = live.snapshot().unwrap();
            let q = snapshot.queries();
            let unbound = q.rtp_evidence(TransportId(2));
            assert_eq!(unbound.is_some(), enabled);
            assert_eq!(unbound.and_then(|input| input.negotiation), None);
            assert_eq!(
                q.rtp_track_events(config.negotiation, None).unwrap().len(),
                2
            );
            assert_eq!(live.observation_failures.total(), u64::from(!enabled));
        }
    }

    #[test]
    fn a_receive_event_cannot_bind_an_outbound_unit_or_reuse_its_packet_id() {
        let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
        let now = Instant::now();
        live.push_tap_event(now, observed_rtp(88, TapDir::Tx));
        let before = live.snapshot().unwrap();
        live.push_tap_event(now, admission(88, 88, 0, 1, 42));
        live.push_tap_event(now, observed_rtp(88, TapDir::Rx));
        live.push_tap_event(now, admission(89, 88, 0, 1, 43));
        let rejected = live.snapshot().unwrap();
        assert_eq!(live.observation_failures.total(), 3);
        assert_eq!(rejected.packets.len(), 1);
        assert_eq!(rejected.source.len(), before.source.len());
        assert!(rejected.transport.is_empty());
        // The bad generation did not claim input 89.
        live.push_tap_event(now, observed_rtp(89, TapDir::Rx));
        live.push_tap_event(now, admission(89, 89, 1, 2, 42));
        let after = live.snapshot().unwrap();
        assert_eq!(
            after.queries().related_packet(TransportId(0)),
            Some(PacketId(1))
        );
        assert!(rejected.transport.is_empty());
    }

    #[test]
    fn late_input_claims_do_not_satisfy_media_or_receive_waiters_until_a_valid_packet_arrives() {
        let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
        let now = Instant::now();
        // Multiple RED blocks may use the same physical input.
        live.push_tap_event(now, admission(88, 88, 0, 1, 41));
        live.push_tap_event(now, admission(88, 88, 0, 1, 42));
        live.push_tap_event(
            now,
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq: 7,
                units: [TapUnitId(88)].into_iter().collect(),
                source: None,
                missing_fragments: 0,
                is_keyframe: true,
            }),
        );
        live.push_media_frame(crate::tests::media(7));
        let pending = live.snapshot().unwrap();
        assert!(pending.frames[0].packet_ids.is_empty());
        live.push_tap_event(now, observed_rtp(88, TapDir::Tx));
        let rejected = live.snapshot().unwrap();
        assert_eq!(live.observation_failures.total(), 1);
        assert!(rejected.packets.is_empty());
        assert!(rejected.frames[0].packet_ids.is_empty());
        live.push_tap_event(now, observed_rtp(88, TapDir::Rx));
        let after = live.snapshot().unwrap();
        assert_eq!(after.frames[0].packet_ids, [PacketId(0)]);
        assert!(pending.frames[0].packet_ids.is_empty());
        for event in [TransportId(0), TransportId(1)] {
            assert_eq!(pending.queries().related_packet(event), None);
            assert_eq!(rejected.queries().related_packet(event), None);
            assert_eq!(after.queries().related_packet(event), Some(PacketId(0)));
        }
    }

    #[test]
    fn a_late_window_origin_is_checked_but_never_resolves_the_input() {
        let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
        let now = Instant::now();
        live.push_tap_event(now, admission(89, 88, 0, 1, 43));
        live.push_tap_event(
            now,
            TapEvent::TransportUnit {
                id: TapUnitId(88),
                direction: TapDir::Rx,
                kind: TapTransportKind::Rtcp {
                    transport: client_utils::tap::RtpWireTransport::TcpInterleaved { channel: 1 },
                },
                payload: Bytes::from_static(&[0x80, 201, 0, 1, 0, 0, 0, 77]),
            },
        );
        assert_eq!(live.observation_failures.total(), 1);
        assert!(live.draft.packets.is_empty());
        live.push_tap_event(now, observed_rtp(88, TapDir::Rx));
        let generation = live.snapshot().unwrap();
        assert_eq!(generation.packets.len(), 1);
        assert_eq!(generation.queries().related_packet(TransportId(0)), None);
        live.push_tap_event(now, observed_rtp(89, TapDir::Rx));
        let complete = live.snapshot().unwrap();
        assert_eq!(
            complete.queries().related_packet(TransportId(0)),
            Some(PacketId(1))
        );
        assert_eq!(generation.queries().related_packet(TransportId(0)), None);
    }

    #[test]
    fn an_input_and_its_window_origin_are_claimed_together_by_one_receiver() {
        for (track, negotiation) in [(1, 1), (0, 2)] {
            let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
            let now = Instant::now();
            live.push_tap_event(now, observed_rtp(88, TapDir::Rx));
            live.push_tap_event(now, admission(88, 88, 0, 1, 42));
            let original = live.snapshot().unwrap();
            live.push_tap_event(now, admission(88, 88, track, negotiation, 42));
            live.push_tap_event(now, admission(89, 88, track, negotiation, 43));
            assert_eq!(live.observation_failures.total(), 2);
            // Unit 89 can still be claimed by the original receiver.
            live.push_tap_event(now, admission(89, 88, 0, 1, 43));
            live.push_tap_event(now, observed_rtp(89, TapDir::Rx));
            let after = live.snapshot().unwrap();
            assert_eq!(original.transport.len(), 1);
            assert_eq!(after.transport.len(), 2);
            assert_eq!(
                after.queries().related_packet(TransportId(0)),
                Some(PacketId(0))
            );
            assert_eq!(
                after.queries().related_packet(TransportId(1)),
                Some(PacketId(1))
            );
        }
    }

    #[test]
    fn unbound_auxiliary_packets_are_distinct_from_ingest_failures() {
        use analyzer_core::RtpAdmission;
        for outcome in [RtpAdmission::AuxiliaryRejected, RtpAdmission::IngestFailed] {
            let mut live = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
            live.push_tap_event(
                Instant::now(),
                TapEvent::Qos(TapQosEvent::RtpAdmission {
                    source: TapRtpSource {
                        negotiation: None,
                        unit: TapUnitId(8),
                        track_key: 1,
                        media_ssrc: None,
                        generation: None,
                    },
                    seq: 42,
                    decision: outcome,
                }),
            );
            let session = live.snapshot().unwrap();
            let evidence = session.queries().rtp_evidence(TransportId(0)).unwrap();
            assert_eq!(
                evidence.decision,
                RtpDecision::Admission { seq: 42, outcome }
            );
            assert_eq!((evidence.packet_id, evidence.generation), (None, None));
            assert!(session.frames.is_empty());
        }
    }

    #[test]
    fn reconstructed_flv_preamble_follows_accepted_tags_and_keeps_earlier_snapshots() {
        let mut live = LiveSessionAccumulator::new("capture", analyzer_inputs::formats::FLV);
        let snapshot = |live: &mut LiveSessionAccumulator| live.wire_buf.snapshot("capture");
        let start = snapshot(&mut live);
        // Legacy AAC raw packet and AVC sequence end, each without its file back-pointer.
        let audio = Bytes::from_static(b"\x08\0\0\x03\0\0\x01\0\0\0\0\xaf\x01X");
        let video = Bytes::from_static(b"\x09\0\0\x05\0\0\x02\0\0\0\0\x17\x02\0\0\0");
        live.push_flv_tag(1, &audio);
        let first = snapshot(&mut live);
        live.push_flv_tag(2, &video);
        let both = snapshot(&mut live);
        for (source, flags, count) in [(start, 0, 0), (first, 4, 1), (both, 5, 2)] {
            let mut expected = b"FLV\x01\0\0\0\0\x09\0\0\0\0".to_vec();
            expected[4] = flags;
            for tag in [&audio, &video].into_iter().take(count) {
                expected.extend_from_slice(tag);
                expected.extend_from_slice(&(tag.len() as u32).to_be_bytes());
            }
            assert_eq!(source.as_slice(), expected);
        }
    }

    #[test]
    fn failed_indexes_are_sampled_per_capture_or_returned_to_the_recording_owner() {
        use media_core::sample::{SamplePayload, SampleSource, SourceSpan};
        use yams_diagnostics::typed_causes;

        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let mut flv = LiveSessionAccumulator::new("PRIVATE", analyzer_inputs::formats::FLV);
        let original = flv.stats();
        for ts in 0..9 {
            flv.push_flv_tag(ts, &Bytes::from_static(b"\x08\0\0"));
        }
        assert_eq!(flv.flv_failures.total(), 9);
        assert_eq!(flv.stats(), original);
        let fail = |acc: &mut LiveSessionAccumulator| {
            let now = Instant::now();
            let init = TapUnitId(1);
            // Inject an indexed packet directly to isolate bad sample spans from
            // the independent validation of playlist initialization boxes.
            let prepared = acc.prepare_packet(init, TapUnitKind::Other).unwrap();
            let range = acc.wire_buf.append(b"\0\0\0\x08moov");
            let packet = mp4::push_box(&mut acc.draft, *b"moov", range, 0);
            assert_eq!(packet, prepared.id());
            acc.record_packet(prepared);
            for frame_seq in 1..=9 {
                let config = AudioConfig::Opus(OpusConfig::default());
                acc.push_media_frame(SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame: StreamMediaFrame::AudioConfig {
                        timestamp_nano: 0,
                        audio_format: config.audio_format().unwrap(),
                        config: Box::new(config),
                    },
                });
                acc.push_tap_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units: Default::default(),
                        missing_fragments: 0,
                        is_keyframe: true,
                        source: Some(TapFrameSource::IsoBmff(
                            client_utils::tap::TapSampleSource {
                                init,
                                discontinuity_sequence: None,
                                sample: SampleSource {
                                    track_id: 7,
                                    generation: 0,
                                    description_index: 1,
                                    payload: SamplePayload::Description(SourceSpan {
                                        offset: 8,
                                        size: frame_seq as u32,
                                    }),
                                },
                            },
                        )),
                    }),
                );
            }
            assert_eq!(acc.stats(), (0, 1, 8));
        };
        let mut live = LiveSessionAccumulator::new("PRIVATE", analyzer_inputs::formats::MP4);
        fail(&mut live);
        let mut queue = LiveSessionAccumulator::new("PRIVATE", analyzer_inputs::formats::RTSP);
        let id = TransportId(0);
        let original = analyzer_core::LiveQueueDecision {
            trigger: analyzer_core::QueueTrigger::VideoSelected,
            effect: analyzer_core::QueueEffect::WaitingForKeyframe,
        };
        queue
            .draft
            .container_configs
            .record_local_delivery(id, LocalDelivery::Queue(original))
            .unwrap();
        for frame_seq in 1..=9 {
            let conflicting = analyzer_core::LiveQueueDecision {
                trigger: analyzer_core::QueueTrigger::Offer { frame_seq },
                ..original
            };
            queue.push_tap_event(
                Instant::now(),
                TapEvent::Qos(TapQosEvent::LiveQueue(conflicting)),
            );
        }
        assert!(queue.draft.transport.is_empty());
        assert_eq!(queue.delivery_failures.total(), 9);
        queue.push_tap_event(
            Instant::now(),
            TapEvent::Qos(TapQosEvent::LiveQueue(original)),
        );
        let session = queue.snapshot().unwrap();
        assert_eq!(session.transport.len(), 1);
        assert_eq!(session.queries().live_queue_decision(id), Some(&original));
        assert!(session.queries().live_queue_events(1).is_none());

        let observed = logs.contents();
        assert!(observed.contains("delivery.queue_conflict"), "{observed}");
        for operation in [
            "analyzer.index_flv",
            "analyzer.index_mp4",
            "analyzer.index_delivery",
        ] {
            let lines: Vec<_> = observed.lines().filter(|l| l.contains(operation)).collect();
            assert_eq!(lines.len(), 4, "{observed}");
            for (line, count) in lines.iter().zip([1, 2, 4, 8]) {
                assert!(line.contains(&format!("count={count}")), "{line}");
            }
        }
        assert!(observed.contains("wire.unexpected_eof"), "{observed}");
        assert!(observed.contains("mp4.sample_range"));
        assert!(!observed.contains("PRIVATE"));

        let mut recording = LiveSessionAccumulator::recording("PRIVATE");
        fail(&mut recording);
        let error = recording.finish_recording(vec![], 9, &mut ()).unwrap_err();
        assert!(matches!(error, AnalyzerError::RecordingSample(_)));
        assert!(typed_causes::<AnalyzerError>(&error).any(|e| matches!(
            e,
            AnalyzerError::SampleRange {
                packet: 0,
                offset: 8,
                size: 1,
                available: 8
            }
        )));
        assert!(error.public_message().contains("frame_seq=1 track_id=7"));
        assert_eq!(logs.contents(), observed);
    }

    #[test]
    fn live_av1_sequences_are_scoped_to_their_track_and_invalidated_on_damage() {
        use codec_common::{MediaFrameTimestamp, video::VideoFrameInfo};
        let mut live = LiveSessionAccumulator::new("layers", analyzer_inputs::formats::RTSP);
        let reduced = &[0x0a, 4, 0x18, 0, 0, 0x11][..];
        let picture = &[0x32, 1, 0x30][..];
        for (seq, (layer, data)) in [
            ("a", reduced),
            ("b", picture),
            ("a", picture),
            ("a", &[0x0a, 1, 0xe0]),
            ("a", picture),
            ("b", &[0x32, 1, 0x10]),
            ("a", reduced),
            ("a", picture),
        ]
        .into_iter()
        .enumerate()
        {
            let mut frame_info = VideoFrameInfo::new(
                VideoCodecCommon::AV1,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(seq as u64 * 1_000_000),
            );
            frame_info.layer_id = Some(layer.into());
            live.push_media_frame(SequencedMediaFrame {
                frame_seq: seq as u64,
                received_at: Instant::now(),
                frame: StreamMediaFrame::Video {
                    frame_info,
                    payload: VideoFrameUnit::Av1 {
                        frame: Bytes::copy_from_slice(data),
                    },
                },
            });
        }
        let s = live.snapshot().unwrap();
        assert_eq!(s.tracks.len(), 2);
        assert_eq!(s.frames[1].kind, FrameKind::VideoDelta);
        assert_eq!(s.frames[2].kind, FrameKind::VideoKey);
        assert!(s.frames[3].is_corrupted);
        assert_eq!(s.frames[4].kind, FrameKind::VideoDelta);
        assert_eq!(s.frames[5].gop_index, 1);
        assert_eq!(s.frames[7].gop_index, 2);
    }

    #[test]
    fn live_opus_indexes_demuxed_payloads_and_rejects_undeclared_multistream_layouts() {
        let mut live = LiveSessionAccumulator::new("audio", analyzer_inputs::formats::RTSP);
        let config = |channels| {
            let config = AudioConfig::Opus(OpusConfig {
                channels,
                ..Default::default()
            });
            StreamMediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: config.audio_format().unwrap(),
                config: Box::new(config),
            }
        };
        let packet = |payload: &'static [u8]| StreamMediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo, // Transport defaults are not packet channel counts.
                12_500_000,
            ),
            payload: Bytes::from_static(payload),
        };
        let mono = b"\xf8\xff\xfe";
        for (i, frame) in [
            config(ChannelLayout::Stereo),
            packet(mono),
            config(ChannelLayout::Channels(6)),
            packet(mono),
            config(ChannelLayout::Stereo),
            packet(b"\xfc\xff\xfe"),
            packet(b"\xff"),
        ]
        .into_iter()
        .enumerate()
        {
            live.push_media_frame(SequencedMediaFrame {
                frame_seq: i as u64,
                received_at: Instant::now(),
                frame,
            });
        }
        let session = live.snapshot().unwrap();
        assert!(session.frames[0].payload_range.is_empty());
        let first = &session.frames[1];
        assert_eq!(first.codec, analyzer_inputs::codecs::OPUS);
        assert_eq!(session.track(first.track_id).unwrap().channels, Some(1));
        assert_eq!(
            session.audio_properties(first.id).unwrap().channels,
            Some(1)
        );
        assert_eq!(
            session
                .source
                .slice_bytes(first.payload_range.clone())
                .unwrap()
                .as_ref(),
            mono
        );
        assert_eq!(session.frame_time(first.id).unwrap().micros(), 12_500);
        assert_eq!(first.duration_ms, Some(20));
        assert!(session.frames[0].sub_units.is_empty());
        assert!(session.frames[3].sub_units.is_empty());
        let unit = session.sub_unit(first.sub_units[0]).unwrap();
        assert_eq!(unit.inspect_target, analyzer_inputs::targets::OPUS_PACKET);
        assert_eq!(unit.byte_range, first.payload_range);
        assert!(matches!(session.frames[3].codec, CodecKind::Unknown(_)));
        let last = &session.frames[5];
        assert_eq!(last.codec, analyzer_inputs::codecs::OPUS);
        assert_eq!(session.track(last.track_id).unwrap().channels, Some(2));
        assert_eq!(
            session.track(last.track_id).unwrap().sample_rate,
            Some(48_000)
        );
        assert!(session.frames[6].is_corrupted);
    }

    #[test]
    fn live_opus_uses_negotiated_surround_layout_and_the_exact_packet_clock() {
        let mut live = LiveSessionAccumulator::new("surround", analyzer_inputs::formats::RTSP);
        let head = codec_opus::head::OpusHead::with_channels_and_sample_rate(6, 44_100, 0).unwrap();
        let config = AudioConfig::Opus(OpusConfig::from_opus_head(&head));
        let format = config.audio_format().unwrap();
        let frames = [
            StreamMediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: format,
                config: Box::new(config),
            },
            StreamMediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Channels(6),
                    12_500_000,
                ),
                // Three self-delimited streams followed by the ordinary last packet.
                payload: Bytes::from_static(&[
                    0xe4, 2, 0xff, 0xfe, 0xe4, 2, 0xff, 0xfe, 0xe0, 2, 0xff, 0xfe, 0xe0, 0xff, 0xfe,
                ]),
            },
        ];
        for (i, frame) in frames.into_iter().enumerate() {
            live.push_media_frame(SequencedMediaFrame {
                frame_seq: i as u64,
                received_at: Instant::now(),
                frame,
            });
        }
        let session = live.snapshot().unwrap();
        let sample = &session.frames[1];
        assert!(!sample.is_corrupted);
        assert_eq!(sample.codec, analyzer_inputs::codecs::OPUS);
        assert_eq!(sample.sub_units.len(), 1);
        assert_eq!(session.track(sample.track_id).unwrap().channels, Some(6));
        let properties = session.audio_properties(sample.id).unwrap();
        assert_eq!(properties.channels, Some(6));
        assert_eq!(properties.sample_rate, Some(48_000));
        assert_eq!(session.audio_duration_us(sample.id), Some(2_500));
    }

    #[test]
    fn live_isobmff_box_and_hls_dash_manifests_map_to_typed_inspect_targets() {
        use analyzer_core::{EntityAnchor, inspect_lineage_node};

        let mut live = LiveSessionAccumulator::new(
            "http://127.0.0.1:8000/hls/master.m3u8",
            InputFormat::UNKNOWN,
        );
        let now = Instant::now();

        let playlist =
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg_0.m4s\n";
        live.push_tap_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Tx,
                status_code: None,
                raw_head: Bytes::from_static(
                    b"GET /hls/index.m3u8 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                ),
            }),
        );
        live.push_tap_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(200),
                raw_head: Bytes::from(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n",
                    playlist.len()
                )),
            }),
        );
        live.push_http_body(now, HttpBodyKind::Body, Bytes::from_static(playlist));
        live.push_manifest(now, ManifestKind::HlsPlaylist, Bytes::from_static(playlist));

        // 20-byte ISO BMFF `ftyp` box: size=20, type="ftyp", major="isom", minor=512, compat=["cmfc"]
        let ftyp = Bytes::from_static(b"\x00\x00\x00\x14ftypisom\x00\x00\x02\x00cmfc");
        live.push_tap_event(
            now,
            TapEvent::TransportUnit {
                id: TapUnitId(1),
                direction: TapDir::Rx,
                kind: TapTransportKind::IsobmffBox {
                    box_type: *b"ftyp",
                    position: None,
                },
                payload: ftyp,
            },
        );

        let session = live.snapshot().unwrap();
        assert_eq!(session.packets.len(), 1);
        assert_eq!(
            session.packets[0].inspect_target,
            analyzer_inputs::targets::ISOBMFF_BOX
        );
        let pkt_lineage = session.resolve_lineage(EntityAnchor::Packet(session.packets[0].id));
        let pkt_view = inspect_lineage_node(&session, pkt_lineage.active_node().unwrap()).unwrap();
        assert_eq!(pkt_view.error_message, None);
        assert!(pkt_view.tree.find_by_path("major_brand").is_some());

        assert_eq!(session.signaling.len(), 1);
        assert_eq!(
            session.signaling[0].inspect_target,
            analyzer_inputs::targets::HLS_PLAYLIST
        );
        let sig_lineage = session.resolve_lineage(EntityAnchor::Signaling(session.signaling[0].id));
        let sig_view = inspect_lineage_node(&session, sig_lineage.active_node().unwrap()).unwrap();
        assert_eq!(sig_view.error_message, None);
        assert!(sig_view.tree.nodes.len() > 3);
    }
}
