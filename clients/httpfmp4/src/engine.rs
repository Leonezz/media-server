//! Sans-I/O HTTP-fMP4 demux engine wrapping `mp4_adapter::live` with zero-cost `WireTap`.

use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        TapBoxPosition, TapDir, TapEvent, TapFrameSource, TapMpegTsPackets, TapQosEvent,
        TapSampleSource, TapSequencer, TapTransportKind, TapUnitId, WireTap,
    },
};
use media_core::MediaFrame;
use mp4_adapter::{
    demux::Mp4FileInfo,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
    track::ManifestCodecs,
};
use mp4_formats::fourcc::FourCC;
use mpegts_adapter::{CcDiscontinuityPolicy, MpegTsDemuxConfig, MpegTsStreamDemuxEngine};
use mpegts_formats::{TS_204_PACKET_LEN, detect_ts_stride, detect_ts_stride_streaming};
use smallvec::SmallVec;

use crate::errors::HttpFmp4ClientResult;

struct FrameBatch {
    units: SmallVec<[TapUnitId; 4]>,
    init: Option<TapUnitId>,
    count: usize,
}

/// Evidence available to the demuxer at different HLS boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MpegTsBoundary {
    Part,
    Segment,
    Timeline,
    Stream,
}

pub(crate) enum DemuxStep<'a> {
    Bytes(&'a [u8]),
    End(MpegTsBoundary),
}

#[derive(Clone, Copy, Default)]
pub(crate) struct TsFrameContext {
    pub after_discontinuity: bool,
    pub video_config_packet: Option<u64>,
}

enum DemuxBackend {
    Fmp4(Box<Fmp4StreamDemuxEngine>),
    AutoPending {
        fmp4_cfg: Fmp4StreamDemuxConfig,
        manifest: Option<ManifestCodecs>,
        pending: Vec<u8>,
        strict_cc: bool,
        peer_ts_origin: Option<i128>,
        fallback_constant_iv: Option<[u8; 16]>,
    },
    MpegTs {
        demux: Box<MpegTsStreamDemuxEngine>,
        pkt_units: TapMpegTsPackets,
        stream_info_committed: bool,
        segment_stream_origin: u64,
    },
}

/// Incremental Sans-I/O segmented demux engine supporting strict ISO BMFF/fMP4
/// and (for HLS) auto-detected MPEG-TS segments with [`WireTap`] lineage.
pub struct HttpFmp4DemuxEngine {
    backend: DemuxBackend,
    sequencer: TapSequencer,
    stream_unit: Option<TapUnitId>,
    init_unit: Option<TapUnitId>,
    pending_moof_unit: Option<TapUnitId>,
    sources: Vec<Option<media_core::sample::SampleSource>>,
    saw_pending_moof: bool,
    boxes_received: u64,
    init_boxes_received: u64,
    fragments_received: u64,
    media_samples_received: u64,
    subtitle_samples_received: u64,
    frames_emitted: u64,
    bytes_received: u64,
    raw_frames: Vec<MediaFrame>,
    raw_in_mdat: Vec<bool>,
    raw_ts_frames: Vec<TsFrameContext>,
}

impl HttpFmp4DemuxEngine {
    pub(crate) fn sequencer_mut(&mut self) -> &mut TapSequencer {
        &mut self.sequencer
    }

    pub fn new(config: Fmp4StreamDemuxConfig) -> Self {
        Self::from_backend(DemuxBackend::Fmp4(Box::new(
            Fmp4StreamDemuxEngine::new_http(config),
        )))
    }

    pub(crate) fn new_recording(config: Fmp4StreamDemuxConfig) -> Self {
        Self::from_backend(DemuxBackend::Fmp4(Box::new(Fmp4StreamDemuxEngine::new(
            config,
        ))))
    }

    /// Validate every initialization segment against the strict CMAF profile.
    pub fn new_cmaf(config: Fmp4StreamDemuxConfig) -> Self {
        Self::from_backend(DemuxBackend::Fmp4(Box::new(
            Fmp4StreamDemuxEngine::new_manifest(config),
        )))
    }

    pub(crate) fn new_dash(config: Fmp4StreamDemuxConfig) -> Self {
        Self::from_backend(DemuxBackend::Fmp4(Box::new(
            Fmp4StreamDemuxEngine::new_dash(config),
        )))
    }

    /// Applied on a committed DASH schedule only. Recording readers, HLS and
    /// strict CMAF readers keep their original admission rules.
    pub fn select_dash_mpeg_audio(
        &mut self,
        declaration: Option<mp4_adapter::track::MpegAudioDeclaration>,
    ) {
        if let DemuxBackend::Fmp4(engine) = &mut self.backend {
            engine.select_dash_mpeg_audio(declaration);
        }
    }

    /// Auto-detect CMAF/fMP4 or MPEG-TS on the first initialization or media bytes (used by HLS).
    pub fn new_hls_auto(config: Fmp4StreamDemuxConfig, cmaf: bool) -> Self {
        Self::from_backend(DemuxBackend::AutoPending {
            fmp4_cfg: config,
            manifest: cmaf.then(ManifestCodecs::default),
            pending: Vec::new(),
            strict_cc: false,
            peer_ts_origin: None,
            fallback_constant_iv: None,
        })
    }

    /// Carry only the selected declaration across HLS transport detection.
    /// Recording inspection and ordinary HTTP-fMP4 have no such contract.
    pub fn set_manifest_codecs(&mut self, codecs: ManifestCodecs) {
        match &mut self.backend {
            DemuxBackend::Fmp4(engine) => engine.set_manifest_codecs(codecs),
            DemuxBackend::AutoPending {
                manifest: Some(active),
                fmp4_cfg,
                ..
            } if fmp4_cfg.demux.include_video => *active = codecs,
            DemuxBackend::AutoPending { .. } | DemuxBackend::MpegTs { .. } => {}
        }
    }

