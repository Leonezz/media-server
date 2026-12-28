//! Validate the indexed VPx and AV1 pictures of a replay. A whole-sample
//! decoder receives the original bytes. Frame-unit backends also need
//! entry-point sequence OBUs and exact boundaries for each hidden picture.
use analyzer_core::{
    AnalysisSession, FrameId, SubUnitKind,
    presentation::{ActionKind, ConfigurationId, DecodeAction, DisplayEventId, PictureId},
};
use analyzer_inputs::{Vp9PictureFormat, indexed_vp9_picture, ingest::av1, units};
use analyzer_playback::{MAX_ANALYSIS_RECORDS, PlaneLayout};
use bytes::{Bytes, BytesMut};
use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    obu::{Av1ObuStream, Av1ObuType},
    seq::{Av1BitDepth, Av1Profile},
};
use codec_vp9::{
    config::{VpBitDepth, VpCodec, VpCodecConfigurationRecord},
    header::{Vp9ColorSpace, Vp9Profile},
};
use wire_codec::cicp::CicpMatrixCoefficients;

use super::{
    Description, Initialization, MAX_SAMPLE, Request, RequiredOutput, Sample, Submission,
    description::MAX_ENTRY, valid_size,
};

/// Only layouts for which the display backend can preserve native precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameProfile {
    Vp8,
    Vp9Profile0,
    Vp9Profile2Ten,
    Vp9Profile2Twelve,
    Av1Main8,
    Av1Main10,
}

