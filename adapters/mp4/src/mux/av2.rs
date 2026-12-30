//! An AV2 file description is incomplete until a sample activates the
//! announced headers and establishes its cropped display dimensions.

mod display;
mod projection;
mod remux;
pub use remux::{
    Av2AlphaEntry, Av2FileRemuxEntry, Av2FileValidator, Av2PairSample, Av2PairValidator,
    Av2RemuxClock, Av2RemuxEntry,
};

use std::sync::Arc;

use bytes::Bytes;
use codec_av2::{
    assembly::{Av2AssemblyPosition, Av2FrameConfig, Av2TemporalUnit},
    seq::Av2ChromaFormat,
};
use codec_common::{
    FrameType,
    video::{VideoCodecCommon, VideoFrameInfo},
};
use media_core::sample::SampleClock;
use mp4_formats::boxes::{
    Av2CodecConfiguration, Av2PixelChannel, Av2PixelInformationBox, Av2SampleEntryKind,
    InBandAv2CodecConfigurationBox, PixelChannelId, PixelSubsampling, SampleEntry,
    VisualSampleEntryHeader, VisualSampleExtensions,
};
use wire_codec::WireEncode;

use super::MuxVideoConfig;
use crate::{
    av2,
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

/// State is committed after writing a sample or appending it to a fragment.
pub(super) struct Av2Track {
    kind: Av2SampleEntryKind,
    clock: display::Clock,
    selection: Option<Selection>,
}

/// Preflight a single typed video track without retaining the file's
/// payloads or sample tables. A flat file can open another description
/// at a closed random access point, unlike a published initialization.
/// Call [`Self::finish`] after the last sample to check the complete track.
pub struct Av2VideoValidator {
    track: Av2Track,
    current: Option<MuxVideoConfig>,
    clock: Av2RemuxClock,
}

impl Av2VideoValidator {
    pub fn new(kind: Av2SampleEntryKind) -> Self {
        Self {
            track: Av2Track::new(kind),
            current: None,
            clock: Av2RemuxClock::default(),
        }
    }

    pub fn configure(&mut self, config: &Av2FrameConfig) -> Mp4AdapterResult<()> {
        self.track.configure(config, None, false).map(drop)
    }

    pub fn sample(
        &mut self,
        info: &VideoFrameInfo,
        unit: &Av2TemporalUnit,
    ) -> Mp4AdapterResult<()> {
        let prepared = self.track.prepare(unit, info, self.current.as_ref())?;
        self.clock.push_file(
            self.track.file_monotonic()?,
            info.timestamp.dts(),
            info.timestamp.pts(),
        )?;
        if let Some(description) = prepared.description {
            self.current = Some(description);
        }
        self.track.commit(prepared.continuation);
        Ok(())
    }

    /// Check the final composition origin and ctts version after the last TU.
    pub fn finish(self) -> Mp4AdapterResult<()> {
        if !self.track.configured() {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        self.track.check_file_samples()?;
        self.clock.finish()
    }
}

/// ISO/IEC 14496-12 §§8.6.1.1, 8.6.1.3 and AV2-ISOBMFF §2.1.
/// A flat track normalizes its earliest negative CTS at finalization.
/// Keep the extrema in the same relative ticks as prepare_track_timing,
/// across every change of sample description or in-band sequence.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Av2FileClock {
    first: i64,
    offsets: Option<(i64, i64)>,
    monotonic: bool,
}

impl Av2FileClock {
    /// Typed file writing and table-free validation must use the same
    /// origin across description changes and reject the same stts steps.
    pub(super) fn advance(
        &mut self,
        origin_ns: u64,
        previous: Option<u64>,
        monotonic: bool,
        dts_ns: u64,
        pts_ns: u64,
    ) -> Mp4AdapterResult<(u64, i64)> {
        let dts = super::timing::video_decode_tick(origin_ns, dts_ns, previous)?;
        let pts = super::timing::video_composition_tick(origin_ns, pts_ns);
        *self = self.next(dts, pts, monotonic)?;
        Ok((dts, pts))
    }

    /// Stage one candidate. The caller commits it with the media bytes.
    pub(crate) fn next(
        mut self,
        dts_ticks: u64,
        pts_ticks: i64,
        monotonic: bool,
    ) -> Mp4AdapterResult<Self> {
        let offset =
            i64::try_from(i128::from(pts_ticks) - i128::from(dts_ticks)).map_err(|_| {
                Mp4AdapterError::InvalidSampleTable("AV2 composition offset overflows i64".into())
            })?;
        self.first = self.first.min(pts_ticks);
        self.monotonic |= monotonic;
        if (monotonic && offset != 0) || (self.monotonic && self.first < 0) {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "normalizing the composition timeline would shift a monotonic AV2 sample".into(),
            ));
        }
        let (min, max) = self.offsets.unwrap_or((offset, offset));
        self.offsets = Some((min.min(offset), max.max(offset)));
        Ok(self)
    }

    /// The final origin and ctts version depend on the entire track.
    /// A later negative CTS can still move an offset into range.
    pub(crate) fn finish(self) -> Mp4AdapterResult<()> {
        let Some((min, max)) = self.offsets else {
            return Ok(());
        };
        let min = i128::from(min) - i128::from(self.first);
        let max = i128::from(max) - i128::from(self.first);
        let upper = if min < 0 {
            i128::from(i32::MAX)
        } else {
            i128::from(u32::MAX)
        };
        // The lowest signed value is reserved for a non-output sample.
        if min <= i128::from(crate::timeline::VideoEdit::NON_OUTPUT_OFFSET) || max > upper {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "AV2 composition offsets {min}..={max} cannot represent output samples in ctts v{}",
                u8::from(min < 0)
            )));
        }
        Ok(())
    }
}

