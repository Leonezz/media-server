//! MP4 USAC has a local sample description, not an AAC transport header.
//! Keep a single continuous decoder per cursor and warm cold seeks in
//! coded order. Edit-list trimming belongs to the presentation consumer.
mod inspect;
mod probe;
#[cfg(test)]
mod tests;

pub(super) use inspect::inspect_unit;

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_inputs::{Movie, MovieInventory, Mp4UsacPreRoll, codecs::USAC_ID, formats};
use analyzer_playback::{
    AudioDecoder, AudioPurpose, ChannelLayout, DecodeError, DecodeResult, DecodedAudioChunk,
    MAX_ANALYSIS_RECORDS, Speaker,
};
use codec_aac::{
    decode::usac::Decoder,
    mpeg4_configuration::usac_specific_config::{
        Layout, LayoutIndex, Speaker as Coded, UsacConfig,
    },
};

use crate::{
    audio::{Access, MAX_PACKET_BYTES, Position, check},
    errors::AudioIssue,
};

#[derive(Default)]
pub struct UsacDecoder {
    active: Option<Stream>,
}

struct Stream {
    at: Position,
    decoder: Decoder,
    layout: ChannelLayout,
}

impl AudioDecoder for UsacDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        purpose: AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        let previous = self.active.take();
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let frame = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        let access = Access::new(session, frame, USAC_ID)
            .map_err(|e| e.at(frame, "usac.sample"))?
            .in_coded_order();
        let config = config(session, id).map_err(|e| e.at(frame, "usac.config"))?;
        let packet = || {
            access
                .bounded_bytes(MAX_PACKET_BYTES)
                .map_err(|e| e.at(frame, "usac.decode"))
        };
        let (mut decoder, layout, bytes) = match previous
            .filter(|s| access.follows(s.at) && s.decoder.config() == config)
        {
            Some(stream) => (stream.decoder, stream.layout, packet()?),
            None => {
                let mut decoder = Decoder::try_new(config)
                    .map_err(|e| AudioIssue::from(e).at(frame, "usac.config"))?;
                let layout = layout(config.layout()).map_err(|e| e.at(frame, "usac.config"))?;
                // Validate the target before reading any predecessors. A
                // damaged sample must retain its own failure in doctor.
                let bytes = packet()?;
                prime(&access, &mut decoder, cancelled).map_err(|e| e.at(frame, "usac.seek"))?;
                (decoder, layout, bytes)
            }
        };
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let failure = |e| AudioIssue::from(e).at(frame, "usac.decode");
        let (samples, probe) = match purpose {
            AudioPurpose::Analysis => {
                let decoded = decoder.decode(bytes).map_err(failure)?;
                check(cancelled).map_err(|e| e.at(frame, "usac.probe"))?;
                let (pcm, probe) = probe::build(&access, &layout, config, decoded)
                    .map_err(|e| e.at(frame, "usac.probe"))?;
                (pcm, Some(probe.into()))
            }
            AudioPurpose::Pcm | AudioPurpose::Verify => {
                (decoder.decode_pcm(bytes).map_err(failure)?, None)
            }
        };
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        self.active = Some(Stream {
            at: access.position,
            decoder,
            layout: layout.clone(),
        });
        Ok(DecodedAudioChunk {
            sample_rate: config.frequency().hz(),
            layout,
            samples,
            probe,
            gaps: Vec::new(),
        })
    }
}

fn config(session: &AnalysisSession, id: FrameId) -> Result<&UsacConfig, AudioIssue> {
    if session.format != formats::MP4 {
        return Err(AudioIssue::Unsupported(
            "USAC requires an MP4 sample description",
        ));
    }
    session
        .mp4_description(id)
        .and_then(|d| d.usac_config())
        .ok_or(AudioIssue::MissingHeader)
}

fn prime(
    access: &Access<'_>,
    decoder: &mut Decoder,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), AudioIssue> {
    let plan = ReplayPlan::try_new(access, stop)?;
    let mut depth = plan.first;
    while depth > 0 {
        let prior = access
            .prior(depth)?
            .ok_or(AudioIssue::History(access.frame.id.0))?;
        check(stop)?;
        let bytes = prior
            .bounded_bytes(MAX_PACKET_BYTES)
            .map_err(|e| e.preroll(prior.frame, "usac.preroll"))?;
        if let Err(error) = decoder.decode_pcm(bytes) {
            // Only decoder failures can recover at a later complete
            // entry. Cancellation and input errors propagate immediately.
            if let Some(entry) = plan.restart_after(depth) {
                decoder.reset();
                depth = entry;
                continue;
            }
            return Err(AudioIssue::from(error).preroll(prior.frame, "usac.preroll"));
        }
        depth -= 1;
    }
    Ok(())
}

