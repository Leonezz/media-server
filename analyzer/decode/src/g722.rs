//! Pure-Rust ITU-T G.722 wideband SB-ADPCM audio decoder for Analyzer playback.

use analyzer_core::{AnalysisSession, FrameId, InspectView, SubUnit};
use analyzer_inputs::{codecs::G722_ID, units};
use analyzer_playback::{
    AudioDecoder, AudioPurpose, ChannelLayout, DecodeError, DecodeResult, DecodedAudioChunk,
    FrameError,
};
use codec_g722::{G722Decoder as CoreDecoder, G722Frame, G722Mode};
use wire_codec::{InspectFocus, WireInspect};

use crate::{
    audio::{self, Access, Position, check},
    errors::AudioIssue,
};

#[derive(Default)]
pub struct G722Decoder {
    active: Option<(Position, CoreDecoder)>,
}

impl AudioDecoder for G722Decoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        _purpose: AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        let previous = self.active.take();
        let record = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        let run = || -> Result<_, AudioIssue> {
            check(cancelled)?;
            let access = Access::new(session, record, G722_ID)?;
            let bytes = access.bytes()?;
            let mut dec = match previous {
                Some((pos, dec)) if access.follows(pos) => dec,
                _ => CoreDecoder::new(G722Mode::Mode1_64kbps),
            };
            let mut pcm = Vec::with_capacity(bytes.len() * 2);
            dec.decode(&bytes, &mut pcm);
            let samples = pcm.into_iter().map(|s| f32::from(s) / 32_768.0).collect();
            self.active = Some((access.position, dec));
            Ok(DecodedAudioChunk {
                sample_rate: 16_000,
                layout: ChannelLayout::mono(),
                probe: None,
                gaps: Vec::new(),
                samples,
            })
        };
        run().map_err(|issue| issue.at(record, "g722.decode"))
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        G722_ID,
        audio::MAX_PACKET_BYTES,
        focus,
        cancelled,
        |_, bytes, _| {
            if unit.kind != units::G722_FRAME {
                return Err(AudioIssue::InvalidUnit);
            }
            let report = G722Frame::inspect_bytes(bytes.clone());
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
