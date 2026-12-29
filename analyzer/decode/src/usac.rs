//! MP4 USAC has a local sample description, not an AAC transport header.
//! Keep a single continuous decoder per cursor and warm cold seeks in
//! coded order. Edit-list trimming belongs to the presentation consumer.
#[cfg(test)]
mod tests;

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_inputs::{Movie, MovieInventory, codecs::USAC_ID, formats};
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
        _purpose: AudioPurpose,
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
        let mut stream =
            match previous.filter(|s| access.follows(s.at) && s.decoder.config() == config) {
                Some(stream) => stream,
                None => prime(&access, config, cancelled).map_err(|e| e.at(frame, "usac.seek"))?,
            };
        let samples = feed(&access, &mut stream.decoder, cancelled)
            .map_err(|e| e.at(frame, "usac.decode"))?;
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        stream.at = access.position;
        let layout = stream.layout.clone();
        self.active = Some(stream);
        Ok(DecodedAudioChunk {
            sample_rate: config.frequency().hz(),
            layout,
            samples,
            probe: None,
            gaps: Vec::new(),
        })
    }
}

fn config(session: &AnalysisSession, id: FrameId) -> Result<&UsacConfig, AudioIssue> {
    if session.format != formats::MP4 {
        return Err(AudioIssue::Unsupported(
            "USAC decoding requires an MP4 sample description",
        ));
    }
    session
        .mp4_description(id)
        .and_then(|d| d.usac_config())
        .ok_or(AudioIssue::MissingHeader)
}

fn feed(
    access: &Access<'_>,
    decoder: &mut Decoder,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<f32>, AudioIssue> {
    check(stop)?;
    let bytes = access.bounded_bytes(MAX_PACKET_BYTES)?;
    Ok(decoder.decode_pcm(bytes)?)
}

fn prime(
    access: &Access<'_>,
    config: &UsacConfig,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Stream, AudioIssue> {
    let mut decoder = Decoder::try_new(config)?;
    let layout = layout(config.layout())?;
    let mut starts = replay_starts(access, stop)?;
    let mut depth = starts
        .next()
        .ok_or(AudioIssue::History(access.frame.id.0))?;
    while depth > 0 {
        let prior = access
            .prior(depth)?
            .ok_or(AudioIssue::History(access.frame.id.0))?;
        if let Err(error) = feed(&prior, &mut decoder, stop) {
            // A well-formed packet may still lack the model needed to
            // decode it. Only a later complete pre-roll can restart PCM.
            if matches!(error, AudioIssue::Usac(_))
                && let Some(entry) = starts.find(|&entry| entry < depth)
            {
                decoder.reset();
                depth = entry;
                continue;
            }
            return Err(error.preroll(prior.frame, "usac.preroll"));
        }
        depth -= 1;
    }
    Ok(Stream {
        at: access.position,
        decoder,
        layout,
    })
}

/// Try the binding's true start, then the nearest earlier independent
/// pre-roll, and only then the selected frame's own pre-roll. Its embedded
/// transform need not match the previous packet's continuous overlap.
fn replay_starts(
    access: &Access<'_>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<impl Iterator<Item = usize> + use<>, AudioIssue> {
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
        if prior.starts_binding() {
            beginning = Some(depth);
            break;
        }
        if earlier.is_none() && access.session.mp4_usac_pre_roll(prior.frame.id) {
            if depth == 0 {
                current = Some(0);
            } else {
                earlier = Some(depth);
            }
        }
    }
    Ok([beginning, earlier, current].into_iter().flatten())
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