/// Keep the activated description and decoder together. A different
/// declaration is authoritative for the next input, but cannot displace
/// the last accepted sample until its own first sample commits.
struct Selection {
    base: Box<Plan>,
    candidate: Option<Box<Plan>>,
}

impl Selection {
    fn new(plan: Plan) -> Self {
        Self {
            base: Box::new(plan),
            candidate: None,
        }
    }

    fn selected(&self) -> &Plan {
        self.candidate.as_deref().unwrap_or(&self.base)
    }

    fn commit(&mut self, decoder: Decoder) {
        if let Some(candidate) = self.candidate.take() {
            self.base = candidate;
        }
        self.base.active = Some(decoder);
    }
}

struct Plan {
    layer: Option<String>,
    expected: Av2FrameConfig,
    binding: Arc<Av2CodecConfiguration>,
    presentation: av2::Presentation,
    target: Target,
    active: Option<Decoder>,
}

enum Target {
    Projected(Av2PixelInformationBox),
    Source(remux::Remux),
}

impl Target {
    fn projected(&self) -> Mp4AdapterResult<&Av2PixelInformationBox> {
        match self {
            Self::Projected(pixels) => Ok(pixels),
            Self::Source(_) => Err(Mp4AdapterError::Av2ConfigurationMismatch),
        }
    }
}

// A raw MP4 sample has no upstream assembly identity. Preserve its physical
// parameter bank without claiming it was assembled by the typed source.
struct Decoder {
    stream: av2::TransportDecoder,
    source: Option<Av2AssemblyPosition>,
    binding: Arc<Av2CodecConfiguration>,
    presentation: av2::Presentation,
}

pub(super) struct Continuation {
    decoder: Decoder,
    clock: display::Clock,
    pub(super) duration_ns: Option<std::num::NonZeroU64>,
}

pub(super) struct Prepared {
    pub payload: Bytes,
    pub description: Option<MuxVideoConfig>,
    pub continuation: Continuation,
}

impl super::FragmentMux {
    /// The initialization describes only a fixed av2C sequence or au2C
    /// maxima. MFH selection, the CI clock carried by sample timestamps and
    /// subsequent configuration changes also depend on media.
    pub(crate) fn av2_config_requires_sample(&self) -> bool {
        self.av2.selected().is_some_and(|plan| {
            self.av2.kind == Av2SampleEntryKind::Au02
                || plan.expected.multi_frame().is_some()
                || display::timing(&plan.expected).is_some()
                || plan.active.is_some()
        })
    }
}

impl Av2Track {
    pub fn new(kind: Av2SampleEntryKind) -> Self {
        Self {
            kind,
            clock: display::Clock::Empty,
            selection: None,
        }
    }

    pub fn other_layer(&self, layer: Option<&str>) -> bool {
        self.selected().is_some_and(|p| p.layer.as_deref() != layer)
    }

    pub fn configured(&self) -> bool {
        self.selection.is_some()
    }

    fn selected(&self) -> Option<&Plan> {
        self.selection.as_ref().map(Selection::selected)
    }

