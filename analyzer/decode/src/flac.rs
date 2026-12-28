//! One MP4 sample is one independently reconstructible FLAC frame.
//! Only ingest has enough context to prove the position of a short block.
use std::sync::Arc;

use analyzer_core::{AnalysisSession, FrameId, InspectView, SubUnit};
use analyzer_inputs::{Movie, MovieInventory, codecs::FLAC_ID, ingest::mp4::FlacConfig, units};
use analyzer_playback::{
    AudioChannels, AudioDecoder, AudioProbe, AudioPurpose, AudioRegion, AudioSampleCodes,
    AudioSampleKind, AudioSampleRun, AudioSharing, AudioSynthesis, ChannelLayout, DecodeError,
    DecodeResult, DecodedAudioChunk, FrameError, IntegerPcm, Speaker,
};
use codec_flac::{
    ChannelAssignment, Frame, IndexedFrame, ResidualCoding, SampleField, SampleIndex, Samples,
    Speaker as Coded,
};
use wire_codec::{
    DEFAULT_MAX_WIRE_FRAME_LEN, DEFAULT_TABLE_INLINE_LIMIT, InspectFocus, InspectLabel,
    InspectOptions, WireDecodeWith, WireInspectWith,
};

use crate::{
    audio::{self, Access, check},
    errors::AudioIssue,
};

#[derive(Default)]
pub struct FlacDecoder;

impl AudioDecoder for FlacDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        purpose: AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        let record = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        let mut run = || -> Result<_, AudioIssue> {
            check(cancelled)?;
            let access = Access::new(session, record, FLAC_ID)?;
            if session.format != analyzer_inputs::formats::MP4 {
                return Err(AudioIssue::Unsupported(
                    "FLAC decoding requires an MP4 sample description",
                ));
            }
            let raw = access.bounded_bytes(DEFAULT_MAX_WIRE_FRAME_LEN)?;
            let config = config(session, id)?;
            let native = session.mp4_flac_sample(id).ok_or(AudioIssue::Unsupported(
                "The FLAC sample boundary has not been confirmed",
            ))?;
            let (frame, index) = if purpose == AudioPurpose::Analysis {
                let (frame, index) =
                    IndexedFrame::decode_with_exact(raw, config.stream_info())?.into_parts();
                (frame, Some(index))
            } else {
                (Frame::decode_with_exact(raw, config.stream_info())?, None)
            };
            check(cancelled)?;
            let range = frame.sample_range(native.boundary())?;
            if range != native.samples() {
                return Err(AudioIssue::Configuration);
            }
            let layout = layout(config.layout());
            let pcm = IntegerPcm::try_new(
                range,
                &layout,
                config.format().bits_per_sample(),
                frame.decode_pcm(native.boundary())?,
            )?;
            check(cancelled)?;
            let samples = pcm.normalized();
            let probe = index
                .map(|index| probe(&access, &frame, &index, pcm).map(Arc::new))
                .transpose()?;
            Ok(DecodedAudioChunk {
                sample_rate: config.format().sample_rate().get(),
                layout,
                samples,
                probe,
                gaps: Vec::new(),
            })
        };
        run().map_err(|issue| issue.at(record, "flac.decode"))
    }
}

fn config(session: &AnalysisSession, id: FrameId) -> Result<&FlacConfig, AudioIssue> {
    session
        .mp4_description(id)
        .and_then(|d| d.flac_config())
        .ok_or(AudioIssue::MissingHeader)
}

// The frame has no inter-packet prediction. A damaged frame or an
// unconfirmed short block can still expose its verified syntax prefix.
pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        FLAC_ID,
        DEFAULT_MAX_WIRE_FRAME_LEN,
        focus.clone(),
        cancelled,
        |_, bytes, _| {
            if unit.kind != units::FLAC_FRAME {
                return Err(AudioIssue::InvalidUnit);
            }
            let info = config(session, unit.frame_id)?.stream_info();
            let mut options = InspectOptions::new();
            if let Some(target) = &focus {
                if matches!(target, InspectFocus::Group { .. }) {
                    return Err(AudioIssue::InvalidUnit);
                }
                options = options.with_table_page(target, DEFAULT_TABLE_INLINE_LIMIT);
            }
            let report = Frame::inspect_bytes_with_options(bytes, info, options);
            Ok((
                report.tree,
                report
                    .parsed
                    .err()
                    .map(|err| AudioIssue::from(err).inspection_message()),
            ))
        },
    )
}