/// A non-empty plan in decreasing distance from the requested packet.
struct ReplayPlan {
    first: usize,
    fallbacks: [Option<usize>; 2],
}

impl ReplayPlan {
    /// Start at the binding when possible. Otherwise prefer a preceding
    /// entry over the target's own embedded approximation of its overlap.
    fn try_new(access: &Access<'_>, stop: &mut dyn FnMut() -> bool) -> Result<Self, AudioIssue> {
        let mut beginning = None;
        let mut earlier = None;
        let mut current = None;
        for depth in 0..=MAX_ANALYSIS_RECORDS {
            check(stop)?;
            let prior = match access.prior(depth) {
                Ok(Some(prior)) => prior,
                Ok(None) | Err(AudioIssue::History(_)) => break,
                Err(error) => return Err(error),
            };
            // A verified restart owns the actual continuous history from
            // this point. Later fallbacks may carry different predictors.
            let roll = access.session.mp4_usac_pre_roll(prior.frame.id);
            if prior.starts_binding() || roll == Some(Mp4UsacPreRoll::Restart) {
                beginning = Some(depth);
                break;
            }
            if earlier.is_none() && roll == Some(Mp4UsacPreRoll::Fallback) {
                if depth == 0 {
                    current = Some(0);
                } else {
                    earlier = Some(depth);
                }
            }
        }
        let mut entries = [beginning, earlier, current].into_iter().flatten();
        Ok(Self {
            first: entries
                .next()
                .ok_or(AudioIssue::History(access.frame.id.0))?,
            fallbacks: std::array::from_fn(|_| entries.next()),
        })
    }

    fn restart_after(&self, failed_depth: usize) -> Option<usize> {
        self.fallbacks
            .iter()
            .flatten()
            .copied()
            .find(|&entry| entry < failed_depth)
    }
}

fn layout(layout: &Layout) -> Result<ChannelLayout, AudioIssue> {
    match layout.index() {
        LayoutIndex::Mono => return Ok(ChannelLayout::mono()),
        LayoutIndex::DualMono => {
            return Ok(ChannelLayout::new([
                Speaker::DualMonoLeft,
                Speaker::DualMonoRight,
            ]));
        }
        _ => {}
    }
    // This is the same element order as interleaved synthesis. Never
    // reorder to WAVE order or merge distinct signalled positions.
    let channels = (0..usize::from(layout.channels()))
        .map(|index| {
            layout
                .speaker(index)
                .map(speaker)
                .ok_or(AudioIssue::Configuration)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ChannelLayout::new(channels))
}

fn speaker(coded: Coded) -> Speaker {
    match coded {
        Coded::FrontLeft => Speaker::FrontLeft,
        Coded::FrontRight => Speaker::FrontRight,
        Coded::FrontCenter => Speaker::FrontCenter,
        Coded::Lfe => Speaker::Lfe,
        Coded::SurroundLeft => Speaker::SurroundLeft,
        Coded::SurroundRight => Speaker::SurroundRight,
        Coded::FrontLeftCenter => Speaker::FrontLeftOfCenter,
        Coded::FrontRightCenter => Speaker::FrontRightOfCenter,
        Coded::BackLeft => Speaker::BackLeft,
        Coded::BackRight => Speaker::BackRight,
        Coded::BackCenter => Speaker::BackCenter,
        Coded::SurroundDirectLeft => Speaker::SurroundDirectLeft,
        Coded::SurroundDirectRight => Speaker::SurroundDirectRight,
        Coded::SideLeft => Speaker::SideLeft,
        Coded::SideRight => Speaker::SideRight,
        Coded::WideLeft => Speaker::WideLeft,
        Coded::WideRight => Speaker::WideRight,
        Coded::TopFrontLeft => Speaker::TopFrontLeft,
        Coded::TopFrontRight => Speaker::TopFrontRight,
        Coded::TopFrontCenter => Speaker::TopFrontCenter,
        Coded::TopBackLeft => Speaker::TopBackLeft,
        Coded::TopBackRight => Speaker::TopBackRight,
        Coded::TopBackCenter => Speaker::TopBackCenter,
        Coded::TopSideLeft => Speaker::TopSideLeft,
        Coded::TopSideRight => Speaker::TopSideRight,
        Coded::TopCenter => Speaker::TopCenter,
        Coded::Lfe2 => Speaker::Lfe2,
        Coded::BottomFrontLeft => Speaker::BottomFrontLeft,
        Coded::BottomFrontRight => Speaker::BottomFrontRight,
        Coded::BottomFrontCenter => Speaker::BottomFrontCenter,
        Coded::TopSurroundLeft => Speaker::TopSurroundLeft,
        Coded::TopSurroundRight => Speaker::TopSurroundRight,
    }
}