    fn from_backend(backend: DemuxBackend) -> Self {
        Self {
            backend,
            sequencer: TapSequencer::new(),
            stream_unit: None,
            init_unit: None,
            pending_moof_unit: None,
            sources: Vec::new(),
            saw_pending_moof: false,
            boxes_received: 0,
            init_boxes_received: 0,
            fragments_received: 0,
            media_samples_received: 0,
            subtitle_samples_received: 0,
            frames_emitted: 0,
            bytes_received: 0,
            raw_frames: Vec::with_capacity(16),
            raw_in_mdat: Vec::with_capacity(16),
            raw_ts_frames: Vec::new(),
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        match &self.backend {
            DemuxBackend::Fmp4(d) => d.file_info(),
            _ => None,
        }
    }

    /// Whether the committed container (fMP4 or MPEG-TS) carries a video track (`None` before init/PMT).
    pub fn has_video_track(&self) -> Option<bool> {
        match &self.backend {
            DemuxBackend::Fmp4(d) => d.file_info().map(|info| info.video_codec.is_some()),
            DemuxBackend::MpegTs { demux, .. } => {
                demux.stream_info().map(|info| info.video_codec.is_some())
            }
            DemuxBackend::AutoPending { .. } => None,
        }
    }

    #[inline]
    pub fn is_mpegts(&self) -> bool {
        matches!(self.backend, DemuxBackend::MpegTs { .. })
    }

    /// A short first resource can end before streaming stride detection
    /// has enough packets. At a resource boundary the final stride is known.
    pub(crate) fn has_ts_segment(&self) -> bool {
        match &self.backend {
            DemuxBackend::MpegTs { .. } => true,
            DemuxBackend::AutoPending { pending, .. } => {
                detect_ts_stride(pending).is_some_and(|(_, offset)| offset == 0)
            }
            DemuxBackend::Fmp4(_) => false,
        }
    }

    pub(crate) fn next_ts_packet(&self) -> u64 {
        match &self.backend {
            DemuxBackend::MpegTs { demux, .. } => demux.packet_seq(),
            _ => 0,
        }
    }

    pub fn has_pending_video(&self) -> bool {
        matches!(&self.backend, DemuxBackend::MpegTs { demux, .. }
            if demux.pending_video_packet_seqs().next().is_some())
    }

    pub(crate) fn ts_video_continues_since(&self, first_packet: u64) -> bool {
        matches!(&self.backend, DemuxBackend::MpegTs { demux, .. }
            if demux.video_continues_since(first_packet))
    }

    /// Whether an `#EXT-X-SKIP` delta playlist must still have an `#EXT-X-MAP` initialization segment.
    #[inline]
    pub fn requires_init_map(&self) -> bool {
        !self.is_mpegts()
    }

    pub fn set_mpegts_strict_cc(&mut self, strict: bool) {
        if let DemuxBackend::AutoPending { strict_cc, .. } = &mut self.backend {
            *strict_cc = strict;
        }
    }

    pub fn reset_transport(&mut self) {
        if let DemuxBackend::MpegTs {
            demux,
            pkt_units,
            segment_stream_origin,
            ..
        } = &mut self.backend
        {
            demux.reset_transport();
            pkt_units.discard_in_flight();
            *segment_stream_origin = demux.input_offset();
        }
    }

    /// A TS rendition owns both the parameter table and its captured
    /// origins. Keep only session progress and the presentation clock.
    pub fn reset_rendition(&mut self) {
        if let DemuxBackend::MpegTs {
            demux,
            pkt_units,
            stream_info_committed,
            segment_stream_origin,
        } = &mut self.backend
        {
            demux.reset_rendition();
            pkt_units.clear();
            *stream_info_committed = false;
            *segment_stream_origin = demux.input_offset();
        }
    }

    pub fn ts_origin_ticks(&self) -> Option<i128> {
        match &self.backend {
            DemuxBackend::MpegTs { demux, .. } => demux.origin_ticks(),
            _ => None,
        }
    }

    pub fn set_peer_ts_origin(&mut self, origin: Option<i128>) {
        if let DemuxBackend::AutoPending { peer_ts_origin, .. } = &mut self.backend {
            *peer_ts_origin = origin;
        }
    }

    pub fn take_discontinuity(&mut self) -> bool {
        match &mut self.backend {
            DemuxBackend::MpegTs { demux, .. } => demux.take_video_discontinuity(),
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn last_batch_in_mdat(&self) -> &[bool] {
        &self.raw_in_mdat
    }

    /// Per-frame TS video recovery and configuration identity, in demux order.
    #[inline]
    pub(crate) fn last_batch_ts_frames(&self) -> &[TsFrameContext] {
        &self.raw_ts_frames
    }

    #[cfg(test)]
    pub(crate) fn set_batch_flags_for_test(&mut self, in_mdat: Vec<bool>, after_disc: Vec<bool>) {
        self.raw_in_mdat = in_mdat;
        self.raw_ts_frames = after_disc
            .into_iter()
            .map(|after_discontinuity| TsFrameContext {
                after_discontinuity,
                ..Default::default()
            })
            .collect();
    }

    #[inline]
    pub fn has_committed_timeline(&self) -> bool {
        match &self.backend {
            DemuxBackend::Fmp4(d) => d.has_committed_timeline(),
            DemuxBackend::MpegTs {
                demux,
                stream_info_committed,
                ..
            } => *stream_info_committed || demux.origin_ticks().is_some(),
            DemuxBackend::AutoPending { .. } => false,
        }
    }

    /// Reset the presentation clock across an explicit Period or discontinuity boundary.
    pub fn reset_timeline(&mut self) {
        match &mut self.backend {
            DemuxBackend::Fmp4(d) => d.reset_timeline(),
            DemuxBackend::MpegTs {
                demux,
                pkt_units,
                segment_stream_origin,
                ..
            } => {
                demux.reset_timeline();
                pkt_units.discard_in_flight();
                *segment_stream_origin = demux.input_offset();
            }
            DemuxBackend::AutoPending { pending, .. } => pending.clear(),
        }
    }

    /// Both initialization segments belong to one presentation. Before either
    /// demuxer starts a media fragment, recompute the maximum declared preroll.
    pub fn pair_timelines(&mut self, audio: &mut Self) {
        match (&mut self.backend, &mut audio.backend) {
            (DemuxBackend::Fmp4(v), DemuxBackend::Fmp4(a)) => v.pair_timelines(a),
            (DemuxBackend::MpegTs { demux: v, .. }, DemuxBackend::MpegTs { demux: a, .. }) => {
                v.pair_timelines(a)
            }
            _ => {}
        }
    }

    /// A pending rendition may read the active clock without modifying it.
    pub fn align_timeline_with(&mut self, active: &Self) {
        match (&mut self.backend, &active.backend) {
            (DemuxBackend::Fmp4(cand), DemuxBackend::Fmp4(act)) => cand.align_timeline_with(act),
            (DemuxBackend::MpegTs { demux: cand, .. }, DemuxBackend::MpegTs { demux: act, .. }) => {
                cand.align_timeline_with(act)
            }
            _ => {}
        }
    }

    /// Forward an external manifest fallback constant IV (e.g. HLS `#EXT-X-KEY` `IV=`).
    pub fn set_fallback_constant_iv(&mut self, iv: Option<[u8; 16]>) {
        match &mut self.backend {
            DemuxBackend::Fmp4(d) => d.set_fallback_constant_iv(iv),
            DemuxBackend::AutoPending {
                fallback_constant_iv,
                ..
            } => *fallback_constant_iv = iv,
            DemuxBackend::MpegTs { .. } => {}
        }
    }

    #[inline]
    pub fn boxes_received(&self) -> u64 {
        self.boxes_received
    }

    #[inline]
    pub fn init_boxes_received(&self) -> u64 {
        self.init_boxes_received
    }

    #[inline]
    pub fn fragments_received(&self) -> u64 {
        self.fragments_received
    }

    #[inline]
    pub fn media_samples_received(&self) -> u64 {
        self.media_samples_received
    }

    #[inline]
    pub fn subtitle_samples_received(&self) -> u64 {
        self.subtitle_samples_received
    }

    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    /// Commit a probed track in a session that uses a shared, external tap
    /// sequencer. Decoder state belongs to the candidate, totals to the session.
    pub fn adopt(&mut self, candidate: Self) {
        self.backend = candidate.backend;
        self.stream_unit = candidate.stream_unit;
        self.init_unit = candidate.init_unit;
        self.pending_moof_unit = candidate.pending_moof_unit;
        self.saw_pending_moof = candidate.saw_pending_moof;
        self.boxes_received += candidate.boxes_received;
        self.init_boxes_received += candidate.init_boxes_received;
        self.fragments_received += candidate.fragments_received;
        self.media_samples_received += candidate.media_samples_received;
        self.subtitle_samples_received += candidate.subtitle_samples_received;
        self.frames_emitted += candidate.frames_emitted;
        self.bytes_received += candidate.bytes_received;
    }

    /// Returns `true` when no partial ISO BMFF box or TS packet bytes remain buffered.
    #[inline]
    pub fn is_at_box_boundary(&self) -> bool {
        match &self.backend {
            DemuxBackend::Fmp4(d) => d.is_at_box_boundary(),
            DemuxBackend::MpegTs { demux, .. } => demux.buffered_bytes() == 0,
            DemuxBackend::AutoPending { pending, .. } => pending.is_empty(),
        }
    }

    pub fn push_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        if self.bytes_received() == 0 {
            self.sequencer.bind(tap);
        }
        let mut seq = std::mem::take(&mut self.sequencer);
        let res = self.push_bytes_with_sequencer(chunk, now, &mut seq, None, tap, out);
        self.sequencer = seq;
        res
    }

    /// Demux `chunk` using a caller-owned [`TapSequencer`] (used by multi-track HLS/DASH sessions
    /// so separate video and audio demuxers share one monotonic `TapUnitId` / `frame_seq` space).
    pub(crate) fn push_bytes_with_sequencer<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        sequencer: &mut TapSequencer,
        discontinuity_sequence: Option<u64>,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        self.raw_frames.clear();
        self.raw_in_mdat.clear();
        self.raw_ts_frames.clear();
        if chunk.is_empty() {
            return Ok(());
        }
        self.bytes_received += chunk.len() as u64;

        if matches!(self.backend, DemuxBackend::AutoPending { .. }) {
            let buffered = {
                let DemuxBackend::AutoPending {
                    pending, manifest, ..
                } = &mut self.backend
                else {
                    unreachable!()
                };
                pending.extend_from_slice(chunk);
                if mp4_adapter::demux::looks_like_mp4(pending.as_slice()) {
                    Some((false, std::mem::take(pending)))
                } else if detect_ts_stride_streaming(pending).is_some_and(|(_, off)| off == 0) {
                    check_ts_manifest(*manifest)?;
                    Some((true, std::mem::take(pending)))
                } else if pending.len() >= TS_204_PACKET_LEN * 3 {
                    Some((false, std::mem::take(pending)))
                } else {
                    None
                }
            };
            let Some((is_ts, first_bytes)) = buffered else {
                return Ok(());
            };
            let old = std::mem::replace(
                &mut self.backend,
                DemuxBackend::AutoPending {
                    fmp4_cfg: Fmp4StreamDemuxConfig::default(),
                    manifest: None,
                    pending: Vec::new(),
                    strict_cc: false,
                    peer_ts_origin: None,
                    fallback_constant_iv: None,
                },
            );
            let DemuxBackend::AutoPending {
                fmp4_cfg,
                manifest,
                strict_cc,
                peer_ts_origin,
                fallback_constant_iv,
                ..
            } = old
            else {
                unreachable!()
            };
            self.backend = if is_ts {
                let cfg = MpegTsDemuxConfig {
                    cc_policy: if strict_cc {
                        CcDiscontinuityPolicy::Fail
                    } else {
                        CcDiscontinuityPolicy::DropPesAndRecover
                    },
                    strict_eof: strict_cc,
                    ..MpegTsDemuxConfig::default()
                };
                let mut engine = MpegTsStreamDemuxEngine::new(cfg);
                if let Some(origin) = peer_ts_origin {
                    engine.set_origin_ticks(origin);
                }
                DemuxBackend::MpegTs {
                    demux: Box::new(engine),
                    pkt_units: TapMpegTsPackets::default(),
                    stream_info_committed: false,
                    segment_stream_origin: 0,
                }
            } else {
                let mut engine = auto_fmp4(fmp4_cfg, manifest);
                engine.set_fallback_constant_iv(fallback_constant_iv);
                DemuxBackend::Fmp4(Box::new(engine))
            };
            // Avoid double-counting `bytes_received` when replaying `first_bytes`.
            self.bytes_received = self.bytes_received.saturating_sub(first_bytes.len() as u64);
            return self.push_bytes_with_sequencer(
                &first_bytes,
                now,
                sequencer,
                discontinuity_sequence,
                tap,
                out,
            );
        }

        if let DemuxBackend::MpegTs { pkt_units, .. } = &mut self.backend {
            if T::ENABLED {
                pkt_units.discontinuity_sequence = discontinuity_sequence;
            }
            return self.advance_mpegts(DemuxStep::Bytes(chunk), now, sequencer, tap, out);
        }

        let DemuxBackend::Fmp4(ref mut fmp4) = self.backend else {
            unreachable!()
        };
        let boxes_received = &mut self.boxes_received;
        let init_boxes_received = &mut self.init_boxes_received;
        let fragments_received = &mut self.fragments_received;
        let saw_pending_moof = &mut self.saw_pending_moof;
        let pending_moof_unit = &mut self.pending_moof_unit;
        let init_unit = &mut self.init_unit;
        let stream_unit = &mut self.stream_unit;
        let mut offset = fmp4.bytes_consumed();
        let raw_in_mdat = &mut self.raw_in_mdat;
        let mut frame_batches: SmallVec<[FrameBatch; 8]> = SmallVec::new();
        self.sources.clear();
        let demux_res = fmp4.push_bytes_with_sources(
            chunk,
            &mut self.raw_frames,
            T::ENABLED.then_some(&mut self.sources),
            |fourcc, raw_box, box_frames| {
                *boxes_received += 1;
                if !box_frames.is_empty() {
                    raw_in_mdat
                        .resize(raw_in_mdat.len() + box_frames.len(), fourcc == FourCC::MDAT);
                }
                if fourcc == FourCC::MOOV {
                    *init_boxes_received += 1;
                    *saw_pending_moof = false;
                } else if fourcc == FourCC::MOOF {
                    *saw_pending_moof = true;
                } else if fourcc == FourCC::MDAT && *saw_pending_moof {
                    *saw_pending_moof = false;
                    *fragments_received += 1;
                }
                if !T::ENABLED {
                    return;
                }
                let id = sequencer.next_unit_id();
                let position = TapBoxPosition {
                    stream: *stream_unit.get_or_insert(id),
                    init: if fourcc == FourCC::MOOV {
                        Some(id)
                    } else {
                        *init_unit
                    },
                    discontinuity_sequence,
                    offset,
                };
                offset = offset.saturating_add(raw_box.len() as u64);
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::IsobmffBox {
                            box_type: *fourcc.as_bytes(),
                            position: Some(position),
                        },
                        payload: raw_box.clone(),
                    },
                );
                if fourcc == FourCC::MOOV {
                    *init_unit = Some(id);
                    *pending_moof_unit = None;
                } else if fourcc == FourCC::MOOF {
                    *pending_moof_unit = Some(id);
                }
                let mut units = SmallVec::new();
                if fourcc == FourCC::MDAT {
                    units.extend(pending_moof_unit.take());
                }
                if !box_frames.is_empty() {
                    units.push(id);
                    frame_batches.push(FrameBatch {
                        units,
                        init: *init_unit,
                        count: box_frames.len(),
                    });
                }
            },
        );
        // Committed boxes can precede a rejected suffix, even in one chunk.
        yams_diagnostics::log_samples!(fmp4.take_diagnostics());

