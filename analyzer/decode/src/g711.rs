//! Pure-Rust ITU-T G.711 (PCMU mu-law / PCMA A-law) audio decoder for Analyzer playback.

use analyzer_core::{AnalysisSession, FrameId, InspectView, SubUnit};
use analyzer_inputs::{
    codecs::{G711_PCMA_ID, G711_PCMU_ID},
    units,
};
use analyzer_playback::{
    AudioDecoder, ChannelLayout, DecodeError, DecodeResult, DecodedAudioChunk, FrameError,
};
use codec_g711::{G711Frame, G711Law, decode_g711_frame};
use wire_codec::{InspectFocus, WireInspect};

use crate::{
    audio::{self, Access, check},
    errors::AudioIssue,
};

#[derive(Default)]
pub struct G711PcmuDecoder;

#[derive(Default)]
pub struct G711PcmaDecoder;

fn decode_g711(
    law: G711Law,
    codec_id: analyzer_core::CodecId,
    op: &'static str,
    session: &AnalysisSession,
    id: FrameId,
    cancelled: &mut dyn FnMut() -> bool,
) -> DecodeResult<DecodedAudioChunk> {
    let record = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
    let mut run = || -> Result<_, AudioIssue> {
        check(cancelled)?;
        let access = Access::new(session, record, codec_id)?;
        let bytes = access.bytes()?;
        let mut pcm = Vec::with_capacity(bytes.len());
        decode_g711_frame(law, &bytes, &mut pcm);
        let samples = pcm.into_iter().map(|s| f32::from(s) / 32_768.0).collect();
        Ok(DecodedAudioChunk {
            sample_rate: 8_000,
            layout: ChannelLayout::mono(),
            probe: None,
            gaps: Vec::new(),
            samples,
        })
    };
    run().map_err(|issue| issue.at(record, op))
}

impl AudioDecoder for G711PcmuDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        _purpose: analyzer_playback::AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        decode_g711(
            G711Law::MuLaw,
            G711_PCMU_ID,
            "g711u.decode",
            session,
            id,
            cancelled,
        )
    }
}

impl AudioDecoder for G711PcmaDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        _purpose: analyzer_playback::AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        decode_g711(
            G711Law::ALaw,
            G711_PCMA_ID,
            "g711a.decode",
            session,
            id,
            cancelled,
        )
    }
}

pub(super) fn inspect_pcmu(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    inspect_g711(G711_PCMU_ID, session, unit, focus, cancelled)
}

pub(super) fn inspect_pcma(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    inspect_g711(G711_PCMA_ID, session, unit, focus, cancelled)
}

fn inspect_g711(
    codec_id: analyzer_core::CodecId,
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        codec_id,
        audio::MAX_PACKET_BYTES,
        focus,
        cancelled,
        |_, bytes, _| {
            if unit.kind != units::G711_FRAME {
                return Err(AudioIssue::InvalidUnit);
            }
            let report = G711Frame::inspect_bytes(bytes.clone());
            Ok((
                report.tree,
                report
                    .parsed
                    .err()
                    .map(|e| analyzer_core::InspectMessage::Invalid(e.to_string())),
            ))
        },
    )
}
