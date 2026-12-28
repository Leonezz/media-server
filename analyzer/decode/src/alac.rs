//! A packet is independent. The selected MP4 sample description supplies
//! its precision, channel assignment and pre-edit sample clock.
mod evidence;
use std::sync::Arc;

use analyzer_core::{AnalysisSession, FrameId, InspectView, SubUnit};
use analyzer_inputs::{
    Movie, MovieInventory,
    codecs::ALAC_ID,
    ingest::mp4::{AlacConfig, AlacLayout},
    units,
};
use analyzer_playback::{
    AudioDecoder, AudioPurpose, ChannelLayout, DecodeError, DecodeResult, DecodedAudioChunk,
    FrameError, IntegerPcm, Speaker,
};
use codec_alac::{ChannelLayoutTag, Packet};
use wire_codec::{DEFAULT_MAX_WIRE_FRAME_LEN, InspectFocus};

use crate::{
    audio::{self, Access, check},
    errors::AudioIssue,
};

#[derive(Default)]
pub struct AlacDecoder;

impl AudioDecoder for AlacDecoder {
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
            let access = Access::new(session, record, ALAC_ID)?;
            let config = config(session, id)?;
            let clock = session
                .mp4_record(id)
                .and_then(|r| r.clock())
                .ok_or(AudioIssue::InvalidUnit)?;
            let (packet, range) = access.parse_packet(DEFAULT_MAX_WIRE_FRAME_LEN, |raw| {
                config.packet(raw, clock).map_err(AudioIssue::from)
            })?;
            check(cancelled)?;
            let layout = layout(config);
            let pcm = IntegerPcm::try_new(
                range,
                &layout,
                config.specific().bit_depth.get(),
                packet.decode_pcm()?,
            )?;
            check(cancelled)?;
            let samples = pcm.normalized();
            let probe = if purpose == AudioPurpose::Analysis {
                Some(Arc::new(evidence::probe(&access, &packet, pcm, cancelled)?))
            } else {
                None
            };
            Ok(DecodedAudioChunk {
                sample_rate: config.specific().sample_rate.get(),
                layout,
                samples,
                probe,
                gaps: Vec::new(),
            })
        };
        run().map_err(|issue| issue.at(record, "alac.decode"))
    }
}

fn config(session: &AnalysisSession, id: FrameId) -> Result<&AlacConfig, AudioIssue> {
    if session.format != analyzer_inputs::formats::MP4 {
        return Err(AudioIssue::Unsupported(
            "ALAC decoding requires an MP4 sample description",
        ));
    }
    session
        .mp4_description(id)
        .and_then(|d| d.alac_config())
        .ok_or(AudioIssue::MissingHeader)
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect_lossless::<Packet, _>(
        session,
        unit,
        ALAC_ID,
        units::ALAC_PACKET,
        focus,
        cancelled,
        || Ok(config(session, unit.frame_id)?.specific()),
    )
}

fn layout(config: &AlacConfig) -> ChannelLayout {
    use ChannelLayoutTag as Tag;
    use Speaker::{
        BackCenter, FrontCenter, FrontLeft, FrontLeftOfCenter, FrontRight, FrontRightOfCenter, Lfe,
        SideLeft, SideRight,
    };
    // Keep the exact encoded order. The playback mixer can use speaker
    // identities without changing sample indices or evidence routing.
    let order: &[Speaker] = match config.layout() {
        AlacLayout::Discrete => {
            return ChannelLayout::discrete(config.specific().num_channels.get().into());
        }
        AlacLayout::Mpeg3_0A => &[FrontLeft, FrontRight, FrontCenter],
        AlacLayout::Named(tag) => match tag {
            Tag::Mono => return ChannelLayout::mono(),
            Tag::Stereo => return ChannelLayout::stereo(),
            Tag::Mpeg3_0B => &[FrontCenter, FrontLeft, FrontRight],
            Tag::Mpeg4_0B => &[FrontCenter, FrontLeft, FrontRight, BackCenter],
            Tag::Mpeg5_0D => &[FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight],
            Tag::Mpeg5_1D => &[FrontCenter, FrontLeft, FrontRight, SideLeft, SideRight, Lfe],
            Tag::Aac6_1 => &[
                FrontCenter,
                FrontLeft,
                FrontRight,
                SideLeft,
                SideRight,
                BackCenter,
                Lfe,
            ],
            Tag::Mpeg7_1B => &[
                FrontCenter,
                FrontLeftOfCenter,
                FrontRightOfCenter,
                FrontLeft,
                FrontRight,
                SideLeft,
                SideRight,
                Lfe,
            ],
        },
    };
    ChannelLayout::new(order)
}