        for frame in &self.raw_frames {
            match frame {
                MediaFrame::Video { .. } | MediaFrame::Audio { .. } => {
                    self.media_samples_received += 1;
                }
                MediaFrame::Metadata { metadata, .. } if metadata.subtitle.is_some() => {
                    self.subtitle_samples_received += 1;
                }
                _ => {}
            }
        }
        let mut drained = self.raw_frames.drain(..);
        if T::ENABLED {
            debug_assert_eq!(self.sources.len(), drained.len());
            let mut sources = self.sources.drain(..);
            for FrameBatch { units, init, count } in frame_batches {
                for _ in 0..count {
                    let Some(mut frame) = drained.next() else {
                        break;
                    };
                    frame.set_ingested_at(now);
                    let frame_seq = sequencer.next_frame_seq();
                    self.frames_emitted += 1;
                    let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                    tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::FrameLineage {
                            frame_seq,
                            source: sources.next().flatten().zip(init).map(|(sample, init)| {
                                TapFrameSource::IsoBmff(TapSampleSource {
                                    init,
                                    sample,
                                    discontinuity_sequence,
                                })
                            }),
                            units: units.clone(),
                            missing_fragments: 0,
                            is_keyframe,
                        }),
                    );
                    out.push(SequencedMediaFrame {
                        frame_seq,
                        received_at: now,
                        frame,
                    });
                }
            }
        }
        for mut frame in drained {
            frame.set_ingested_at(now);
            let frame_seq = sequencer.next_frame_seq();
            self.frames_emitted += 1;
            out.push(SequencedMediaFrame {
                frame_seq,
                received_at: now,
                frame,
            });
        }
        demux_res?;
        Ok(())
    }

    fn advance_mpegts<T: WireTap>(
        &mut self,
        step: DemuxStep<'_>,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        let DemuxBackend::MpegTs {
            demux,
            pkt_units,
            stream_info_committed,
            segment_stream_origin,
        } = &mut self.backend
        else {
            unreachable!()
        };
        let boxes_received = &mut self.boxes_received;
        let init_boxes_received = &mut self.init_boxes_received;
        let fragments_received = &mut self.fragments_received;
        let media_samples_received = &mut self.media_samples_received;
        let frames_emitted = &mut self.frames_emitted;
        let raw_in_mdat = &mut self.raw_in_mdat;
        let raw_ts_frames = &mut self.raw_ts_frames;
        let origin = *segment_stream_origin;
        demux.set_parameter_tracing(T::ENABLED);

        let mut record = |ev: mpegts_adapter::DemuxTraceEvent<'_>| {
            record_mpegts_event(
                ev,
                origin,
                now,
                sequencer,
                tap,
                pkt_units,
                stream_info_committed,
                boxes_received,
                init_boxes_received,
                fragments_received,
                media_samples_received,
                frames_emitted,
                raw_in_mdat,
                raw_ts_frames,
                out,
            );
        };
        let res = match step {
            DemuxStep::Bytes(chunk) => demux.push_bytes_traced(chunk, &mut record),
            DemuxStep::End(boundary @ (MpegTsBoundary::Segment | MpegTsBoundary::Part)) => {
                let result = if boundary == MpegTsBoundary::Part {
                    demux.finish_part_traced(&mut record)
                } else {
                    demux.finish_segment_traced(&mut record)
                };
                *segment_stream_origin = demux.input_offset();
                result
            }
            DemuxStep::End(MpegTsBoundary::Timeline) => demux.finish_timeline_traced(&mut record),
            DemuxStep::End(MpegTsBoundary::Stream) => demux.finish_eof_traced(&mut record),
        };
        if !*stream_info_committed && demux.stream_info().is_some() {
            *stream_info_committed = true;
            *init_boxes_received += 1;
        }
        if T::ENABLED {
            if matches!(step, DemuxStep::End(MpegTsBoundary::Stream)) {
                pkt_units.clear();
            } else {
                pkt_units.trim(demux);
            }
        }
        res?;
        Ok(())
    }

    pub(crate) fn finish_mpegts_with_sequencer<T: WireTap>(
        &mut self,
        boundary: MpegTsBoundary,
        discontinuity_sequence: Option<u64>,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        self.raw_in_mdat.clear();
        self.raw_ts_frames.clear();
        if let DemuxBackend::AutoPending {
            pending,
            manifest,
            strict_cc,
            peer_ts_origin,
            ..
        } = &mut self.backend
            && !pending.is_empty()
            && detect_ts_stride(pending).is_some_and(|(_, off)| off == 0)
        {
            check_ts_manifest(*manifest)?;
            let first_bytes = std::mem::take(pending);
            let strict = *strict_cc;
            let origin = *peer_ts_origin;
            let cfg = MpegTsDemuxConfig {
                cc_policy: if strict {
                    CcDiscontinuityPolicy::Fail
                } else {
                    CcDiscontinuityPolicy::DropPesAndRecover
                },
                strict_eof: strict,
                ..MpegTsDemuxConfig::default()
            };
            let mut engine = MpegTsStreamDemuxEngine::new(cfg);
            if let Some(origin) = origin {
                engine.set_origin_ticks(origin);
            }
            self.backend = DemuxBackend::MpegTs {
                demux: Box::new(engine),
                pkt_units: TapMpegTsPackets::default(),
                stream_info_committed: false,
                segment_stream_origin: 0,
            };
            if let DemuxBackend::MpegTs { pkt_units, .. } = &mut self.backend {
                pkt_units.discontinuity_sequence = discontinuity_sequence;
            }
            self.advance_mpegts(DemuxStep::Bytes(&first_bytes), now, sequencer, tap, out)?;
        }
        self.advance_mpegts(DemuxStep::End(boundary), now, sequencer, tap, out)
    }

    pub fn finish_eof(&self) -> HttpFmp4ClientResult<()> {
        match &self.backend {
            DemuxBackend::Fmp4(d) => {
                d.finish_eof()?;
                Ok(())
            }
            DemuxBackend::MpegTs { demux, .. } => {
                if demux.buffered_bytes() > 0 {
                    return Err(mpegts_adapter::MpegTsAdapterError::TruncatedAtEof {
                        pid: mpegts_formats::Pid::NULL.get(),
                        buffered_bytes: demux.buffered_bytes(),
                    }
                    .into());
                }
                demux.check_eof_complete()?;
                Ok(())
            }
            DemuxBackend::AutoPending {
                fmp4_cfg,
                manifest,
                pending,
                fallback_constant_iv,
                ..
            } => {
                if pending.is_empty() {
                    if manifest.is_some_and(ManifestCodecs::declares_av2) {
                        return Err(mp4_adapter::errors::Mp4AdapterError::MissingMoov.into());
                    }
                    return Ok(());
                }
                if pending[0] == mpegts_formats::TS_SYNC_BYTE
                    || (pending.len() >= 5 && pending[4] == mpegts_formats::TS_SYNC_BYTE)
                {
                    return Err(mpegts_adapter::MpegTsAdapterError::TruncatedAtEof {
                        pid: mpegts_formats::Pid::NULL.get(),
                        buffered_bytes: pending.len(),
                    }
                    .into());
                }
                let mut tmp = auto_fmp4(fmp4_cfg.clone(), *manifest);
                tmp.set_fallback_constant_iv(*fallback_constant_iv);
                tmp.push_bytes(pending, &mut Vec::new())?;
                tmp.finish_eof()?;
                Ok(())
            }
        }
    }
}

