//! Restore AAC core and extension predictors within a continuous coded run.
//! The synthesis and syntax cursors share the search and stop conditions.
//! ADTS retains its transport decoder and multi-block validation.

use super::{Sample, config, is_adts, open_decoder, ordinal};
use crate::{
    audio::{Access, MAX_PACKET_BYTES, check},
    errors::AudioIssue,
};
use analyzer_playback::MAX_ANALYSIS_RECORDS;
use codec_aac::decode::{Decoder, RawInspector, SbrReference, SbrStartup};
use tokio_util::bytes::Bytes;

/// A sample binding can stay the same across an in-band header change.
/// Only replay an uninterrupted run with the same effective configuration.
fn predecessor<'a>(
    access: &Access<'a>,
    asc: &Bytes,
    distance: usize,
) -> Result<Option<Access<'a>>, AudioIssue> {
    let Some(prior) = access.prior(distance)? else {
        return Ok(None);
    };
    // A different valid configuration starts a new run. A damaged one
    // cannot establish a clean starting point for frequency prediction.
    let previous =
        config(access.session, prior.frame).map_err(|_| AudioIssue::History(prior.frame.id.0))?;
    Ok((previous == *asc).then_some(prior))
}

/// Syntax needs the last usable parameter set. PCM also needs a window
/// of decoded audio to warm its filterbanks. Both searches stop at the
/// same boundaries and commit at most one independently decodable anchor.
enum HistoryProbe<'a> {
    Syntax(&'a mut RawInspector),
    Synthesis(&'a mut Decoder),
}

fn syntax_bytes(prior: &Access<'_>) -> Result<Bytes, AudioIssue> {
    prior
        .bounded_bytes(MAX_PACKET_BYTES)
        .map_err(|e| e.preroll(prior.frame, "aac.preroll"))
}

fn replay_depth(
    access: &Access<'_>,
    asc: &Bytes,
    mut probe: HistoryProbe<'_>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<usize, AudioIssue> {
    use HistoryProbe::{Syntax, Synthesis};
    let (ordered, mut warmup) = match &probe {
        Syntax(reader) => (reader.needs_ordered_replay(), 0),
        Synthesis(decoder) => {
            let config = decoder.config();
            (
                config.needs_ordered_replay(),
                if config.has_sbr() {
                    Decoder::SBR_WARMUP
                } else {
                    config.core_preroll()
                },
            )
        }
    };
    let mut depth = 0;
    for distance in 1..=MAX_ANALYSIS_RECORDS {
        check(stop)?;
        let prior = match predecessor(access, asc, distance) {
            Ok(Some(prior)) => prior,
            Ok(None) => break,
            Err(AudioIssue::History(_)) => {
                if let Synthesis(decoder) = &mut probe {
                    decoder.reset_after_loss();
                }
                break;
            }
            Err(error) => return Err(error),
        };
        if matches!(probe, Syntax(_)) && is_adts(access.session, prior.frame) {
            break;
        }
        // Main prediction, spatial deltas, ELD grid changes and staggered
        // headers need a forward pass. A trial can find only part of a set.
        if ordered || distance < warmup {
            depth = distance;
            continue;
        }
        let trial = match &mut probe {
            Syntax(reader) => reader.advance(syntax_bytes(&prior)?),
            Synthesis(decoder) => {
                let sample =
                    Sample::read(&prior).map_err(|e| e.preroll(prior.frame, "aac.preroll"))?;
                decoder.set_frame_index(ordinal(access.session, prior.frame));
                let result = sample.pcm(decoder).map(drop);
                // Implicit extensions can increase the filter warm-up
                // even when the first successful probe has a fresh header.
                if result.is_ok()
                    && distance < Decoder::SBR_WARMUP
                    && (decoder.sample_rate() != decoder.config().sample_rate()
                        || decoder.channels() != decoder.config().channels())
                {
                    decoder.reset();
                    warmup = Decoder::SBR_WARMUP;
                    depth = distance;
                    continue;
                }
                result
            }
        };
        match trial {
            Ok(()) => return Ok(distance - 1),
            Err(codec_aac::decode::DecodeError::MissingHeader { reference, .. }) => {
                if matches!(probe, Synthesis(_)) {
                    warmup = Decoder::SBR_WARMUP;
                }
                // If we reach the run boundary without a full anchor,
                // a PS refresh can seed its deltas from the cold default.
                // A headerless extension by itself cannot supply predictors.
                if distance <= warmup || reference == SbrReference::StereoParameters {
                    depth = distance;
                }
            }
            Err(_) => break,
        }
    }
    Ok(depth)
}

pub(super) fn prime(
    access: &Access<'_>,
    asc: &Bytes,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Decoder, AudioIssue> {
    let mut decoder = open_decoder(asc)?.with_sbr_startup(SbrStartup::RequireInBand);
    let depth = replay_depth(access, asc, HistoryProbe::Synthesis(&mut decoder), stop)?;
    decoder = decoder.with_sbr_startup(SbrStartup::UseCore);
    for distance in (1..=depth).rev() {
        check(stop)?;
        let prior = access.prior(distance)?.ok_or(AudioIssue::InvalidUnit)?;
        let sample = Sample::read(&prior).map_err(|e| e.preroll(prior.frame, "aac.preroll"))?;
        // The PNS ordinal counts coded blocks, including blocks before
        // in-band profile changes. Only an indexed run boundary establishes
        // a fresh predictor without reading beyond the replay budget.
        if distance == MAX_ANALYSIS_RECORDS
            && !prior.starts_binding()
            && !analyzer_inputs::ingest::adts::starts_configuration(access.session, prior.frame.id)
        {
            decoder.reset_after_loss();
        }
        decoder.set_frame_index(ordinal(access.session, prior.frame));
        let result = match sample {
            Sample::Raw(bytes) => decoder.preroll(bytes, distance),
            Sample::Adts(bytes) => decoder.preroll_adts(bytes),
        };
        if result.is_err() {
            decoder.reset_after_loss();
        }
    }
    check(stop)?;
    decoder.set_frame_index(ordinal(access.session, access.frame));
    Ok(decoder)
}

/// Resolve SBR, PS and LD-MPS syntax without running synthesis filterbanks.
/// A malformed block breaks prediction. Later independent headers can
/// initialize the remaining run within the same record budget.
pub(super) fn prime_syntax(
    access: &Access<'_>,
    asc: &Bytes,
    mut reader: RawInspector,
    stop: &mut dyn FnMut() -> bool,
) -> Result<RawInspector, AudioIssue> {
    let depth = replay_depth(access, asc, HistoryProbe::Syntax(&mut reader), stop)?;
    reader = reader.with_sbr_startup(SbrStartup::UseCore);
    for offset in (1..=depth).rev() {
        check(stop)?;
        let prior = access.prior(offset)?.ok_or(AudioIssue::InvalidUnit)?;
        if reader.advance(syntax_bytes(&prior)?).is_err() {
            reader.reset();
        }
    }
    check(stop)?;
    Ok(reader)
}