    pub fn configure(
        &mut self,
        config: &Av2FrameConfig,
        layer: Option<String>,
        frozen: bool,
    ) -> Mp4AdapterResult<bool> {
        if let Some(plan) = self.selected() {
            plan.target.projected()?;
            if !matches!(self.clock, display::Clock::Empty)
                && (display::timing(&plan.expected) != display::timing(config)
                    || plan.expected.sequence().header().xlayer_id()
                        != config.sequence().header().xlayer_id())
            {
                return Err(Mp4AdapterError::VideoConfigurationChanged);
            }
        }
        display::validate_config(config)?;
        let presentation = av2::Presentation::from_config(config)?;
        if let Some(p) = self.selected()
            && p.expected.same_coding_parameters(config)
            && p.expected.same_external_parameters(config)
            && display::timing(&p.expected) == display::timing(config)
            && p.presentation == presentation
        {
            return Ok(false);
        }
        let seq = &config.syntax().prefix;
        // §3.2.2.2: MFH records must stay in the sample for both entries.
        let binding = match self.kind {
            Av2SampleEntryKind::Av02 => projection::out_of_band(
                config,
                &[],
                self.selection.as_ref().map(|s| &s.base.binding),
            )?,
            Av2SampleEntryKind::Au02 => {
                let x = config.sequence().header().xlayer_id();
                av2::transport_obu(config.sequence(), x)?;
                for (_, obu) in config.external_parameters() {
                    av2::transport_obu(obu, x)?;
                }
                Arc::new(
                    InBandAv2CodecConfigurationBox {
                        max_profile_idc: seq.seq_profile_idc,
                        max_level_idx: seq.seq_level_idx,
                        max_tier: seq.seq_tier,
                    }
                    .into(),
                )
            }
        };
        av2::validate_transport_description(&binding)?;
        let chroma = presentation
            .chroma
            .map(|position| PixelSubsampling::for_av2_chroma(seq.chroma_format_idc, position))
            .transpose()?;
        let channels = [
            PixelChannelId::FirstColour,
            PixelChannelId::SecondColour,
            PixelChannelId::ThirdColour,
        ];
        let count = if seq.chroma_format_idc == Av2ChromaFormat::Monochrome {
            1
        } else {
            3
        };
        let pixels = Av2PixelInformationBox::try_new(
            seq.bit_depth_idc,
            channels[..count]
                .iter()
                .map(|&channel_idc| Av2PixelChannel {
                    channel_idc,
                    subsampling: if channel_idc == PixelChannelId::FirstColour {
                        None
                    } else {
                        chroma
                    },
                    channel_label: None,
                })
                .collect(),
        )?;
        if let Some(selection) = self.selection.as_mut()
            && selection.base.binding == binding
            && selection.base.presentation == presentation
            && selection.base.target.projected()? == &pixels
        {
            selection.base.expected = config.clone();
            selection.candidate = None;
            return Ok(true);
        }
        if frozen {
            return Err(Mp4AdapterError::VideoConfigurationChanged);
        }
        let next = Plan {
            layer,
            expected: config.clone(),
            binding,
            presentation,
            target: Target::Projected(pixels),
            active: None,
        };
        match &mut self.selection {
            Some(selection) if selection.base.active.is_some() => {
                selection.candidate = Some(Box::new(next));
            }
            _ => self.selection = Some(Selection::new(next)),
        }
        Ok(true)
    }

    fn current(&self) -> Mp4AdapterResult<&Plan> {
        self.selected().ok_or_else(|| {
            Mp4AdapterError::UnsupportedCodec(
                "AV2 sample requires an active video configuration".into(),
            )
        })
    }

    pub(super) fn file_monotonic(&self) -> Mp4AdapterResult<bool> {
        // Plan::finish has matched the activated sequence to this config.
        // An au2C or an individual zero offset cannot establish its mode.
        Ok(self
            .current()?
            .expected
            .syntax()
            .prefix
            .monotonic_output_order_flag)
    }