fn auto_fmp4(
    config: Fmp4StreamDemuxConfig,
    manifest: Option<ManifestCodecs>,
) -> Fmp4StreamDemuxEngine {
    let Some(codecs) = manifest else {
        return Fmp4StreamDemuxEngine::new(config);
    };
    let mut engine = Fmp4StreamDemuxEngine::new_manifest(config);
    engine.set_manifest_codecs(codecs);
    engine
}

fn check_ts_manifest(manifest: Option<ManifestCodecs>) -> HttpFmp4ClientResult<()> {
    if manifest.is_some_and(ManifestCodecs::declares_av2) {
        return Err(mp4_adapter::errors::Mp4AdapterError::UnsupportedCodec(
            "AV2 manifest requires an ISO BMFF initialization".into(),
        )
        .into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_mpegts_event<T: WireTap>(
    ev: mpegts_adapter::DemuxTraceEvent<'_>,
    segment_stream_origin: u64,
    now: Instant,
    sequencer: &mut TapSequencer,
    tap: &mut T,
    pkt_units: &mut TapMpegTsPackets,
    stream_info_committed: &mut bool,
    boxes_received: &mut u64,
    init_boxes_received: &mut u64,
    fragments_received: &mut u64,
    media_samples_received: &mut u64,
    frames_emitted: &mut u64,
    raw_in_mdat: &mut Vec<bool>,
    raw_ts_frames: &mut Vec<TsFrameContext>,
    out: &mut Vec<SequencedMediaFrame>,
) {
    match ev {
        mpegts_adapter::DemuxTraceEvent::Packet(dp) => {
            *boxes_received += 1;
            if T::ENABLED {
                let unit_id = sequencer.next_unit_id();
                pkt_units.insert(dp.packet_seq, unit_id);
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: unit_id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::MpegTsPacket {
                            pid: dp.packet.pid.get(),
                            continuity_counter: dp.packet.continuity_counter,
                            payload_unit_start: dp.packet.payload_unit_start_indicator,
                            has_adaptation: dp.packet.adaptation_field.is_some(),
                            has_payload: dp.packet.adaptation_field_control.has_payload(),
                            discontinuity: dp.discontinuity,
                            stream_offset: dp.stream_offset.saturating_sub(segment_stream_origin),
                        },
                        payload: dp.raw.clone(),
                    },
                );
            }
        }
        mpegts_adapter::DemuxTraceEvent::VideoPes(pes) => {
            if T::ENABLED {
                pkt_units.video_pes(pes);
            }
        }
        mpegts_adapter::DemuxTraceEvent::Psi(_) => {}
        mpegts_adapter::DemuxTraceEvent::Frame(df) => {
            let mut df = *df;
            if !*stream_info_committed {
                *stream_info_committed = true;
                *init_boxes_received += 1;
            }
            if !df.is_synthesized_config {
                *fragments_received += 1;
                *media_samples_received += 1;
            }
            raw_in_mdat.push(df.is_inband_config);
            raw_ts_frames.push(TsFrameContext {
                after_discontinuity: df.after_discontinuity && df.frame.is_video(),
                video_config_packet: df.video_config_packet,
            });
            let frame_seq = sequencer.next_frame_seq();
            *frames_emitted += 1;
            if T::ENABLED {
                tap.on_event(now, TapEvent::Qos(pkt_units.lineage(frame_seq, &mut df)));
            }
            out.push(SequencedMediaFrame {
                frame_seq,
                received_at: now,
                frame: df.frame,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];

    #[derive(Default)]
    struct CollectTap(Vec<TapEvent>);

    impl WireTap for CollectTap {
        const ENABLED: bool = true;
        fn on_event(&mut self, _now: Instant, event: TapEvent) {
            self.0.push(event);
        }
    }

    #[test]
    fn av2_hls_and_dash_require_a_matching_selected_cmaf_declaration() {
        use crate::segmented::SegmentPurpose;
        use mp4_adapter::errors::Mp4AdapterError;
        let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
        let payload = codec_common::video::reader::parse_to_nal_units(
            &ivf[44..286],
            VideoCodecCommon::AV2,
            None,
        )
        .unwrap();
        let VideoFrameUnit::Av2 { unit } = &payload else {
            panic!()
        };
        let config = VideoConfig::from(unit.config().unwrap().clone());
        let mut mux = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(config),
            layer_id: None,
        })
        .unwrap();
        mux.push_frame(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload,
        })
        .unwrap();
        let wire = mux.flush().unwrap().unwrap();
        let purpose = SegmentPurpose::Playback;
        for mut demux in [
            purpose.dash_demux(Default::default()),
            purpose.hls_demux(Default::default()),
        ] {
            let mut out = Vec::new();
            let result =
                demux.push_bytes(&wire, Instant::now(), &mut CollectTap::default(), &mut out);
            assert!(matches!(
                result,
                Err(crate::errors::HttpFmp4ClientError::Mp4Adapter(
                    Mp4AdapterError::UnsupportedCodec(_)
                ))
            ));
            assert!(demux.file_info().is_none() && out.is_empty());
        }
        for codec in [
            "av02.0000M",
            "au02.0000M",
            "av02.0010M",
            "av02.0001M",
            "av02.0000H",
        ] {
            let selected = ManifestCodecs::parse(Some(codec)).unwrap();
            for mut demux in [
                purpose.dash_demux(Default::default()),
                purpose.hls_demux(Default::default()),
            ] {
                demux.set_manifest_codecs(selected);
                let mut out = Vec::new();
                let result =
                    demux.push_bytes(&wire, Instant::now(), &mut CollectTap::default(), &mut out);
                if codec == "av02.0000M" {
                    result.unwrap();
                    demux.finish_eof().unwrap();
                    assert!(matches!(out.as_slice(), [_, config, key] if
                        config.frame.is_sequence_header() && key.frame.is_video_key_frame()));
                } else {
                    assert!(matches!(
                        result,
                        Err(crate::errors::HttpFmp4ClientError::Mp4Adapter(
                            Mp4AdapterError::Av2ManifestMismatch { track_id: Some(_) }
                        ))
                    ));
                    assert!(demux.file_info().is_none() && out.is_empty());
                }
            }
        }
        let mut direct = HttpFmp4DemuxEngine::new(Default::default());
        let mut out = Vec::new();
        direct
            .push_bytes(&wire, Instant::now(), &mut CollectTap::default(), &mut out)
            .unwrap();
        direct.finish_eof().unwrap();
        assert!(matches!(out.as_slice(), [_, config, key] if
            config.frame.is_sequence_header() && key.frame.is_video_key_frame()));
    }

    #[test]
    fn http_av2_requires_the_file_brand_without_losing_recording_or_audio_only_access() {
        use crate::segmented::SegmentPurpose;
        use codec_common::audio::{AudioCodecCommon, AudioConfig, OpusConfig};
        use mp4_adapter::errors::Mp4AdapterError;
        use mp4_formats::{
            boxes::FileTypeBox,
            header::{encode_box, parse_child_boxes},
        };

        let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
        let payload = codec_common::video::reader::parse_to_nal_units(
            &ivf[44..286],
            VideoCodecCommon::AV2,
            None,
        )
        .unwrap();
        let VideoFrameUnit::Av2 { unit } = &payload else {
            panic!()
        };
        let mut mux = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
        let mut chunks = Vec::new();
        for frame in [
            MediaFrame::audio_config(0, AudioConfig::Opus(OpusConfig::default())).unwrap(),
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV2,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload,
            },
        ] {
            chunks.extend(mux.push_frame_traced(&frame).unwrap().into_chunks());
        }
        chunks.extend(mux.finish_eof_traced().unwrap());
        let [init, media] = chunks.as_slice() else {
            panic!()
        };
        let boxes = parse_child_boxes(init.bytes.clone()).unwrap();
        let mut ftyp = FileTypeBox::decode_exact(boxes[0].payload.clone()).unwrap();
        assert!(ftyp.has_compatible_brand(FourCC::AV02));
        assert!(!ftyp.has_compatible_brand(FourCC::CMFC));
        ftyp.compatible_brands
            .retain(|&brand| brand != FourCC::AV02);
        let unbranded = [
            encode_box(FourCC::FTYP, &ftyp).unwrap(),
            boxes[1].encode_to_bytes().unwrap(),
        ]
        .concat();
        let now = Instant::now();
        let mut direct = HttpFmp4DemuxEngine::new(Default::default());
        let mut out = Vec::new();
        let mut tap = CollectTap::default();
        direct
            .push_bytes(&init.bytes, now, &mut tap, &mut out)
            .unwrap();
        direct
            .push_bytes(&media.bytes, now, &mut tap, &mut out)
            .unwrap();
        assert!(out.iter().any(|frame| frame.frame.is_video_key_frame()));
        let prefix = out.len();
        assert!(matches!(
            direct.push_bytes(&unbranded, now, &mut tap, &mut out),
            Err(crate::errors::HttpFmp4ClientError::Mp4Adapter(
                Mp4AdapterError::UnsupportedCodec(_)
            ))
        ));
        assert_eq!(out.len(), prefix);
        assert_eq!(
            direct.file_info().unwrap().video_codec,
            Some(VideoCodecCommon::AV2)
        );

        let mut audio_only = Fmp4StreamDemuxConfig::default();
        audio_only.demux.include_video = false;
        let recording = SegmentPurpose::RecordingInspection;
        for mut reader in [
            HttpFmp4DemuxEngine::new(audio_only),
            recording.dash_demux(Default::default()),
            recording.hls_demux(Default::default()),
        ] {
            let mut out = Vec::new();
            reader
                .push_bytes(&unbranded, now, &mut CollectTap::default(), &mut out)
                .unwrap();
            let info = reader.file_info().unwrap();
            assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));
            assert!(info.video_codec.is_none() && out.iter().all(|f| !f.frame.is_video()));
        }
    }

    #[test]
    fn av2_hls_requires_initialization_even_when_no_data_arrives() {
        use crate::segmented::SegmentPurpose;

        let mut demux = SegmentPurpose::Playback.hls_demux(Default::default());
        demux.finish_eof().unwrap();
        demux.set_manifest_codecs(ManifestCodecs::parse(Some("av02.0000M")).unwrap());
        assert!(matches!(
            demux.finish_eof(),
            Err(crate::errors::HttpFmp4ClientError::Mp4Adapter(
                mp4_adapter::errors::Mp4AdapterError::MissingMoov
            ))
        ));
    }

    #[test]
    fn av2_hls_never_falls_back_to_mpegts_at_stream_or_resource_detection() {
        use crate::segmented::SegmentPurpose;
        use mpegts_formats::{TS_PACKET_LEN, TS_SYNC_BYTE};

        for packets in [1, 3] {
            let mut demux = SegmentPurpose::Playback.hls_demux(Default::default());
            demux.set_manifest_codecs(ManifestCodecs::parse(Some("av02.0000M")).unwrap());
            let mut data = vec![0; packets * TS_PACKET_LEN];
            for packet in data.as_chunks_mut::<TS_PACKET_LEN>().0 {
                packet[0] = TS_SYNC_BYTE;
            }
            let mut tap = CollectTap::default();
            let mut out = Vec::new();
            let result = demux
                .push_bytes(&data, Instant::now(), &mut tap, &mut out)
                .and_then(|_| {
                    demux.finish_mpegts_with_sequencer(
                        MpegTsBoundary::Segment,
                        None,
                        Instant::now(),
                        &mut TapSequencer::new(),
                        &mut tap,
                        &mut out,
                    )
                });
            assert!(matches!(
                result,
                Err(crate::errors::HttpFmp4ClientError::Mp4Adapter(
                    mp4_adapter::errors::Mp4AdapterError::UnsupportedCodec(_)
                ))
            ));
            assert!(out.is_empty());
            assert!(matches!(demux.backend, DemuxBackend::AutoPending { .. }));
        }
    }

    #[test]
    fn mp3_requires_an_actual_sample_and_its_lineage_includes_the_declaration() {
        use crate::segmented::SegmentPurpose;
        use codec_common::audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo};
        use media_core::sample::SamplePayload;
        use mp4_adapter::errors::Mp4AdapterError;

        let mut silence = vec![0; 480];
        silence[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x00]);
        let payload = Bytes::from(silence);
        let codec = AudioCodecCommon::MP3;
        let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
        let format = config.audio_format().unwrap();
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_audio: true,
            expect_video: false,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame(&MediaFrame::audio_config(0, config.clone()).unwrap())
            .unwrap();
        mux.push_frame(&MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                codec,
                FrameType::KeyFrame,
                format.sample_rate,
                format.sample_format,
                format.channels,
                0,
            ),
            payload: payload.clone(),
        })
        .unwrap();
        let chunks = mux.flush_traced().unwrap();
        let [init, fragment] = chunks.as_slice() else {
            panic!("expected init and fragment")
        };
        let mut out = Vec::new();
        let mut tap = CollectTap::default();
        let now = Instant::now();
        let mut cmaf = HttpFmp4DemuxEngine::new_cmaf(Default::default());
        cmaf.select_dash_mpeg_audio(Some(mp4_adapter::track::MpegAudioDeclaration::Mpeg1));
        for mut strict in [
            cmaf,
            SegmentPurpose::Playback.dash_demux(Default::default()),
        ] {
            let err = strict
                .push_bytes(&init.bytes, now, &mut tap, &mut out)
                .unwrap_err();
            assert!(matches!(
                err,
                crate::errors::HttpFmp4ClientError::Mp4Adapter(Mp4AdapterError::UnsupportedCodec(
                    _
                ))
            ));
            assert!(out.is_empty() && strict.file_info().is_none());
        }

        let mut engine = SegmentPurpose::RecordingInspection.dash_demux(Default::default());
        let mut tap = CollectTap::default();
        engine
            .push_bytes(&init.bytes, now, &mut tap, &mut out)
            .unwrap();
        assert!(!out.iter().any(|frame| frame.frame.is_audio()));
        let moov = tap
            .0
            .iter()
            .find_map(|event| match event {
                TapEvent::TransportUnit {
                    id,
                    kind:
                        TapTransportKind::IsobmffBox {
                            box_type: [b'm', b'o', b'o', b'v'],
                            ..
                        },
                    ..
                } => Some(*id),
                _ => None,
            })
            .unwrap();
        out.clear();
        for part in fragment.bytes.chunks(7) {
            engine.push_bytes(part, now, &mut tap, &mut out).unwrap();
        }
        engine.finish_eof().unwrap();
        let mut audio = out.iter().filter(|frame| frame.frame.is_audio());
        assert!(
            matches!(&audio.next().unwrap().frame, MediaFrame::AudioConfig { config: c, .. } if c.same_decoder_config(&config))
        );
        assert!(
            matches!(&audio.next().unwrap().frame, MediaFrame::Audio { payload: p, .. } if p == &payload)
        );
        assert!(audio.next().is_none());
        let sources: Vec<_> = tap
            .0
            .iter()
            .filter_map(|event| match event {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: Some(TapFrameSource::IsoBmff(origin)),
                    ..
                }) => {
                    assert_eq!(origin.init, moov);
                    Some(origin.sample.payload)
                }
                _ => None,
            })
            .collect();
        assert!(
            matches!(sources.as_slice(), [SamplePayload::InBand, SamplePayload::Data { clock, .. }] if clock.duration == 1152)
        );
        let info = engine.file_info().unwrap();
        assert_eq!(info.audio_codec, Some(codec));
        assert_eq!((info.sample_rate, info.channels), (Some(48_000), Some(2)));
    }

    #[test]
    fn independent_demuxers_share_the_recorders_ids() {
        let mut tap = client_utils::tap::MemoryTap::new();
        let ftyp = b"\0\0\0\x10ftypisom\0\0\0\0";
        for _ in 0..2 {
            let mut engine = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
            engine
                .push_bytes(ftyp, Instant::now(), &mut tap, &mut Vec::new())
                .unwrap();
        }
        let units = tap
            .snapshot()
            .into_iter()
            .filter_map(|(_, e)| match e {
                TapEvent::TransportUnit { id, .. } => Some(id.0),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(units, [0, 1]);
    }

    #[test]
    fn traced_demux_records_exact_moov_and_moof_mdat_frame_lineage() {
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut wire = Vec::new();
        for f in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr],
                },
            },
        ] {
            if let Some(chunk) = mux.push_frame(&f).unwrap() {
                wire.extend_from_slice(&chunk);
            }
        }
        if let Some(tail) = mux.flush().unwrap() {
            wire.extend_from_slice(&tail);
        }

        let mut engine = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut tap = CollectTap::default();
        let mut out = Vec::new();
        let now = Instant::now();
        for piece in wire.chunks(7) {
            engine.push_bytes(piece, now, &mut tap, &mut out).unwrap();
        }
        engine.finish_eof().unwrap();

        let mut offset = 0;
        let mut stream = None;
        let mut init = None;
        let unit_kinds: std::collections::HashMap<TapUnitId, [u8; 4]> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::TransportUnit {
                    id,
                    kind: TapTransportKind::IsobmffBox { box_type, position },
                    payload,
                    ..
                } => {
                    let position = position.expect("a demuxed box has a logical position");
                    if box_type == b"moov" {
                        init = Some(*id);
                    }
                    assert_eq!(position.stream, *stream.get_or_insert(*id));
                    assert_eq!(position.init, init);
                    assert_eq!(position.offset, offset);
                    offset += payload.len() as u64;
                    Some((*id, *box_type))
                }
                _ => None,
            })
            .collect();
        assert_eq!(offset, wire.len() as u64);
        let lineages: Vec<Vec<[u8; 4]>> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) => {
                    Some(units.iter().map(|id| unit_kinds[id]).collect())
                }
                _ => None,
            })
            .collect();
        assert_eq!(lineages.len(), out.len());
        let raw = |unit| {
            tap.0
                .iter()
                .find_map(|e| match e {
                    TapEvent::TransportUnit { id, payload, .. } if *id == unit => Some(payload),
                    _ => None,
                })
                .unwrap()
        };
        let mut records = 0;
        let mut samples = 0;
        for event in &tap.0 {
            if let TapEvent::Qos(TapQosEvent::FrameLineage {
                source: Some(TapFrameSource::IsoBmff(origin)),
                units,
                ..
            }) = event
            {
                use media_core::sample::SamplePayload;
                assert_eq!(unit_kinds[&origin.init], *b"moov");
                assert_eq!(origin.sample.description_index, 1);
                assert_eq!(origin.sample.generation, 0);
                match origin.sample.payload {
                    SamplePayload::Description(span) => {
                        let start = span.offset as usize;
                        assert_eq!(&raw(origin.init)[start - 4..start], b"avcC");
                        records += 1;
                    }
                    SamplePayload::Data { span, clock } => {
                        let start = span.offset as usize;
                        let payload = raw(*units.last().unwrap());
                        assert_eq!(&payload[start + 4..start + span.size as usize], IDR);
                        assert_eq!(clock.dts, 0);
                        samples += 1;
                    }
                    _ => panic!("unexpected in-band update"),
                }
            }
        }
        assert_eq!((records, samples), (1, 1));
        assert!(lineages.iter().any(|u| u.as_slice() == [*b"moov"]));
        assert!(
            lineages
                .iter()
                .any(|u| u.as_slice() == [*b"moof", *b"mdat"])
        );
    }

    #[test]
    fn mpegts_segment_stream_origin_resets_across_segments_with_garbage_and_reset_transport() {
        use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
        use mpegts_formats::TS_PACKET_LEN;
        use tokio_util::bytes::BytesMut;

        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
        let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
        let mut mux_seg = |ts_ns: u64| {
            let mut buf = BytesMut::new();
            mux.push_frame(
                &MediaFrame::VideoConfig {
                    timestamp_nano: ts_ns,
                    config: Box::new(VideoConfig::from(avcc.clone())),
                    layer_id: None,
                },
                &mut buf,
            )
            .unwrap();
            mux.push_frame(
                &MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(ts_ns),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![idr.clone()],
                    },
                },
                &mut buf,
            )
            .unwrap();
            buf.to_vec()
        };

        let seg0 = mux_seg(0);
        let seg1_body = mux_seg(1_000_000_000);
        let mut seg1 = vec![0xEEu8; 13];
        seg1.extend_from_slice(&seg1_body);
        let seg2 = mux_seg(2_000_000_000);

        let mut engine = HttpFmp4DemuxEngine::new_hls_auto(Fmp4StreamDemuxConfig::default(), false);
        let mut seq = TapSequencer::new();
        let mut tap = CollectTap::default();
        let mut out = Vec::new();
        let now = Instant::now();

        let ts_offsets = |events: &[TapEvent]| -> Vec<u64> {
            events
                .iter()
                .filter_map(|ev| match ev {
                    TapEvent::TransportUnit {
                        kind: TapTransportKind::MpegTsPacket { stream_offset, .. },
                        ..
                    } => Some(*stream_offset),
                    _ => None,
                })
                .collect()
        };
        let video_table = |events: &[TapEvent]| {
            events
                .iter()
                .find_map(|event| match event {
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        source: Some(TapFrameSource::MpegTsVideo(video)),
                        ..
                    }) if video.sample.is_some() => Some((
                        video.first_packet,
                        video.table_unit,
                        video.discontinuity_sequence,
                    )),
                    _ => None,
                })
                .expect("TS sample provenance")
        };

        engine
            .push_bytes_with_sequencer(&seg0, now, &mut seq, None, &mut tap, &mut out)
            .unwrap();
        engine
            .finish_mpegts_with_sequencer(
                MpegTsBoundary::Segment,
                None,
                now,
                &mut seq,
                &mut tap,
                &mut out,
            )
            .unwrap();
        let off0 = ts_offsets(&tap.0);
        assert_eq!(off0.first(), Some(&0));
        assert_eq!(off0.len(), seg0.len() / TS_PACKET_LEN);
        let initial = video_table(&tap.0);
        assert!(initial.1.is_some());

        tap.0.clear();
        engine
            .push_bytes_with_sequencer(&seg1, now, &mut seq, None, &mut tap, &mut out)
            .unwrap();
        engine
            .finish_mpegts_with_sequencer(
                MpegTsBoundary::Segment,
                None,
                now,
                &mut seq,
                &mut tap,
                &mut out,
            )
            .unwrap();
        let off1 = ts_offsets(&tap.0);
        assert_eq!(video_table(&tap.0), initial);
        assert_eq!(
            off1.first(),
            Some(&13),
            "segment 2 offset must be relative to segment 2 body including leading resync garbage"
        );
        assert_eq!(off1.len(), seg1_body.len() / TS_PACKET_LEN);
        assert_eq!(off1[1], 13 + TS_PACKET_LEN as u64);

        // Simulate aborted partial segment + transport reset; next segment must restart at offset 0.
        engine
            .push_bytes_with_sequencer(&[0xAAu8; 50], now, &mut seq, None, &mut tap, &mut out)
            .unwrap();
        engine.reset_transport();
        tap.0.clear();
        engine
            .push_bytes_with_sequencer(&seg2, now, &mut seq, None, &mut tap, &mut out)
            .unwrap();
        engine
            .finish_mpegts_with_sequencer(
                MpegTsBoundary::Segment,
                None,
                now,
                &mut seq,
                &mut tap,
                &mut out,
            )
            .unwrap();
        let off2 = ts_offsets(&tap.0);
        assert_eq!(off2.first(), Some(&0));
        assert_eq!(off2.len(), seg2.len() / TS_PACKET_LEN);
        assert_eq!(video_table(&tap.0), initial);

        // An HLS candidate can reuse the same local packet numbers. Its table
        // belongs to a different transport unit in the shared session.
        engine.reset_timeline();
        let mut candidate = HttpFmp4DemuxEngine::new_hls_auto(Default::default(), false);
        for (demux, fresh) in [(&mut engine, false), (&mut candidate, true)] {
            tap.0.clear();
            demux
                .push_bytes_with_sequencer(&seg0, now, &mut seq, Some(1), &mut tap, &mut out)
                .unwrap();
            demux
                .finish_mpegts_with_sequencer(
                    MpegTsBoundary::Segment,
                    Some(1),
                    now,
                    &mut seq,
                    &mut tap,
                    &mut out,
                )
                .unwrap();
            let (first, table, epoch) = video_table(&tap.0);
            assert_eq!(first, initial.0);
            assert_eq!(epoch, Some(1));
            assert!(table.is_some());
            assert_eq!(table != initial.1, fresh);
        }
    }

    #[test]
    fn auto_pending_detects_truncated_m2ts_at_eof() {
        let mut engine = HttpFmp4DemuxEngine::new_hls_auto(Fmp4StreamDemuxConfig::default(), false);
        let mut truncated_m2ts = vec![0u8; 100];
        truncated_m2ts[4] = mpegts_formats::TS_SYNC_BYTE;
        let mut tap = CollectTap::default();
        let mut out = Vec::new();
        engine
            .push_bytes(&truncated_m2ts, Instant::now(), &mut tap, &mut out)
            .unwrap();
        let err = engine.finish_eof().unwrap_err();
        assert!(matches!(
            err,
            crate::errors::HttpFmp4ClientError::MpegTsAdapter(
                mpegts_adapter::MpegTsAdapterError::TruncatedAtEof {
                    buffered_bytes: 100,
                    ..
                }
            )
        ));
    }

    #[test]
    fn auto_pending_retains_fallback_constant_iv_across_fmp4_transition() {
        let mut engine = HttpFmp4DemuxEngine::new_hls_auto(Fmp4StreamDemuxConfig::default(), false);
        let iv = [0x42u8; 16];
        engine.set_fallback_constant_iv(Some(iv));
        assert!(matches!(
            &engine.backend,
            DemuxBackend::AutoPending {
                fallback_constant_iv: Some(stored),
                ..
            } if *stored == iv
        ));
        engine.set_fallback_constant_iv(None);
        assert!(matches!(
            &engine.backend,
            DemuxBackend::AutoPending {
                fallback_constant_iv: None,
                ..
            }
        ));
        engine.set_fallback_constant_iv(Some(iv));
        // Minimal valid ftyp box transitions AutoPending -> DemuxBackend::Fmp4.
        let mut ftyp = Vec::from(16u32.to_be_bytes());
        ftyp.extend_from_slice(b"ftypisom");
        ftyp.extend_from_slice(&0u32.to_be_bytes());
        let mut tap = CollectTap::default();
        let mut out = Vec::new();
        engine
            .push_bytes(&ftyp, Instant::now(), &mut tap, &mut out)
            .unwrap();
        assert!(matches!(engine.backend, DemuxBackend::Fmp4(_)));
    }
}