fn layout(order: &[Coded]) -> ChannelLayout {
    let speakers: Vec<_> = order
        .iter()
        .enumerate()
        .map(|(index, speaker)| match speaker {
            Coded::Mono => Speaker::Mono,
            Coded::Unassigned => Speaker::Discrete(index as u16),
            Coded::FrontLeft => Speaker::FrontLeft,
            Coded::FrontRight => Speaker::FrontRight,
            Coded::FrontCenter => Speaker::FrontCenter,
            Coded::Lfe => Speaker::Lfe,
            Coded::BackLeft => Speaker::BackLeft,
            Coded::BackRight => Speaker::BackRight,
            Coded::FrontLeftOfCenter => Speaker::FrontLeftOfCenter,
            Coded::FrontRightOfCenter => Speaker::FrontRightOfCenter,
            Coded::BackCenter => Speaker::BackCenter,
            Coded::SideLeft => Speaker::SideLeft,
            Coded::SideRight => Speaker::SideRight,
            Coded::TopCenter => Speaker::TopCenter,
            Coded::TopFrontLeft => Speaker::TopFrontLeft,
            Coded::TopFrontCenter => Speaker::TopFrontCenter,
            Coded::TopFrontRight => Speaker::TopFrontRight,
            Coded::TopBackLeft => Speaker::TopBackLeft,
            Coded::TopBackCenter => Speaker::TopBackCenter,
            Coded::TopBackRight => Speaker::TopBackRight,
        })
        .collect();
    ChannelLayout::new(speakers)
}

// RFC 9639 §§4.2 and 9.1.3. A side channel is L - R. The
// unmodified channel feeds both outputs when used as the reference.
fn routing(assignment: ChannelAssignment, index: usize) -> AudioChannels {
    match (assignment, index) {
        (ChannelAssignment::LeftSide, 0) | (ChannelAssignment::SideRight, 1) => {
            AudioChannels::routed([0, 1], AudioSharing::StereoDifference)
        }
        (ChannelAssignment::MidSide, _) => AudioChannels::routed([0, 1], AudioSharing::MidSide),
        _ => AudioChannels::Output(index),
    }
}

fn sample_kind(field: SampleField) -> AudioSampleKind {
    match field {
        SampleField::Constant => AudioSampleKind::Constant,
        SampleField::Verbatim => AudioSampleKind::Verbatim,
        SampleField::WarmUp => AudioSampleKind::WarmUp,
        SampleField::Residual(ResidualCoding::Rice(_)) => AudioSampleKind::RiceResidual,
        SampleField::Residual(ResidualCoding::Raw(0)) => AudioSampleKind::ImplicitZero,
        SampleField::Residual(ResidualCoding::Raw(_)) => AudioSampleKind::RawResidual,
    }
}

fn probe(
    access: &Access<'_>,
    frame: &Frame,
    codes: &SampleIndex,
    pcm: IntegerPcm,
) -> Result<AudioProbe, AudioIssue> {
    let header = frame.header();
    let assignment = header.channel_assignment();
    let count = usize::from(header.block_size());
    let mut regions = Vec::with_capacity(frame.subframes().len());
    for (index, subframe) in frame.subframes().iter().enumerate() {
        let mut fields = vec![("Wasted bits", subframe.wasted_bits().to_string())];
        let coding = match subframe.samples() {
            Samples::Constant(_) => "Constant",
            Samples::Verbatim(_) => "Verbatim",
            Samples::Predicted(prediction) => {
                fields.push(("Predictor order", prediction.warm_up().len().to_string()));
                fields.push((
                    "Residual partitions",
                    prediction.residual().partitions().len().to_string(),
                ));
                if prediction.linear().is_some() {
                    "LPC"
                } else {
                    "Fixed predictor"
                }
            }
        };
        let start =
            u32::try_from(subframe.bit_range().start).map_err(|_| AudioIssue::InvalidUnit)?;
        let sources = access.origins(subframe.bit_range())?;
        let runs = codes
            .codes(index)
            .ok_or(AudioIssue::InvalidUnit)?
            .iter()
            .map(|code| {
                let bits = code.bit_range();
                let lo = bits
                    .start
                    .checked_sub(start)
                    .ok_or(AudioIssue::InvalidUnit)?;
                let hi = bits.end.checked_sub(start).ok_or(AudioIssue::InvalidUnit)?;
                Ok(AudioSampleRun {
                    end_sample: code.end_sample().into(),
                    kind: sample_kind(code.field()),
                    bits: lo..hi,
                })
            })
            .collect::<Result<Vec<_>, AudioIssue>>()?;
        regions.push(AudioRegion {
            sample_codes: Some(AudioSampleCodes::try_new(runs, count, &sources)?),
            channels: routing(assignment, index),
            label: format!("FLAC subframe {index} · {coding}"),
            samples: 0..count,
            fields,
            sources,
            series: Vec::new(),
        });
    }
    let header_end = frame
        .subframes()
        .first()
        .ok_or(AudioIssue::InvalidUnit)?
        .bit_range()
        .start;
    Ok(AudioProbe {
        integer_pcm: Some(pcm),
        synthesis: Some(AudioSynthesis {
            transform: "Lossless integer reconstruction and channel assignment",
            history: "Each code supplies one input. The enclosing subframe includes predictor state and residuals. Channel mixing can use more than one subframe.",
        }),
        windows: Vec::new(),
        title: "FLAC",
        fields: vec![
            ("Block size", count.to_string()),
            (
                "Channel assignment",
                assignment
                    .inspect_label()
                    .ok_or(AudioIssue::Configuration)?
                    .into_owned(),
            ),
        ],
        sources: access.origins(0..header_end)?,
        regions,
        truncated: false,
    })
}