    pub(super) fn check_file_samples(&self) -> Mp4AdapterResult<()> {
        if self.configured() && matches!(self.clock, display::Clock::Empty) {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 initialization has no video sample".into(),
            ));
        }
        Ok(())
    }

    pub fn prepare(
        &self,
        unit: &Av2TemporalUnit,
        info: &VideoFrameInfo,
        current: Option<&MuxVideoConfig>,
    ) -> Mp4AdapterResult<Prepared> {
        let plan = self.current()?;
        plan.target.projected()?;
        let activated = av2::av2_transport_config(unit)?;
        plan.validate_input(activated)?;
        // Reassembling the surviving records would otherwise make a lost
        // reference frame (or an unrelated branch) look contiguous.
        if !unit.is_closed_random_access()
            && let Some(source) = plan.active.as_ref().and_then(|last| last.source.as_ref())
            && !unit.follows(source)
        {
            return Err(Mp4AdapterError::Av2Discontinuity);
        }
        let (clock, duration_ns) = self.clock.prepare(activated, unit, info.timestamp)?;
        // A preflight can stop here, before a fragment translates this
        // track to the common origin and checks the translated endpoint.
        super::timing::VideoDuration::checked(info.timestamp.dts(), duration_ns)?;
        let records = projection::project(unit, self.kind)?;
        let binding = if self.kind == Av2SampleEntryKind::Av02 && unit.is_closed_random_access() {
            projection::out_of_band(activated, &records, Some(plan.binding()))?
        } else {
            plan.binding().clone()
        };
        let mut stream = plan.candidate(&binding)?;
        let (sample, repeated) = projection::sample(
            records,
            &binding,
            &stream.assembler,
            unit.is_closed_random_access(),
        )?;
        let payload = sample.encode_to_bytes()?;
        let projected = stream.assemble(sample)?;
        if let Some(repeated) = repeated {
            av2::verify_optional_copies(
                &repeated.unit,
                &projected,
                &repeated.state,
                &stream.assembler,
            )?;
        }
        av2::verify_projection(unit, &projected)?;
        let continuation = Continuation {
            decoder: Decoder {
                stream,
                source: Some(unit.position()),
                binding,
                presentation: plan.presentation_for(&projected)?,
            },
            clock,
            duration_ns,
        };
        plan.finish(projected, continuation, payload, info, current)
    }

    /// A raw remux sample already has the MP4 representation. Never repair
    /// a missing in-band header or strip a forbidden delimiter from it.
    pub fn prepare_raw(
        &self,
        config: &Av2FrameConfig,
        payload: Bytes,
        clock: SampleClock,
        info: &VideoFrameInfo,
        current: Option<&MuxVideoConfig>,
    ) -> Mp4AdapterResult<Prepared> {
        let plan = self.current()?;
        plan.validate_input(config)?;
        // A physical sample has no CI. Never attach a caller's unrelated
        // bitstream timing declaration to a raw container copy.
        if display::timing(config).is_some() {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        let binding = match &plan.target {
            Target::Projected(_) => plan.binding(),
            Target::Source(_) => &plan.binding,
        };
        let mut stream = plan.candidate(binding)?;
        let unit = match &plan.target {
            Target::Projected(_) => stream.decode(binding, 0, payload.clone())?,
            Target::Source(source) => av2::decode(
                &mut stream.assembler,
                binding,
                source.entry.pixels(),
                0,
                payload.clone(),
            )?,
        };
        // The remuxer can receive rebased or rounded nanoseconds. Neither
        // can establish that the original ctts/trun offset was zero.
        av2::validate_av2_sample_clock(&unit, clock)?;
        if binding.kind() == Av2SampleEntryKind::Au02 {
            projection::check_in_band_copy(&unit, config)?;
        }
        let (unit, presentation) = match &plan.target {
            Target::Projected(_) => {
                let presentation = plan.presentation_for(&unit)?;
                (unit, presentation)
            }
            Target::Source(source) => {
                let changed = plan.binding_changed(binding);
                (
                    source.entry.apply(unit, config, changed)?,
                    plan.presentation,
                )
            }
        };
        let continuation = Continuation {
            decoder: Decoder {
                stream,
                source: None,
                binding: binding.clone(),
                presentation,
            },
            clock: display::Clock::Samples,
            duration_ns: info.timestamp.decode_duration_ns(),
        };
        plan.finish(unit, continuation, payload, info, current)
    }

    pub fn commit(&mut self, continuation: Continuation) {
        self.clock = continuation.clock;
        self.selection
            .as_mut()
            .expect("prepared AV2 track")
            .commit(continuation.decoder);
    }
}

