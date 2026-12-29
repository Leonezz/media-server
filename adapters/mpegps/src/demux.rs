//! Bounded streaming MPEG-2 Program Stream (`PS`) demuxer.

use std::collections::{BTreeSet, HashMap};

use bytes::{Buf, Bytes, BytesMut};
use codec_aac::adts::{AdtsFrame, AdtsHeader};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AdtsStream, AudioCodecCommon, AudioConfig, AudioFrameInfo, COMMON_AUDIO_TIMESCALE,
        ChannelLayout, G711Config, SampleFormat, SampleRate, adts_frame_ticks,
    },
    video::{
        H264VideoConfig, HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo,
        VideoFrameUnit, reader::AnnexBCodec,
    },
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
};
use media_core::MediaFrame;
use mpegps_formats::{
    MpegPsFormatResult, PES_START_CODE_PREFIX, PsPackHeader, PsPesPacket, PsRecord, Timestamp33,
    stream_id, stream_type,
};
use wire_codec::nalu::find_annexb_nalu_ranges;
use wire_codec::{WireDecode, WireFrame};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    clock::PsClockUnwrapper,
    errors::{MpegPsAdapterError, MpegPsAdapterResult},
};

/// Maximum buffered PS byte stream retained during reassembly (4 MiB).
pub const MAX_DEMUX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Maximum discarded bytes while resynchronizing to the next `00 00 01 xx` start code (64 KiB).
pub const MAX_RESYNC_BYTES: usize = 64 * 1024;

/// Media from one committed record. Completed video precedes changes to
/// declarations. Audio borrows its payload bytes from this record's PES.
#[derive(Default)]
pub struct PsRecordOutput {
    pub video: Vec<PsVideoAccessUnit>,
    pub audio: Vec<MediaFrame>,
    /// End the previous generation for precisely these stream IDs. Includes
    /// the transition between an inferred stream and an explicit declaration.
    /// A program end resets all streams implicitly and leaves this set empty.
    pub invalidated: BTreeSet<u8>,
}

impl PsRecordOutput {
    fn append_to(self, out: &mut Vec<MediaFrame>) {
        for unit in self.video {
            out.extend(unit.frames);
        }
        // Do not pin the streaming reassembly buffer in a queued audio frame.
        for mut frame in self.audio {
            if let MediaFrame::Audio { payload, .. } = &mut frame {
                *payload = Bytes::copy_from_slice(payload);
            }
            out.push(frame);
        }
    }
}