impl FrameProfile {
    pub fn depth(self) -> u8 {
        match self {
            Self::Vp8 | Self::Vp9Profile0 | Self::Av1Main8 => 8,
            Self::Vp9Profile2Ten | Self::Av1Main10 => 10,
            Self::Vp9Profile2Twelve => 12,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Framed420 {
    pub profile: FrameProfile,
    pub size: [u32; 2],
}

/// A hidden frame establishes references but has no presentation timestamp
/// of its own. A redisplay is identified by the trigger, never the producer.
#[non_exhaustive]
pub struct FrameSample {
    pub sample: Sample,
    pub display: Option<DisplayEventId>,
}

/// A split-frame backend has to insert an out-of-band sequence once.
/// Whole-sample decoders already receive the validated codec record.
pub(super) enum SequenceStart {
    Original,
    Insert { offset: usize, obus: Bytes },
}

impl SequenceStart {
    // Charge the prefix exactly once, against both the first emitted
    // frame unit and the replay, before joining any cross-chunk input.
    fn prepare(
        offset: usize,
        obus: Bytes,
        first_len: usize,
        remaining: &mut usize,
    ) -> Option<Self> {
        if offset > first_len || obus.len().checked_add(first_len)? > MAX_SAMPLE {
            return None;
        }
        *remaining = remaining.checked_sub(obus.len())?;
        Some(Self::Insert { offset, obus })
    }

    fn insert(self, sample: &mut Bytes) -> Option<()> {
        let Self::Insert { offset, obus } = self else {
            return Some(());
        };
        let len = obus.len().checked_add(sample.len())?;
        if len > MAX_SAMPLE || offset > sample.len() {
            return None;
        }
        let mut bytes = BytesMut::with_capacity(len);
        bytes.extend_from_slice(&sample[..offset]);
        bytes.extend_from_slice(&obus);
        bytes.extend_from_slice(&sample[offset..]);
        *sample = bytes.freeze();
        Some(())
    }
}

fn unscaled_size(decoded: [usize; 2], render: [usize; 2]) -> Option<[u16; 2]> {
    let [w, h] = decoded;
    let [width, height]: [u16; 2] = [w.try_into().ok()?, h.try_into().ok()?];
    (render == decoded && valid_size(width.into(), height.into())).then_some([width, height])
}

fn av1_size(session: &AnalysisSession, picture: PictureId) -> Option<[u16; 2]> {
    let size = av1::picture_size(session, picture)?;
    unscaled_size(size.decoded, size.render)
}

pub(super) fn vp9_output(format: Vp9PictureFormat) -> Option<RequiredOutput> {
    let color = format.color?;
    // VP9 sRGB uses identity-matrix GBR. Identical plane sizes do
    // not make it interchangeable with a YUV 4:4:4 surface.
    if color.color_space == Vp9ColorSpace::Srgb {
        return None;
    }
    let size = format.size?;
    Some(RequiredOutput::CodedYuv {
        size: unscaled_size(
            size.coded.map(|n| n.get() as usize),
            size.render.map(|n| n.get() as usize),
        )?,
        sampling: PlaneLayout::from_subsampling(false, color.subsampling_x, color.subsampling_y),
        depth: color.bit_depth.as_u8(),
    })
}

fn vp9_matches_config(format: Vp9PictureFormat, config: &VpCodecConfigurationRecord) -> bool {
    config.matrix_coefficients != CicpMatrixCoefficients::Identity
        && format.profile.as_u8() == config.profile.as_u8()
        && format.color.is_some_and(|color| {
            color.bit_depth == config.bit_depth
                && color.matches_vpcc_sampling(config.chroma_subsampling)
        })
}

pub(super) fn av1_target(
    session: &AnalysisSession,
    id: FrameId,
) -> Option<(Initialization, RequiredOutput)> {
    let graph = session.presentation();
    let picture = graph.displays_for_record(id).next()?.target.ok()?;
    let producer = graph.action(graph.picture(picture)?.producer)?;
    let config = producer.configuration?;
    let sequence = av1::sequence(session, config)?;
    // Both backends submit every OBU and leave the decoder at its default
    // operating point. A single retained display does not prove equivalence.
    if let Some(point) = av1::selected_operating_point(session, producer.track)
        && (point != av1::Av1OperatingPointIndex::FIRST
            || sequence.select_operating_point(point).ok()?.idc != av1::Av1OperatingPointIdc::ALL)
    {
        return None;
    }
    let color = sequence.color_config;
    Some((
        Initialization::Av1(config),
        RequiredOutput::CodedYuv {
            size: av1_size(session, picture)?,
            sampling: PlaneLayout::from_subsampling(
                color.mono_chrome,
                color.subsampling_x,
                color.subsampling_y,
            ),
            depth: color.bit_depth.as_u8(),
        },
    ))
}

impl Request<'_> {
    fn codec_record(&self) -> Option<Bytes> {
        match &self.description {
            Description::Private { data, .. } => Some(data.clone()),
            Description::Iso(_) => {
                let config = self.session.frame(self.key.binding.configuration?)?;
                self.session.sample_bytes(config, MAX_ENTRY).ok()
            }
            Description::Bare { .. } | Description::Parameters(_) => None,
        }
    }

    fn vp9_anchor(&self) -> Option<Vp9PictureFormat> {
        Vp9PictureFormat::from_keyframe(self.session, self.anchor)
    }

    pub(super) fn check_vp9_start(&self) -> Option<()> {
        let anchor = self.vp9_anchor()?;
        let config =
            VpCodecConfigurationRecord::decode_vpcc_flexible(&self.codec_record()?, VpCodec::Vp9)
                .ok()?;
        vp9_matches_config(anchor, &config).then_some(())
    }

    pub(super) fn av1_start(
        &self,
        config: ConfigurationId,
        submission: Submission,
        remaining: &mut usize,
    ) -> Option<SequenceStart> {
        let sequence = av1::sequence(self.session, config)?;
        let record = Av1CodecConfigurationRecord::decode_checked(self.codec_record()?).ok()?;
        record.validate_sequence(sequence).ok()?;
        // AV1-ISOBMFF §2.3.3 allows more than the recommended
        // sequence/metadata subset. Never inject unindexed frame actions
        // or temporal boundaries into the device's first frame unit.
        let mut supported = true;
        let obus = Av1ObuStream::visit(record.config_obus.clone(), |_, obu| {
            supported &= matches!(
                obu.header.obu_type,
                Av1ObuType::SequenceHeader | Av1ObuType::Metadata
            );
        })
        .ok()?;
        if !supported {
            return None;
        }
        // An in-band header must precede the first picture. When only
        // av1C supplies it, keep a leading temporal delimiter first.
        let key = self.session.frame(self.anchor)?;
        let mut actions = self.frame_actions(self.anchor);
        let picture = actions.next()?;
        let first = self.session.sub_unit(*picture.units.first()?)?;
        let active = self.session.presentation().configuration(config)?;
        let switching_selection = active.record == self.anchor
            && av1::selected_operating_point(self.session, key.track_id).is_some();
        let mut offset = 0;
        for &id in &key.sub_units {
            let unit = self.session.sub_unit(id)?;
            if unit.byte_range.start >= first.byte_range.start {
                break;
            }
            let SubUnitKind::Tagged {
                schema: units::AV1_OBU,
                code,
            } = unit.kind
            else {
                continue;
            };
            if code == Av1ObuType::SequenceHeader.as_u8() {
                // A leading repeat of the *previous* sequence may have
                // produced no Configure action. The active replacement
                // must still be the first sequence header in this sample.
                if active.record == self.anchor && active.units.first() != Some(&id) {
                    return None;
                }
                return Some(SequenceStart::Original);
            }
            if code == Av1ObuType::TemporalDelimiter.as_u8() {
                offset = unit.byte_range.end.checked_sub(key.payload_range.start)?;
            } else if switching_selection {
                // This prefix belongs to the previous operating point. It
                // may contain excluded pictures absent from the new graph.
                return None;
            }
        }
        // Reusing a stale sequence after an in-band change is unsafe,
        // even when the fixed av1C profile and level still match.
        if obus.info.sequence_header.as_ref()? != sequence {
            return None;
        }
        if submission == Submission::WholeSamples {
            return Some(SequenceStart::Original);
        }
        let first_len = if actions.next().is_some() {
            let last = self.session.sub_unit(*picture.units.last()?)?;
            last.byte_range.end.checked_sub(key.payload_range.start)?
        } else {
            key.payload_range.len()
        };
        SequenceStart::prepare(offset, record.config_obus, first_len, remaining)
    }

    fn av1_layout(&self, config: ConfigurationId) -> Option<Framed420> {
        let sequence = av1::sequence(self.session, config)?;
        let color = sequence.color_config;
        if sequence.seq_profile != Av1Profile::Main
            || color.mono_chrome
            || !color.subsampling_x
            || !color.subsampling_y
            || sequence.film_grain_params_present
        {
            return None;
        }
        let profile = match color.bit_depth {
            Av1BitDepth::Bit8 => FrameProfile::Av1Main8,
            Av1BitDepth::Bit10 => FrameProfile::Av1Main10,
            Av1BitDepth::Bit12 => return None,
        };
        let RequiredOutput::CodedYuv { size, .. } = self.required_output() else {
            return None;
        };
        let maximum = [
            sequence.max_frame_width.get(),
            sequence.max_frame_height.get(),
        ];
        (size.map(u32::from) == maximum).then_some(Framed420 {
            profile,
            size: maximum,
        })
    }

    pub(super) fn check_framed_record(
        &self,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<()> {
        let sequence = match self.key.initialization {
            Initialization::Av1(config) => Some(config),
            _ if &self.key.format == b"vp09" => None,
            _ => return None,
        };
        let RequiredOutput::CodedYuv { size, .. } = self.required_output() else {
            return None;
        };
        // Only AV1 can carry a sequence change here, before the first
        // picture of the anchor. Never submit an unexpected Configure
        // action, even after the last visible picture.
        let mut actions = self
            .session
            .presentation()
            .actions_for_record(id)
            .peekable();
        if let ActionKind::Configure(next) = actions.peek()?.kind {
            if id != self.anchor || Some(next) != sequence {
                return None;
            }
            actions.next();
        }
        actions.peek()?;
        let mut displayed = false;
        for action in actions {
            if cancelled()
                || (action.display.is_some() && displayed)
                || self.session.action_last_record(action.id)? != id
            {
                return None;
            }
            let picture = self.replay_picture(action)?;
            if let Some(config) = sequence {
                if action.configuration != Some(config) || av1_size(self.session, picture)? != size
                {
                    return None;
                }
            } else {
                let format = indexed_vp9_picture(self.session, picture)?;
                if vp9_output(format)? != self.required_output() {
                    return None;
                }
            }
            displayed |= action.display.is_some();
        }
        Some(())
    }

    fn frame_actions(&self, id: FrameId) -> impl Iterator<Item = &DecodeAction> {
        self.session
            .presentation()
            .actions_for_record(id)
            .filter(|action| !matches!(action.kind, ActionKind::Configure(_)))
    }

    fn replay_picture(&self, action: &DecodeAction) -> Option<PictureId> {
        let graph = self.session.presentation();
        let picture = match action.kind {
            ActionKind::Reconstruct(id) => graph.picture(id)?,
            ActionKind::ShowExisting { .. } => {
                let event = graph.display(action.display?)?;
                graph.picture(event.target.ok()?)?
            }
            _ => return None,
        };
        let producer = graph.action(picture.producer)?;
        (producer.track == action.track
            && producer.record >= self.anchor
            && producer.id.0 <= action.id.0
            && producer.configuration == action.configuration
            && !picture.layer.is_some_and(|layer| layer.spatial != 0))
        .then_some(picture.id)
    }

    /// VP9 superframe indexes are not part of any coded frame. AV1
    /// delimiters and metadata stay with the next picture, and the final
    /// frame unit includes any trailing OBUs.
    fn frame_end(
        &self,
        layout: Framed420,
        sample: &Sample,
        action: &DecodeAction,
        offset: usize,
        final_action: bool,
    ) -> Option<usize> {
        let base = self.session.frame(sample.id)?.payload_range.start;
        let first = self.session.sub_unit(*action.units.first()?)?;
        let last = self.session.sub_unit(*action.units.last()?)?;
        let start = first.byte_range.start.checked_sub(base)?;
        let end = last.byte_range.end.checked_sub(base)?;
        if first.frame_id != sample.id
            || last.frame_id != sample.id
            || start < offset
            || start >= end
            || end > sample.bytes.len()
        {
            return None;
        }
        match layout.profile {
            FrameProfile::Vp8 => (first.kind == units::VP8_FRAME
                && start == 0
                && end == sample.bytes.len()
                && final_action)
                .then_some(end),
            FrameProfile::Vp9Profile0
            | FrameProfile::Vp9Profile2Ten
            | FrameProfile::Vp9Profile2Twelve => {
                (start == offset && first.kind == units::VP9_FRAME && action.units.len() == 1)
                    .then_some(end)
            }
            FrameProfile::Av1Main8 | FrameProfile::Av1Main10 => Some(if final_action {
                sample.bytes.len()
            } else {
                end
            }),
        }
    }

    /// One bounded cold replay, split at indexed actions before opening a device.
    pub fn framed_batch_420(
        &self,
        following: usize,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<(Framed420, Vec<FrameSample>)> {
        // Reject layouts known to be unsupported before reading the GOP.
        let layout = match &self.key.format {
            b"vp08" => {
                let Description::Bare { width, height } = self.description else {
                    return None;
                };
                Framed420 {
                    profile: FrameProfile::Vp8,
                    size: [width as u32, height as u32],
                }
            }
            b"vp09" => Framed420::vp9(self.vp9_anchor()?)?,
            b"av01" => {
                let Initialization::Av1(config) = self.key.initialization else {
                    return None;
                };
                self.av1_layout(config)?
            }
            _ => return None,
        };
        let (samples, sequence) =
            self.batch_with_sequence(Submission::FrameUnits, following, cancelled)?;
        let first = samples.first()?;
        let configuration = self.frame_actions(first.id).next()?.configuration;
        let [w, h] = layout.size;
        if !valid_size(w.try_into().ok()?, h.try_into().ok()?) {
            return None;
        }
        let mut frames = Vec::with_capacity(samples.len());
        'records: for sample in samples {
            let id = sample.id;
            let checkpoint = frames.len();
            let mut actions = self.frame_actions(id).peekable();
            let mut offset = 0;
            let mut displayed = false;
            while let Some(action) = actions.next() {
                if cancelled() {
                    return None;
                }
                let last = actions.peek().is_none();
                if frames.len() >= MAX_ANALYSIS_RECORDS
                    || action.configuration != configuration
                    || (action.display.is_some() && displayed)
                    || self.replay_picture(action).is_none()
                {
                    break;
                }
                let Some(end) = self.frame_end(layout, &sample, action, offset, last) else {
                    break;
                };
                displayed |= action.display.is_some();
                let bytes = sample.bytes.slice(offset..end);
                frames.push(FrameSample {
                    sample: Sample { bytes, ..sample },
                    display: action.display,
                });
                offset = end;
                if last && (displayed || id < self.target) {
                    continue 'records;
                }
            }
            // Commit a complete record or none of it, even if it began
            // with several valid hidden frames. Prefetch is optional.
            if id <= self.target {
                return None;
            }
            frames.truncate(checkpoint);
            break;
        }
        if cancelled() {
            return None;
        }
        sequence.insert(&mut frames.first_mut()?.sample.bytes)?;
        (!cancelled()).then_some((layout, frames))
    }
}

impl Framed420 {
    fn vp9(format: Vp9PictureFormat) -> Option<Self> {
        let RequiredOutput::CodedYuv {
            size,
            sampling: PlaneLayout::Yuv420,
            ..
        } = vp9_output(format)?
        else {
            return None;
        };
        let profile = match (format.profile, format.color?.bit_depth) {
            (Vp9Profile::Profile0, VpBitDepth::Bit8) => FrameProfile::Vp9Profile0,
            (Vp9Profile::Profile2, VpBitDepth::Bit10) => FrameProfile::Vp9Profile2Ten,
            (Vp9Profile::Profile2, VpBitDepth::Bit12) => FrameProfile::Vp9Profile2Twelve,
            _ => return None,
        };
        Some(Self {
            profile,
            size: size.map(u32::from),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::Inputs;
    use codec_vp9::{
        config::vpcc_from_vp9_intra_info,
        header::{Vp9FrameHeader, Vp9FrameHeaderKind},
    };

    #[test]
    fn av1_prefix_is_reserved_before_reading_and_never_partially_charged() {
        use crate::MAX_REPLAY_BYTES;
        let obus = Bytes::from_static(&[0x0a, 1, 0x80]);
        let mut left = MAX_REPLAY_BYTES;
        for (offset, len) in [(0, MAX_SAMPLE), (0, usize::MAX), (12, 11)] {
            assert!(SequenceStart::prepare(offset, obus.clone(), len, &mut left).is_none());
            assert_eq!(left, MAX_REPLAY_BYTES);
        }
        let mut small = obus.len() - 1;
        assert!(SequenceStart::prepare(0, obus.clone(), 1, &mut small).is_none());
        assert_eq!(small, obus.len() - 1);
        assert!(
            SequenceStart::prepare(2, obus.clone(), MAX_SAMPLE - obus.len(), &mut left).is_some()
        );
        assert_eq!(left, MAX_REPLAY_BYTES - obus.len());
    }

    #[test]
    fn vp9_profile_two_requires_a_stable_depth_from_configuration_through_hidden_updates() {
        let ivf = include_bytes!("../../decode/tests/vp9-12.ivf").as_slice();
        let session = Inputs::from_bytes("ref.ivf", ivf.into(), None).unwrap();
        let mut key =
            Vp9FrameHeader::inspect(&ivf[session.frames[0].payload_range.clone()]).unwrap();
        let mut format = indexed_vp9_picture(&session, PictureId(0)).unwrap();
        for (depth, changed) in [
            (VpBitDepth::Bit12, VpBitDepth::Bit10),
            (VpBitDepth::Bit10, VpBitDepth::Bit12),
        ] {
            let Vp9FrameHeaderKind::KeyFrame { ref mut info, .. } = key.kind else {
                panic!("expected a Profile 2 key frame");
            };
            info.color_config.bit_depth = depth;
            let mut config = vpcc_from_vp9_intra_info(key.profile, info, None).unwrap();
            format.color = Some(info.color_config);
            assert!(vp9_matches_config(format, &config));
            let layout = Framed420::vp9(format).unwrap();
            assert_eq!(layout.profile.depth(), depth.as_u8());
            config.bit_depth = changed;
            assert!(!vp9_matches_config(format, &config));

            let output = vp9_output(format).unwrap();
            format.color.as_mut().unwrap().bit_depth = changed;
            assert_ne!(vp9_output(format).unwrap(), output);
        }
    }
}