impl Plan {
    fn validate_input(&self, config: &Av2FrameConfig) -> Mp4AdapterResult<()> {
        if matches!(self.target, Target::Source(_)) {
            if !self.expected.same_decoder_config(config)
                || config.multi_frame_is_external()
                || config.content_obu().is_some()
                || (self.binding.in_band().is_some() && config.sequence_is_external())
            {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            return Ok(());
        }
        if !self.expected.same_coding_parameters(config)
            || !self.expected.same_external_parameters(config)
            || display::timing(&self.expected) != display::timing(config)
            || self.presentation != av2::Presentation::from_config(config)?
        {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        Ok(())
    }

    fn binding(&self) -> &Arc<Av2CodecConfiguration> {
        self.active.as_ref().map_or(&self.binding, |c| &c.binding)
    }

    fn binding_changed(&self, binding: &Arc<Av2CodecConfiguration>) -> bool {
        self.active
            .as_ref()
            .is_none_or(|p| !Arc::ptr_eq(binding, &p.binding))
    }

    fn presentation_for(&self, unit: &Av2TemporalUnit) -> Mp4AdapterResult<av2::Presentation> {
        if !unit.is_closed_random_access()
            && let Some(active) = &self.active
        {
            return active.presentation.resolved(unit, true);
        }
        self.presentation
            .resolved(unit, self.expected.color().is_some())
    }

    fn candidate(
        &self,
        binding: &Arc<Av2CodecConfiguration>,
    ) -> Mp4AdapterResult<av2::TransportDecoder> {
        match self.active.as_ref() {
            Some(active) if Arc::ptr_eq(binding, &active.binding) => Ok(active.stream.clone()),
            _ => av2::TransportDecoder::new(binding, 0),
        }
    }

    fn finish(
        &self,
        unit: Av2TemporalUnit,
        mut continuation: Continuation,
        payload: Bytes,
        info: &VideoFrameInfo,
        current: Option<&MuxVideoConfig>,
    ) -> Mp4AdapterResult<Prepared> {
        // The input presentation was checked against the frozen plan before
        // projection. CI never appears in the reconstructed physical sample.
        if !self.expected.same_coding_parameters(av2::active(&unit)?) {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        // Check the timestamp to be written before quantization or
        // publishing any change to the active description and history.
        av2::validate_av2_frame_timestamp(&unit, info.timestamp)?;
        let is_sync = info.frame_type == FrameType::KeyFrame;
        if unit.is_closed_random_access() != is_sync {
            return Err(Mp4AdapterError::Av2SyncMismatch);
        }
        let decoder = &mut continuation.decoder;
        if let Target::Source(source) = &self.target {
            let changed = self.binding_changed(&decoder.binding);
            return Ok(Prepared {
                payload,
                description: source
                    .entry
                    .description(&unit, changed, self.layer.as_deref())?,
                continuation,
            });
        }
        let previous = current.and_then(|v| match &v.entry {
            SampleEntry::Av2 { visual, .. } => {
                Some((u32::from(visual.width), u32::from(visual.height)))
            }
            _ => None,
        });
        // A sparse TU may contain only a smaller embedded layer.
        // Keep the common sequence bounds in this sample description.
        let seq = &self.expected.syntax().prefix;
        let size = if seq.max_mlayer_id != 0 {
            Some((seq.max_frame_width(), seq.max_frame_height()))
        } else {
            unit.display_size()
        };
        let changed = self.active.as_ref().is_none_or(|prior| {
            !Arc::ptr_eq(&prior.binding, &decoder.binding)
                || prior.presentation != decoder.presentation
        });
        let description = if changed || (size.is_some() && size != previous) {
            if !is_sync {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "starting an AV2 sample description requires a closed random access point"
                        .into(),
                ));
            }
            let (width, height) = size.ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "AV2 display dimensions require decoder state".into(),
                )
            })?;
            // A new stsd slot starts a fresh parameter bank and direct
            // layer binding even when au2C limits have not changed.
            if !self.binding_changed(&decoder.binding) {
                let mut fresh = av2::TransportDecoder::new(&decoder.binding, 0)?;
                let first = fresh.decode(&decoder.binding, 0, payload.clone())?;
                av2::verify_projection(&unit, &first)?;
                decoder.stream = fresh;
            }
            Some(self.description(width, height, decoder)?)
        } else {
            None
        };
        decoder
            .stream
            .check_direct(&unit, Some(self.target.projected()?))?;
        Ok(Prepared {
            payload,
            description,
            continuation,
        })
    }

    fn description(
        &self,
        width: u32,
        height: u32,
        continuation: &Decoder,
    ) -> Mp4AdapterResult<MuxVideoConfig> {
        let dimension = |n| {
            u16::try_from(n).map_err(|_| {
                Mp4AdapterError::InvalidSampleTable("AV2 display dimension exceeds u16".into())
            })
        };
        let visual_ext = VisualSampleExtensions {
            colr: Some(continuation.presentation.colr()),
            ..Default::default()
        };
        let pixels = self.target.projected()?;
        continuation.binding.check_pixi(Some(pixels), &visual_ext)?;
        Ok(MuxVideoConfig {
            codec: VideoCodecCommon::AV2,
            entry: SampleEntry::Av2 {
                visual: VisualSampleEntryHeader::new(dimension(width)?, dimension(height)?),
                config: (*continuation.binding).clone(),
                pixi: Some(pixels.clone()),
                additional_colr: Vec::new(),
                pasp: self.presentation.pasp,
                btrt: None,
                visual_ext,
            },
            width,
            height,
            selected_layer: self.layer.clone(),
            cenc_params: None,
        })
    }
}