/// Even unavailable access units consume their own PES fragments.
pub struct PsVideoAccessUnit {
    pub stream_id: u8,
    pub kind: PsVideoKind,
    pub frames: Vec<MediaFrame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsVideoKind {
    Supported(AnnexBCodec),
    Unsupported { stream_type: u8 },
    Unidentified,
}

impl PsVideoKind {
    /// A current PSM is authoritative even for stream types we cannot decode.
    pub const fn declared(stream_type: u8) -> Self {
        match stream_type {
            stream_type::H264 => Self::Supported(AnnexBCodec::Avc),
            stream_type::HEVC => Self::Supported(AnnexBCodec::Hevc),
            _ => Self::Unsupported { stream_type },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioStreamKind {
    AacAdts,
    G711A,
    G711U,
}

struct PendingVideoAu {
    stream_id: u8,
    pts: Option<Timestamp33>,
    dts: Option<Timestamp33>,
    pts_ns: u64,
    dts_ns: u64,
    data: Vec<u8>,
}

impl PendingVideoAu {
    fn has_timing(&self) -> bool {
        self.pts.is_some() || self.dts.is_some()
    }

    fn ends_before(&self, pes: &PsPesPacket) -> bool {
        self.has_timing()
            && ((pes.pts.is_some() && pes.pts != self.pts)
                || (pes.dts.is_some() && pes.dts != self.dts))
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct AvcParameters {
    sps: Option<Bytes>,
    pps: Option<Bytes>,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct HevcParameters {
    vps: Option<Bytes>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
}

enum VideoParameters {
    Avc(AvcParameters),
    Hevc(HevcParameters),
}

impl VideoParameters {
    fn codec(&self) -> AnnexBCodec {
        match self {
            Self::Avc(_) => AnnexBCodec::Avc,
            Self::Hevc(_) => AnnexBCodec::Hevc,
        }
    }
}

/// The record reader and the streaming framer share this single owner of
/// stream declarations, timestamps and partially assembled access units.
#[derive(Default)]
pub struct MpegPsRecordDemuxer {
    clock: PsClockUnwrapper,
    stream_types: HashMap<u8, u8>,
    pending_video: Vec<PendingVideoAu>,
    video: HashMap<u8, VideoParameters>,
    audio: HashMap<u8, AudioState>,
}

#[derive(Clone, Default)]
struct AudioState {
    config: AudioParameters,
    anchor_ns: u64,
}

#[derive(Clone, Default)]
enum AudioParameters {
    #[default]
    Unconfigured,
    Aac {
        stream: AdtsStream,
        ticks: u64,
    },
    G711(G711Config),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Framing {
    ByteStream,
    Packet,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PacketSync {
    AwaitPack,
    Aligned,
}

/// Stateful streaming MPEG-2 Program Stream demuxer emitting [`MediaFrame`]s.
#[derive(Default)]
pub struct MpegPsDemuxer {
    buf: BytesMut,
    records: MpegPsRecordDemuxer,
    resynced_bytes: usize,
}

impl MpegPsDemuxer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Discard any partial in-flight byte buffer and video access unit (e.g. after RTP loss).
    pub fn reset_partial(&mut self) {
        self.buf.clear();
        self.records.pending_video.clear();
        self.records.invalidate_adts_programs();
        self.resynced_bytes = 0;
    }

    /// Append frames from each complete record. On error the caller still
    /// owns the committed prefix, including its configuration changes.
    pub fn push(&mut self, data: &[u8], out: &mut Vec<MediaFrame>) -> MpegPsAdapterResult<()> {
        self.buffer(data)?;
        self.read_records(Framing::ByteStream, out)
    }

    fn buffer(&mut self, data: &[u8]) -> MpegPsAdapterResult<()> {
        let len = self.buf.len().saturating_add(data.len());
        if len > MAX_DEMUX_BUFFER_BYTES {
            return Err(MpegPsAdapterError::BufferLimitExceeded {
                len,
                limit: MAX_DEMUX_BUFFER_BYTES,
            });
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// RTP loss invalidates the AU, so a PES alone cannot restore alignment.
    /// Keep only a possible split start code or incomplete pack header.
    pub(super) fn push_rtp(
        &mut self,
        data: &[u8],
        sync: PacketSync,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<PacketSync> {
        self.buffer(data)?;
        if sync == PacketSync::AwaitPack && !self.seek_pack() {
            return Ok(PacketSync::AwaitPack);
        }
        self.read_records(Framing::Packet, out)?;
        Ok(PacketSync::Aligned)
    }

    fn seek_pack(&mut self) -> bool {
        let code = PsPackHeader::START_CODE;
        while let Some(offset) = self.buf.windows(code.len()).position(|w| w == code) {
            self.buf.advance(offset);
            match PsRecord::peek_frame_len(&self.buf) {
                Ok(Some(len)) => return self.buf.len() >= len,
                Ok(None) => return false,
                Err(_) => self.buf.advance(code.len()),
            }
        }
        self.buf
            .advance(self.buf.len().saturating_sub(code.len() - 1));
        false
    }

    fn next_record(&self) -> MpegPsFormatResult<Option<(PsRecord, usize)>> {
        let Some(len) = PsRecord::peek_frame_len(&self.buf)? else {
            return Ok(None);
        };
        let Some(record) = self.buf.get(..len) else {
            return Ok(None);
        };
        // Borrow only this record. Cloning the entire remaining BytesMut
        // on each iteration makes a run of short records quadratic.
        Ok(Some((PsRecord::decode_exact(record)?, len)))
    }

    fn read_records(
        &mut self,
        framing: Framing,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        loop {
            let (record, len) = match self.next_record() {
                Ok(Some(record)) => record,
                Ok(None) => return Ok(()),
                Err(error) if framing == Framing::Packet => return Err(error.into()),
                Err(_) => {
                    // A byte stream may begin between records. Scan within
                    // the existing budget and retain a split start prefix.
                    let skip = self.buf[1..]
                        .windows(PES_START_CODE_PREFIX.len())
                        .position(|w| w == PES_START_CODE_PREFIX)
                        .map_or(self.buf.len() - (PES_START_CODE_PREFIX.len() - 1), |i| {
                            i + 1
                        });
                    if self.resynced_bytes == 0 {
                        self.records.invalidate_adts_programs();
                    }
                    self.resynced_bytes = self.resynced_bytes.saturating_add(skip);
                    if self.resynced_bytes > MAX_RESYNC_BYTES {
                        self.reset_partial();
                        return Err(MpegPsAdapterError::ResyncLimitExceeded {
                            limit: MAX_RESYNC_BYTES,
                        });
                    }
                    self.buf.advance(skip);
                    continue;
                }
            };
            self.buf.advance(len);
            self.resynced_bytes = 0;
            // GB/T 28181 packetizers also use a new pack to end the
            // previous AU. A general file pack is only a systems boundary.
            if matches!(record, PsRecord::PackHeader(_)) {
                self.records.finish_access_unit()?.append_to(out);
            } else {
                self.records.push_record(&record)?.append_to(out);
            }
        }
    }

    /// Flush the currently buffered video access unit at an explicit access-unit boundary
    /// (such as RTP marker bit `M=1` or timestamp transition).
    pub fn finish_access_unit(&mut self) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        if !self.buf.is_empty() {
            let buffered = self.buf.len();
            self.reset_partial();
            return Err(MpegPsAdapterError::TruncatedRecord { buffered });
        }
        let mut out = Vec::new();
        self.records.finish_access_unit()?.append_to(&mut out);
        Ok(out)
    }

    /// Flush any remaining buffered video access unit at stream EOF.
    pub fn flush_eof(&mut self) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        self.finish_access_unit()
    }
}

impl MpegPsRecordDemuxer {
    fn invalidate_adts_programs(&mut self) {
        for audio in self.audio.values_mut() {
            if let AudioParameters::Aac { stream, .. } = &mut audio.config {
                stream.invalidate_program();
            }
        }
    }

    /// Deliver one already decoded record. A single boundary may complete
    /// several interleaved video streams, in their first-PES order.
    pub fn push_record(&mut self, record: &PsRecord) -> MpegPsAdapterResult<PsRecordOutput> {
        let mut output = PsRecordOutput::default();
        match record {
            PsRecord::PackHeader(_) => {
                // A timed picture may continue into another sector without
                // repeated timestamps. Untimed streams still need a boundary.
                output.video = self.finish_matching(|unit| !unit.has_timing())?;
            }
            PsRecord::ProgramStreamMap(psm) if psm.current_next_indicator => {
                let mut next = HashMap::new();
                for entry in &psm.elementary_streams {
                    let sid = entry.elementary_stream_id;
                    if let Some(previous) = next.insert(sid, entry.stream_type)
                        && previous != entry.stream_type
                    {
                        return Err(MpegPsAdapterError::ConflictingStreamType { stream_id: sid });
                    }
                }
                // Omission from *both* maps leaves inferred streams intact.
                // Apply the exact same transition to the index and decoder.
                let invalidated = self
                    .stream_types
                    .keys()
                    .chain(next.keys())
                    .copied()
                    .filter(|sid| self.stream_types.get(sid) != next.get(sid))
                    .collect::<BTreeSet<_>>();
                // This valid map has been consumed. A damaged picture from the
                // outgoing generation must not keep its declarations alive.
                let finished = self.finish_matching(|unit| invalidated.contains(&unit.stream_id));
                for sid in &invalidated {
                    self.video.remove(sid);
                    self.audio.remove(sid);
                }
                self.stream_types = next;
                output.video = finished?;
                output.invalidated = invalidated;
            }
            PsRecord::ProgramStreamMap(_) | PsRecord::SystemHeader(_) => {}
            PsRecord::ProgramEnd => {
                // A failed final access unit cannot leak the old clock, map
                // or parameter sets into the next program.
                return std::mem::take(self).finish_access_unit();
            }
            PsRecord::Pes(pes) => {
                let sid = pes.stream_id;
                if (stream_id::VIDEO_MIN..=stream_id::VIDEO_MAX).contains(&sid) {
                    output.video = self.push_video_pes(pes)?;
                } else if (stream_id::AUDIO_MIN..=stream_id::AUDIO_MAX).contains(&sid) {
                    self.handle_audio_pes(sid, pes.pts, pes.dts, &pes.payload, &mut output)?;
                }
            }
        }
        Ok(output)
    }

    fn push_video_pes(&mut self, pes: &PsPesPacket) -> MpegPsAdapterResult<Vec<PsVideoAccessUnit>> {
        // At most one AU per video stream ID (16 in ISO/IEC 13818-1).
        // Bound their aggregate size, including streams awaiting continuation.
        let sid = pes.stream_id;
        let previous = self.pending_video.iter().find(|v| v.stream_id == sid);
        let ends = previous.is_some_and(|v| v.ends_before(pes));
        let len = self
            .pending_video
            .iter()
            .filter(|v| !ends || v.stream_id != sid)
            .fold(pes.payload.len(), |n, v| n.saturating_add(v.data.len()));
        if len > MAX_DEMUX_BUFFER_BYTES {
            return Err(MpegPsAdapterError::BufferLimitExceeded {
                len,
                limit: MAX_DEMUX_BUFFER_BYTES,
            });
        }
        // Validate a new timestamp before consuming the previous picture.
        // The shared clock advances only when the new payload is accepted.
        let mut clock = self.clock;
        let timing = if !pes.payload.is_empty()
            && (pes.pts.is_some() || pes.dts.is_some())
            && (ends || previous.is_none_or(|unit| !unit.has_timing()))
        {
            Some(clock.unwrap_pair_ns(pes.pts, pes.dts)?)
        } else {
            None
        };
        let completed = if ends {
            self.finish_matching(|unit| unit.stream_id == sid)?
        } else {
            Vec::new()
        };
        if pes.payload.is_empty() {
            return Ok(completed);
        }
        let pending = match self.pending_video.iter_mut().find(|v| v.stream_id == sid) {
            Some(unit) => unit,
            None => self.pending_video.push_mut(PendingVideoAu {
                stream_id: sid,
                pts: None,
                dts: None,
                pts_ns: 0,
                dts_ns: 0,
                data: Vec::new(),
            }),
        };
        if let Some(timing) = timing {
            self.clock = clock;
            (pending.pts_ns, pending.dts_ns) = timing;
            pending.pts = pes.pts;
            pending.dts = pes.dts;
        }
        pending.data.extend_from_slice(&pes.payload);
        Ok(completed)
    }

    fn video_kind(&self, pending: &PendingVideoAu) -> PsVideoKind {
        let sid = pending.stream_id;
        if let Some(&stream_type) = self.stream_types.get(&sid) {
            return PsVideoKind::declared(stream_type);
        }
        let data = &pending.data;
        match (
            AnnexBCodec::Avc.has_sequence_header(data),
            AnnexBCodec::Hevc.has_sequence_header(data),
        ) {
            (true, false) => PsVideoKind::Supported(AnnexBCodec::Avc),
            (false, true) => PsVideoKind::Supported(AnnexBCodec::Hevc),
            (true, true) => PsVideoKind::Unidentified,
            (false, false) => self
                .video
                .get(&sid)
                .map(VideoParameters::codec)
                .filter(|codec| codec.accepts_continuation(data))
                .map_or(PsVideoKind::Unidentified, PsVideoKind::Supported),
        }
    }

    fn handle_audio_pes(
        &mut self,
        sid: u8,
        pts: Option<Timestamp33>,
        dts: Option<Timestamp33>,
        payload: &Bytes,
        output: &mut PsRecordOutput,
    ) -> MpegPsAdapterResult<()> {
        if payload.is_empty() {
            return Ok(());
        }
        let kind = match self.stream_types.get(&sid).copied() {
            Some(stream_type::AAC_ADTS) => AudioStreamKind::AacAdts,
            Some(stream_type::G711A) => AudioStreamKind::G711A,
            Some(stream_type::G711U) => AudioStreamKind::G711U,
            None if AdtsHeader::has_syncword(payload) => AudioStreamKind::AacAdts,
            None => {
                // A mapless stream is inferred from its payload. A different
                // payload breaks that evidence, including its clock and PCE.
                if self.audio.remove(&sid).is_some() {
                    output.invalidated.insert(sid);
                }
                return Ok(());
            }
            Some(_) => return Ok(()),
        };
        let out = &mut output.audio;
        // The caller stages this PES's frames in PsRecordOutput. Keep the
        // corresponding configuration and clock private until all blocks pass.
        let mut audio = self.audio.get(&sid).cloned().unwrap_or_default();
        let mut clock = self.clock;
        if pts.is_some() || dts.is_some() {
            (audio.anchor_ns, _) = clock.unwrap_pair_ns(pts, dts)?;
            if let AudioParameters::Aac { ticks, .. } = &mut audio.config {
                *ticks = 0;
            }
        }
        let base_ts_ns = audio.anchor_ns;
        match kind {
            AudioStreamKind::AacAdts => audio.emit_aac_adts(payload, base_ts_ns, out)?,
            AudioStreamKind::G711A | AudioStreamKind::G711U => {
                let (codec_id, config) = if kind == AudioStreamKind::G711A {
                    (AudioCodecCommon::G711ALawLogarithmicPCM, G711Config::pcma())
                } else {
                    (
                        AudioCodecCommon::G711MULawLogarithmicPCM,
                        G711Config::pcmu(),
                    )
                };
                if !matches!(audio.config, AudioParameters::G711(previous) if previous == config) {
                    out.push(MediaFrame::audio_config(
                        base_ts_ns,
                        AudioConfig::G711(config),
                    )?);
                    audio.config = AudioParameters::G711(config);
                }
                let frame_info = AudioFrameInfo::new(
                    codec_id,
                    FrameType::CodedFrames,
                    SampleRate::Hz8000,
                    SampleFormat::S16,
                    ChannelLayout::Mono,
                    base_ts_ns,
                );
                out.push(MediaFrame::Audio {
                    frame_info,
                    payload: payload.clone(),
                });
            }
        }
        self.audio.insert(sid, audio);
        self.clock = clock;
        Ok(())
    }

    /// Resolve codecs only after reassembly, including at EOF or an RTP marker.
    pub fn finish_access_unit(&mut self) -> MpegPsAdapterResult<PsRecordOutput> {
        Ok(PsRecordOutput {
            video: self.finish_matching(|_| true)?,
            ..Default::default()
        })
    }

    fn finish_matching(
        &mut self,
        selected: impl Fn(&PendingVideoAu) -> bool,
    ) -> MpegPsAdapterResult<Vec<PsVideoAccessUnit>> {
        let mut completed = Vec::new();
        let mut updates = Vec::new();
        let pending: Vec<_> = self.pending_video.extract_if(.., |v| selected(v)).collect();
        for unit in pending {
            let stream_id = unit.stream_id;
            let kind = self.video_kind(&unit);
            let mut frames = Vec::new();
            let previous = self.video.get(&stream_id);
            let updated = match kind {
                PsVideoKind::Supported(AnnexBCodec::Avc) => {
                    let mut params = match previous {
                        Some(VideoParameters::Avc(state)) => state.clone(),
                        _ => AvcParameters::default(),
                    };
                    params.emit(&unit, &mut frames)?;
                    Some(VideoParameters::Avc(params))
                }
                PsVideoKind::Supported(AnnexBCodec::Hevc) => {
                    let mut params = match previous {
                        Some(VideoParameters::Hevc(state)) => state.clone(),
                        _ => HevcParameters::default(),
                    };
                    params.emit(&unit, &mut frames)?;
                    Some(VideoParameters::Hevc(params))
                }
                PsVideoKind::Unsupported { .. } | PsVideoKind::Unidentified => None,
            };
            completed.push(PsVideoAccessUnit {
                stream_id,
                kind,
                frames,
            });
            updates.push((stream_id, updated));
        }
        // Never commit a configuration whose output was lost to an error
        // in a later stream at the same boundary.
        for (sid, params) in updates {
            if let Some(params) = params {
                self.video.insert(sid, params);
            } else {
                self.video.remove(&sid);
            }
        }
        Ok(completed)
    }
}

impl AudioState {
    fn emit_aac_adts(
        &mut self,
        payload: &Bytes,
        base_ts_ns: u64,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let mut offset = 0usize;
        let (mut stream, mut ticks) = match std::mem::take(&mut self.config) {
            AudioParameters::Aac { stream, ticks } => (stream, ticks),
            _ => (AdtsStream::default(), 0),
        };
        while offset + AdtsHeader::LEN <= payload.len() {
            let slice = &payload[offset..];
            if !AdtsHeader::has_syncword(slice) {
                return Err(MpegPsAdapterError::CorruptAdts {
                    offset,
                    reason: "missing ADTS syncword",
                });
            }
            let hdr = AdtsHeader::parse(slice).ctx(MpegPsAdapterError::DecodeAdts, |e| {
                frame!("mpegps.demux.adts.header", offset).with_reason(e.diagnostic())
            })?;
            let frame_len = hdr.aac_frame_length;
            let hdr_len = hdr.payload_offset();
            if frame_len <= hdr_len || frame_len > slice.len() {
                return Err(MpegPsAdapterError::CorruptAdts {
                    offset,
                    reason: "ADTS frame length out of bounds",
                });
            }
            let bytes = &slice[..frame_len];
            let frame = AdtsFrame::parse(bytes).ctx(MpegPsAdapterError::DecodeAdts, |e| {
                frame!("mpegps.demux.adts", offset, frame_len).with_reason(e.diagnostic())
            })?;
            stream
                .observe(&frame, bytes)
                .ctx(MpegPsAdapterError::DecodeAdts, |e| {
                    frame!("mpegps.demux.adts.config", offset, frame_len)
                        .with_reason(e.diagnostic())
                })?;
            let elapsed_ns = u128::from(ticks) * 1_000_000_000 / u128::from(COMMON_AUDIO_TIMESCALE);
            let ts_ns = u64::try_from(u128::from(base_ts_ns) + elapsed_ns)
                .map_err(|_| MpegPsAdapterError::TimestampOutOfRange)?;
            ticks = ticks
                .checked_add(adts_frame_ticks(hdr))
                .ok_or(MpegPsAdapterError::TimestampOutOfRange)?;
            let start = offset + hdr_len;
            offset += frame_len;
            let Some(block) = stream.take_block_format() else {
                continue;
            };
            if let Some(config) = block.change {
                out.push(MediaFrame::audio_config(ts_ns, config)?);
            }
            let frame_info = AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                block.format.sample_rate,
                block.format.sample_format,
                block.format.channels,
                ts_ns,
            );
            out.push(MediaFrame::Audio {
                frame_info,
                payload: payload.slice(start..offset),
            });
        }
        if offset != payload.len() {
            return Err(MpegPsAdapterError::CorruptAdts {
                offset,
                reason: "truncated trailing ADTS header",
            });
        }
        self.config = AudioParameters::Aac { stream, ticks };
        Ok(())
    }
}

/// Both avcC and hvcC encode each parameter set length as an unsigned 16-bit
/// number. Bound retained per-stream state even before its companion sets arrive.
fn parameter_bytes(raw: &[u8]) -> MpegPsAdapterResult<Bytes> {
    let limit = usize::from(u16::MAX);
    if raw.len() > limit {
        return Err(MpegPsAdapterError::BufferLimitExceeded {
            len: raw.len(),
            limit,
        });
    }
    Ok(Bytes::copy_from_slice(raw))
}

impl AvcParameters {
    fn emit(
        &mut self,
        pending: &PendingVideoAu,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let ranges = find_annexb_nalu_ranges(&pending.data);
        let mut nal_units = Vec::new();
        let mut is_keyframe = false;
        let mut has_picture = false;
        let mut cfg_updated = false;
        for (_, nalu_range) in ranges {
            let raw = &pending.data[nalu_range];
            let nalu = NalUnit::decode_exact(Bytes::copy_from_slice(raw))?;
            has_picture |= nalu.header.nal_unit_type.is_vcl();
            match nalu.header.nal_unit_type {
                NALUType::SPS => {
                    if self.sps.as_deref() != Some(raw) {
                        self.sps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                NALUType::PPS => {
                    if self.pps.as_deref() != Some(raw) {
                        self.pps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                NALUType::IDRSlice => {
                    is_keyframe = true;
                    nal_units.push(nalu);
                }
                NALUType::AccessUnitDelimiter => {}
                _ => nal_units.push(nalu),
            }
        }
        if let (Some(sps_raw), Some(pps_raw)) = (&self.sps, &self.pps)
            && cfg_updated
        {
            let sps_nalu = NalUnit::decode_exact(sps_raw.clone())?;
            let pps_nalu = NalUnit::decode_exact(pps_raw.clone())?;
            let sps = Sps::try_from(&sps_nalu)?;
            let chroma = sps
                .profile_idc_related
                .as_ref()
                .map_or(ChromaFormatIdc::Chroma420, |r| r.chroma_format_idc);
            let pps = Pps::try_from((chroma, &pps_nalu))?;
            let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps))?;
            out.push(MediaFrame::VideoConfig {
                timestamp_nano: pending.dts_ns,
                config: Box::new(VideoConfig::H264(Box::new(H264VideoConfig {
                    sps: Some(sps),
                    pps: Some(pps),
                    sps_ext: None,
                    avc_decoder_configuration_record: Some(avcc),
                }))),
                layer_id: None,
            });
        }
        if has_picture {
            let frame_type = if is_keyframe {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            };
            let ts = MediaFrameTimestamp::new(pending.pts_ns, pending.dts_ns);
            out.push(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(VideoCodecCommon::AVC, frame_type, ts),
                payload: VideoFrameUnit::H264 { nal_units },
            });
        }
        Ok(())
    }
}

impl HevcParameters {
    fn emit(
        &mut self,
        pending: &PendingVideoAu,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let ranges = find_annexb_nalu_ranges(&pending.data);
        let mut nal_units = Vec::new();
        let mut is_keyframe = false;
        let mut has_picture = false;
        let mut cfg_updated = false;
        for (_, nalu_range) in ranges {
            let raw = &pending.data[nalu_range];
            let hdr = HevcNaluHeader::from_prefix(raw)?;
            let nalu = HevcNalUnit::new(hdr, Bytes::copy_from_slice(&raw[HevcNaluHeader::LEN..]));
            has_picture |= hdr.nal_unit_type.is_vcl();
            match hdr.nal_unit_type {
                HevcNaluType::VpsNut => {
                    if self.vps.as_deref() != Some(raw) {
                        self.vps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                HevcNaluType::SpsNut => {
                    if self.sps.as_deref() != Some(raw) {
                        self.sps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                HevcNaluType::PpsNut => {
                    if self.pps.as_deref() != Some(raw) {
                        self.pps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                HevcNaluType::IdrWRadl | HevcNaluType::IdrNLp | HevcNaluType::CraNut => {
                    is_keyframe = true;
                    nal_units.push(nalu);
                }
                HevcNaluType::AudNut => {}
                _ => nal_units.push(nalu),
            }
        }
        if let (Some(vps_raw), Some(sps_raw), Some(pps_raw)) = (&self.vps, &self.sps, &self.pps)
            && cfg_updated
        {
            let vps_n = HevcNalUnit::decode_exact(vps_raw.clone())?;
            let sps_n = HevcNalUnit::decode_exact(sps_raw.clone())?;
            let pps_n = HevcNalUnit::decode_exact(pps_raw.clone())?;
            let vps = HevcVps::from_nalu(&vps_n)?;
            let sps = HevcSps::from_nalu(&sps_n)?;
            let pps = HevcPps::from_nalu(&pps_n)?;
            let hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vec![vps_raw.clone()],
                vec![sps_raw.clone()],
                vec![pps_raw.clone()],
                &sps,
            )?;
            out.push(MediaFrame::VideoConfig {
                timestamp_nano: pending.dts_ns,
                config: Box::new(VideoConfig::Hevc(Box::new(HevcVideoConfig {
                    vps: Some(vps),
                    sps: Some(sps),
                    pps: Some(pps),
                    hvcc: Some(hvcc),
                }))),
                layer_id: None,
            });
        }
        if has_picture {
            let frame_type = if is_keyframe {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            };
            let ts = MediaFrameTimestamp::new(pending.pts_ns, pending.dts_ns);
            out.push(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(VideoCodecCommon::HEVC, frame_type, ts),
                payload: VideoFrameUnit::Hevc { nal_units },
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpegps_formats::ProgramStreamMap;
    use wire_codec::WireEncode;

    const VIDEO: u8 = stream_id::VIDEO_MIN;
    const AVC: &[u8] = &[
        0, 0, 1, 9, 0x10, 0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1,
        0, 0, 3, 0, 0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 1, 0x65,
        0x88, 0x84, 0x3a,
    ];
    const AVC_DELTA: &[u8] = &[0, 0, 1, 0x41, 0x9a, 0x20, 0x26, 0x9c];

    fn collect(demux: &mut MpegPsDemuxer, data: &[u8]) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        let mut frames = Vec::new();
        demux.push(data, &mut frames)?;
        Ok(frames)
    }

    fn pes(stream_id: u8, data: &[u8]) -> Vec<u8> {
        PsPesPacket {
            stream_id,
            header_flags: Default::default(),
            extra_header_bytes: Bytes::new(),
            pts: None,
            dts: None,
            payload: Bytes::copy_from_slice(data),
        }
        .encode_to_vec()
        .unwrap()
    }

    fn hevc() -> Vec<u8> {
        let dim = std::num::NonZeroU32::new(64).unwrap();
        let mut data = vec![0, 0, 1, 0x46, 1, 0x10];
        for param in [
            HevcVps::default().to_nalu(),
            HevcSps::minimal_main(dim, dim, Default::default()).to_nalu(),
            HevcPps::default().to_nalu(),
        ] {
            data.extend_from_slice(&PES_START_CODE_PREFIX);
            data.extend_from_slice(&param.encode_to_vec().unwrap());
        }
        data.extend_from_slice(&[0, 0, 1, 0x26, 1, 0xac, 0x72]);
        data
    }

    #[test]
    fn mapless_codec_evidence_survives_every_pes_split_and_is_per_stream() {
        let hevc = hevc();
        for (sample, delta, codec) in [
            (AVC, AVC_DELTA, VideoCodecCommon::AVC),
            (
                hevc.as_slice(),
                &[0, 0, 1, 2, 1, 0x61],
                VideoCodecCommon::HEVC,
            ),
        ] {
            for split in 1..sample.len() {
                let mut demux = MpegPsDemuxer::new();
                let wire = [pes(VIDEO, &sample[..split]), pes(VIDEO, &sample[split..])].concat();
                for chunk in wire.chunks(7) {
                    assert!(collect(&mut demux, chunk).unwrap().is_empty());
                }
                let frames = demux.finish_access_unit().unwrap();
                assert!(
                    matches!(frames.as_slice(), [MediaFrame::VideoConfig { .. }, MediaFrame::Video { frame_info, .. }] if frame_info.codec_id == codec)
                );
                assert!(
                    collect(&mut demux, &pes(VIDEO + 1, delta))
                        .unwrap()
                        .is_empty()
                );
                assert!(collect(&mut demux, &pes(VIDEO, delta)).unwrap().is_empty());
                let frames = demux.flush_eof().unwrap();
                assert!(
                    matches!(frames.as_slice(), [MediaFrame::Video { frame_info, .. }] if frame_info.codec_id == codec)
                );
                assert!(demux.flush_eof().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn only_current_maps_apply_and_replacement_cannot_resurrect_old_video() {
        let mut demux = MpegPsDemuxer::new();
        let mut psm =
            ProgramStreamMap::with_streams(1, vec![(stream_type::MPEG2_VIDEO, VIDEO)]).unwrap();
        psm.current_next_indicator = false;
        assert!(
            collect(&mut demux, &psm.encode_to_vec().unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(collect(&mut demux, &pes(VIDEO, AVC)).unwrap().is_empty());
        psm.current_next_indicator = true;
        let previous = collect(&mut demux, &psm.encode_to_vec().unwrap()).unwrap();
        assert_eq!(previous.len(), 2);
        // Even a valid AVC SPS cannot override an explicit MPEG-2 declaration.
        assert!(collect(&mut demux, &pes(VIDEO, AVC)).unwrap().is_empty());
        assert!(demux.finish_access_unit().unwrap().is_empty());
        let empty = ProgramStreamMap::with_streams(2, vec![]).unwrap();
        assert!(
            collect(&mut demux, &empty.encode_to_vec().unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(
            collect(&mut demux, &pes(VIDEO, AVC_DELTA))
                .unwrap()
                .is_empty()
        );
        assert!(demux.finish_access_unit().unwrap().is_empty());
        assert!(
            collect(&mut demux, &pes(VIDEO, &hevc()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
    }

    #[test]
    fn unknown_start_codes_and_conflicting_headers_do_not_publish_video() {
        for sample in [
            &[0, 0, 1, 0xb3, 0x14, 0, 0xc0, 0x23, 0, 0, 1, 1, 0x12][..],
            &[0, 0, 1, 0x42, 1],
            &[AVC, &hevc()].concat(),
        ] {
            let mut demux = MpegPsDemuxer::new();
            assert!(collect(&mut demux, &pes(VIDEO, sample)).unwrap().is_empty());
            assert!(demux.flush_eof().unwrap().is_empty());
        }
    }

    #[test]
    fn valid_map_supersedes_a_damaged_picture_even_when_the_flush_fails() {
        for next in [vec![], vec![(stream_type::HEVC, VIDEO)]] {
            let mut demux = MpegPsDemuxer::new();
            let old = ProgramStreamMap::with_streams(0, vec![(stream_type::H264, VIDEO)]).unwrap();
            collect(&mut demux, &old.encode_to_vec().unwrap()).unwrap();
            collect(&mut demux, &pes(VIDEO, AVC)).unwrap();
            assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
            collect(&mut demux, &pes(VIDEO, &[0, 0, 1, 0xe5, 0x80])).unwrap();
            let removed = next.is_empty();
            let replacement = ProgramStreamMap::with_streams(1, next).unwrap();
            assert!(matches!(
                collect(&mut demux, &replacement.encode_to_vec().unwrap()),
                Err(MpegPsAdapterError::H264(_))
            ));
            if removed {
                collect(&mut demux, &pes(VIDEO, AVC_DELTA)).unwrap();
                assert!(demux.finish_access_unit().unwrap().is_empty());
            }
            collect(&mut demux, &pes(VIDEO, &hevc())).unwrap();
            assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
        }
    }

    #[test]
    fn rejected_picture_timestamp_does_not_consume_a_pending_picture_or_advance_the_clock() {
        let mut demux = MpegPsRecordDemuxer::default();
        // Advance in unambiguous quarter-wrap steps until the next timestamp
        // would exceed the nanosecond range, without injecting a private clock.
        const STEP: u64 = 1 << 31;
        let last = u64::MAX / 100_000 * 9 / STEP;
        for i in 0..=last {
            demux
                .clock
                .unwrap_to_ns(Timestamp33::new_masked(i * STEP))
                .unwrap();
        }
        let clock = demux.clock;
        let mut packet = PsPesPacket {
            stream_id: VIDEO,
            header_flags: Default::default(),
            extra_header_bytes: Bytes::new(),
            pts: Some(Timestamp33::new_masked(last * STEP)),
            dts: None,
            payload: Bytes::from_static(AVC),
        };
        demux.push_video_pes(&packet).unwrap();
        packet.pts = Some(Timestamp33::new_masked((last + 1) * STEP));
        for sid in [VIDEO, VIDEO + 1] {
            packet.stream_id = sid;
            assert!(matches!(
                demux.push_video_pes(&packet),
                Err(MpegPsAdapterError::TimestampOutOfRange)
            ));
            assert_eq!(demux.clock, clock);
        }
        let units = demux.finish_access_unit().unwrap().video;
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].frames.len(), 2);
    }

    #[test]
    fn conflicting_map_does_not_commit_or_consume_the_pending_au() {
        let mut demux = MpegPsDemuxer::new();
        assert!(collect(&mut demux, &pes(VIDEO, AVC)).unwrap().is_empty());
        let map = ProgramStreamMap::with_streams(
            0,
            vec![
                (stream_type::H264, VIDEO),
                (stream_type::MPEG2_VIDEO, VIDEO),
            ],
        )
        .unwrap();
        assert!(matches!(
            collect(&mut demux, &map.encode_to_vec().unwrap()),
            Err(MpegPsAdapterError::ConflictingStreamType { stream_id: VIDEO })
        ));
        assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
    }

    #[test]
    fn a_delimiter_only_pes_keeps_the_established_configuration() {
        for (sample, aud, delta) in [
            (AVC, &[0, 0, 1, 9, 0xf0][..], AVC_DELTA),
            (&hevc(), &[0, 0, 1, 0x46, 1, 0x10], &[0, 0, 1, 2, 1, 0x61]),
        ] {
            let mut demux = MpegPsDemuxer::new();
            for (data, count) in [(sample, 2), (aud, 0), (delta, 1)] {
                assert!(collect(&mut demux, &pes(VIDEO, data)).unwrap().is_empty());
                assert_eq!(demux.finish_access_unit().unwrap().len(), count);
            }
        }
    }

    #[test]
    fn missing_payload_and_non_picture_units_keep_the_established_codec() {
        for (sample, delta, headers) in [
            (AVC, AVC_DELTA, &[6, 10, 11, 12][..]),
            (
                hevc().as_slice(),
                &[0, 0, 1, 2, 1, 0x61],
                &[72, 74, 76, 78, 80],
            ),
        ] {
            let mut demux = MpegPsDemuxer::new();
            collect(&mut demux, &pes(VIDEO, sample)).unwrap();
            assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
            collect(&mut demux, &pes(VIDEO, &[])).unwrap();
            assert!(demux.finish_access_unit().unwrap().is_empty());
            for &header in headers {
                let unit = [0, 0, 1, header, 1, 0x80];
                collect(&mut demux, &pes(VIDEO, &unit)).unwrap();
                assert!(demux.finish_access_unit().unwrap().is_empty());
                collect(&mut demux, &pes(VIDEO, delta)).unwrap();
                assert_eq!(demux.finish_access_unit().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn video_streams_reassemble_interleaved_fragments_in_first_packet_order() {
        let mut demux = MpegPsDemuxer::new();
        let hevc = hevc();
        let wire = [
            pes(VIDEO + 1, &AVC[..8]),
            pes(VIDEO, &hevc[..10]),
            pes(VIDEO + 1, &AVC[8..]),
            pes(VIDEO, &hevc[10..]),
        ]
        .concat();
        assert!(collect(&mut demux, &wire).unwrap().is_empty());
        let frames = demux.flush_eof().unwrap();
        assert_eq!(frames.len(), 4);
        for (pair, codec) in frames
            .as_chunks::<2>()
            .0
            .iter()
            .zip([VideoCodecCommon::AVC, VideoCodecCommon::HEVC])
        {
            assert!(
                matches!(pair, [MediaFrame::VideoConfig { .. }, MediaFrame::Video { frame_info, .. }] if frame_info.codec_id == codec)
            );
        }
    }

    #[test]
    fn interleaved_streams_share_one_assembly_limit_and_partial_reset() {
        let mut demux = MpegPsDemuxer::new();
        let fragment = vec![0x80; MAX_DEMUX_BUFFER_BYTES / 128];
        for _ in 0..64 {
            for sid in [VIDEO, VIDEO + 1] {
                assert!(
                    collect(&mut demux, &pes(sid, &fragment))
                        .unwrap()
                        .is_empty()
                );
            }
        }
        assert!(matches!(
            collect(&mut demux, &pes(VIDEO + 2, &[1])),
            Err(MpegPsAdapterError::BufferLimitExceeded { len, limit: MAX_DEMUX_BUFFER_BYTES })
            if len == MAX_DEMUX_BUFFER_BYTES + 1
        ));
        demux.reset_partial();
        collect(&mut demux, &pes(VIDEO, AVC)).unwrap();
        assert_eq!(demux.flush_eof().unwrap().len(), 2);
    }

    #[test]
    fn even_a_failed_program_end_clears_declarations_and_previous_configuration() {
        let mut demux = MpegPsDemuxer::new();
        let map = ProgramStreamMap::with_streams(0, vec![(stream_type::H264, VIDEO)]).unwrap();
        collect(&mut demux, &map.encode_to_vec().unwrap()).unwrap();
        collect(&mut demux, &pes(VIDEO, AVC)).unwrap();
        assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
        collect(&mut demux, &pes(VIDEO, &[0, 0, 1, 0xe5, 1])).unwrap();
        assert!(matches!(
            collect(&mut demux, &[0, 0, 1, stream_id::PROGRAM_END]),
            Err(MpegPsAdapterError::H264(_))
        ));
        collect(&mut demux, &pes(VIDEO, AVC_DELTA)).unwrap();
        assert!(demux.flush_eof().unwrap().is_empty());
    }

    const ADTS: &[u8] = &[0xff, 0xf1, 0x4c, 0x80, 0x01, 0x1f, 0xfc, 0x21];
    const EMPTY_ADTS: &[u8] = &[0xff, 0xf1, 0x4c, 0x80, 0x00, 0xff, 0xfc];

    const PROGRAM: &[u8] = &[
        0xff, 0xf1, 0x8c, 0, 2, 0x5f, 0xfc, 0xa1, 0x18, 0x80, 0, 0, 0, 0, 1, 0x68, 0x20, 7,
    ];
    const CONTINUATION: &[u8] = &[0xff, 0xf1, 0x8c, 0, 1, 0x7f, 0xfc, 1, 0x68, 0x20, 7];

    #[test]
    fn adts_must_be_identified_again_after_unrecognized_mapless_audio() {
        let sid = stream_id::AUDIO_MIN;
        let mut demux = MpegPsDemuxer::new();
        assert_eq!(collect(&mut demux, &pes(sid, PROGRAM)).unwrap().len(), 2);
        let foreign = pes(sid, &[0, 1, 2, 3]);
        assert!(collect(&mut demux, &foreign).unwrap().is_empty());
        assert!(
            collect(&mut demux, &pes(sid, CONTINUATION))
                .unwrap()
                .is_empty()
        );
        let resumed = collect(&mut demux, &pes(sid, PROGRAM)).unwrap();
        assert!(matches!(
            resumed.as_slice(),
            [
                MediaFrame::AudioConfig {
                    timestamp_nano: 21_333_333,
                    ..
                },
                MediaFrame::Audio { .. }
            ]
        ));
    }

    #[test]
    fn adts_protected_first_program_cannot_read_a_crc_and_replace_the_active_program() {
        let sid = stream_id::AUDIO_MIN;
        let mut demux = MpegPsDemuxer::new();
        assert_eq!(collect(&mut demux, &pes(sid, PROGRAM)).unwrap().len(), 2);
        let broken = [
            0xff, 0xf0, 0x8c, 0, 3, 0x1f, 0xfd, 0, 3, 0, 0, 0xa1, 0x18, 0x80, 0, 0, 0, 0, 1, 0x68,
            0x20, 7, 0, 0,
        ];
        assert!(matches!(
            collect(&mut demux, &pes(sid, &broken)),
            Err(MpegPsAdapterError::DecodeAdts(_))
        ));
        let resumed = collect(&mut demux, &pes(sid, CONTINUATION)).unwrap();
        assert!(
            matches!(resumed.as_slice(), [MediaFrame::Audio {frame_info, ..}]
            if frame_info.timestamp_nano == 21_333_333 && frame_info.format.channels == ChannelLayout::Mono)
        );
    }

    #[test]
    fn adts_keeps_format_and_clock_across_packets_with_no_new_pts() {
        let sid = stream_id::AUDIO_MIN;
        let mut demux = MpegPsDemuxer::new();
        let first = pes(sid, &[CONTINUATION, PROGRAM].concat());
        let initial = collect(&mut demux, &first).unwrap();
        assert!(matches!(initial.as_slice(), [
            MediaFrame::AudioConfig {timestamp_nano: 21_333_333, ..},
            MediaFrame::Audio {frame_info, ..}
        ] if frame_info.timestamp_nano == 21_333_333 && frame_info.format.channels == ChannelLayout::Mono));

        let stereo = &[0xff, 0xf1, 0x50, 0x80, 1, 0x1f, 0xfc, 0x21][..];
        let mut invalid = PROGRAM.to_vec();
        invalid[2] = 0x90;
        let bad = pes(sid, &[stereo, &invalid].concat());
        let mut after_error = Vec::new();
        let err = demux.push(&bad, &mut after_error).unwrap_err();
        assert!(matches!(err, MpegPsAdapterError::DecodeAdts(_)));
        assert!(std::error::Error::source(&err).is_some());
        assert!(after_error.is_empty());
        let next = pes(sid, &[CONTINUATION, stereo, stereo].concat());
        let frames = collect(&mut demux, &next).unwrap();
        assert!(matches!(frames.as_slice(), [
            MediaFrame::Audio {frame_info: mono, ..},
            MediaFrame::AudioConfig {timestamp_nano: 64_000_000, ..},
            MediaFrame::Audio {frame_info: first, ..},
            MediaFrame::Audio {frame_info: second, ..}
        ] if mono.timestamp_nano == 42_666_666 && mono.format.channels == ChannelLayout::Mono
            && first.timestamp_nano == 64_000_000 && first.format.channels == ChannelLayout::Stereo
            && second.timestamp_nano == 87_219_954 && second.format.sample_rate.as_hz() == 44_100));
    }

    #[test]
    fn adts_cannot_reuse_a_program_after_packet_loss_or_resync() {
        let sid = stream_id::AUDIO_MIN;
        for loss in [true, false] {
            let mut demux = MpegPsDemuxer::new();
            let first = collect(&mut demux, &pes(sid, PROGRAM)).unwrap();
            assert_eq!(first.len(), 2);
            let mut next = Vec::new();
            if loss {
                demux.reset_partial();
            } else {
                next.extend_from_slice(&[0x33, 0x55, 0x11, 0x22]);
            }
            next.extend_from_slice(&pes(sid, &[CONTINUATION, PROGRAM].concat()));
            let frames = collect(&mut demux, &next).unwrap();
            assert!(matches!(
                frames.as_slice(),
                [
                    MediaFrame::AudioConfig {
                        timestamp_nano: 42_666_666,
                        ..
                    },
                    MediaFrame::Audio { .. }
                ]
            ));
        }
    }

    #[test]
    fn malformed_second_adts_block_cannot_consume_the_config_or_clock() {
        let mut demux = MpegPsRecordDemuxer::default();
        let audio = |payload: Bytes, pts| {
            PsRecord::Pes(PsPesPacket {
                stream_id: stream_id::AUDIO_MIN,
                header_flags: Default::default(),
                extra_header_bytes: Bytes::new(),
                pts: Some(Timestamp33::new_masked(pts)),
                dts: None,
                payload,
            })
        };
        let broken = audio([ADTS, EMPTY_ADTS].concat().into(), 0);
        assert!(matches!(demux.push_record(&broken),
            Err(MpegPsAdapterError::CorruptAdts {offset, ..}) if offset == ADTS.len()));
        let valid = audio(Bytes::from_static(ADTS), 90_000);
        let frames = demux.push_record(&valid).unwrap().audio;
        assert!(matches!(frames.as_slice(), [
            MediaFrame::AudioConfig {..}, MediaFrame::Audio {frame_info, ..}
        ] if frame_info.timestamp_nano == 0));
        assert!(matches!(
            demux.push_record(&valid).unwrap().audio.as_slice(),
            [MediaFrame::Audio { .. }]
        ));
    }

    #[test]
    fn an_error_preserves_the_complete_pes_prefix_at_every_input_split() {
        let valid = pes(stream_id::AUDIO_MIN, ADTS);
        let invalid = pes(stream_id::AUDIO_MIN, EMPTY_ADTS);
        let chunk = [valid.as_slice(), &invalid].concat();
        for split in 0..chunk.len() {
            let mut demux = MpegPsDemuxer::new();
            let mut out = Vec::new();
            demux.push(&chunk[..split], &mut out).unwrap();
            assert!(matches!(
                demux.push(&chunk[split..], &mut out),
                Err(MpegPsAdapterError::CorruptAdts { offset: 0, .. })
            ));
            assert!(matches!(out.as_slice(), [
                MediaFrame::AudioConfig { .. }, MediaFrame::Audio { payload, .. }
            ] if payload.as_ref() == [0x21]));
            demux.push(&valid, &mut out).unwrap();
            assert!(matches!(out[2..], [MediaFrame::Audio { .. }]));
        }
    }

    #[test]
    fn adts_with_header_only_is_not_an_audio_sample() {
        let mut demux = MpegPsDemuxer::new();
        assert!(matches!(
            collect(&mut demux, &pes(stream_id::AUDIO_MIN, EMPTY_ADTS)),
            Err(MpegPsAdapterError::CorruptAdts { offset: 0, .. })
        ));
    }

    #[test]
    fn contradictory_input_invalidates_the_mapless_codec_until_a_new_sps() {
        let mut demux = MpegPsDemuxer::new();
        for (data, count) in [(AVC, 2), (&[0, 0, 1, 0xb3, 1], 0), (AVC_DELTA, 0), (AVC, 2)] {
            assert!(collect(&mut demux, &pes(VIDEO, data)).unwrap().is_empty());
            assert_eq!(demux.finish_access_unit().unwrap().len(), count);
        }
    }

    #[test]
    fn malformed_declared_nal_headers_are_not_silently_dropped() {
        for (kind, data) in [
            (stream_type::H264, &[0, 0, 1, 0xe5, 0x80][..]),
            (stream_type::HEVC, &[0, 0, 1, 0x26]),
        ] {
            let mut demux = MpegPsDemuxer::new();
            let psm = ProgramStreamMap::with_streams(1, vec![(kind, VIDEO)]).unwrap();
            collect(&mut demux, &psm.encode_to_vec().unwrap()).unwrap();
            collect(&mut demux, &pes(VIDEO, data)).unwrap();
            let error = demux.flush_eof().unwrap_err();
            assert!(matches!(
                (kind, error),
                (stream_type::H264, MpegPsAdapterError::H264(_))
                    | (stream_type::HEVC, MpegPsAdapterError::Hevc(_))
            ));
        }
    }

    #[test]
    fn byte_stream_recovers_from_garbage_and_an_impossible_map_at_every_split() {
        let junk = [0xff, 0, 0, 1, stream_id::PROGRAM_STREAM_MAP, 0xff, 0xff];
        let valid = pes(stream_id::AUDIO_MIN, ADTS);
        let bytes = [junk.as_slice(), &valid].concat();
        for cut in 0..=bytes.len() {
            let mut demux = MpegPsDemuxer::new();
            let mut out = Vec::new();
            demux.push(&bytes[..cut], &mut out).unwrap();
            demux.push(&bytes[cut..], &mut out).unwrap();
            assert!(matches!(
                out.as_slice(),
                [MediaFrame::AudioConfig { .. }, MediaFrame::Audio { .. }]
            ));
            assert!(demux.flush_eof().unwrap().is_empty());
        }
    }

    #[test]
    fn resync_limit_persists_across_multiple_push_calls() {
        let mut demux = MpegPsDemuxer::new();
        let chunk = vec![0xAAu8; 32 * 1024 + 1024];
        assert!(collect(&mut demux, &chunk).unwrap().is_empty());
        let err = collect(&mut demux, &chunk).unwrap_err();
        assert!(matches!(
            err,
            MpegPsAdapterError::ResyncLimitExceeded { .. }
        ));
    }

    #[test]
    fn corrupt_adts_payload_returns_error() {
        let mut demux = AudioState::default();
        let mut out = Vec::new();
        let err = demux
            .emit_aac_adts(
                &Bytes::from_static(&[0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07]),
                0,
                &mut out,
            )
            .unwrap_err();
        assert!(matches!(err, MpegPsAdapterError::CorruptAdts { .. }));
    }

    #[test]
    fn g711_demux_emits_s16_sample_format() {
        let mut demux = MpegPsRecordDemuxer::default();
        demux.stream_types.insert(0xC0, stream_type::G711A);
        let mut out = PsRecordOutput::default();
        demux
            .handle_audio_pes(
                0xC0,
                Some(Timestamp33::new_masked(0)),
                None,
                &Bytes::from_static(&[0xD5; 160]),
                &mut out,
            )
            .unwrap();
        let audio = out
            .audio
            .iter()
            .find_map(|f| match f {
                MediaFrame::Audio { frame_info, .. } => Some(frame_info),
                _ => None,
            })
            .expect("G.711 audio frame");
        assert_eq!(audio.format.sample_format, SampleFormat::S16);
        assert_eq!(audio.format.channels, ChannelLayout::Mono);
    }

    #[test]
    fn many_small_pes_records_retain_only_the_partial_tail() {
        let mut stream = Vec::with_capacity(40_008);
        for _ in 0..2_000 {
            stream.extend_from_slice(&[0, 0, 1, 0xBE, 0, 14]);
            stream.extend_from_slice(&[0xff; 14]);
        }
        let tail = [0, 0, 1, 0xE0, 0, 16, 0x80, 0];
        stream.extend_from_slice(&tail);
        let mut demux = MpegPsDemuxer::new();
        let mut out = Vec::new();
        demux.push(&stream, &mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(&demux.buf[..], &tail);
    }
}
