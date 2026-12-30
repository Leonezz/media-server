//! Expand one bounded USAC unit with syntax history only. PCM eligibility
//! and synthesis state have no bearing on the available wire evidence.
use analyzer_core::{AnalysisSession, InspectView, SubUnit};
use analyzer_inputs::{codecs::USAC_ID, units};
use analyzer_playback::{FrameError, MAX_ANALYSIS_RECORDS};
use codec_aac::{
    mpeg4_configuration::usac_specific_config::UsacConfig,
    usac_frame::{FrameContext, UsacFrame},
};
use wire_codec::{InspectFocus, WireDecodeWith, WireInspectWith};

use yams_diagnostics::ResultExt;

use super::config;
use crate::{
    audio::{self, Access, MAX_PACKET_BYTES, check},
    errors::AudioIssue,
};

pub(crate) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        USAC_ID,
        MAX_PACKET_BYTES,
        focus.clone(),
        cancelled,
        |access, bytes, stop| {
            if unit.kind != units::USAC_FRAME {
                return Err(AudioIssue::InvalidUnit);
            }
            let options = audio::table_options(focus.as_ref())?;
            let config = config(session, access.frame.id)?;
            let previous = previous_frame(&access.in_coded_order(), config, stop)?;
            check(stop)?;
            let report = UsacFrame::inspect_bytes_with_options(
                bytes,
                context(config, previous.as_ref()),
                options,
            );
            Ok((
                report.tree,
                report
                    .parsed
                    .diagnose(AudioIssue::UsacSyntax)
                    .err()
                    .map(AudioIssue::inspection_message),
            ))
        },
    )
}

fn context<'a>(config: &'a UsacConfig, previous: Option<&'a UsacFrame>) -> FrameContext<'a> {
    let cold = FrameContext::new(config);
    previous.map_or(cold, |frame| cold.with_previous(frame))
}

/// An aligned frame can still inherit PVC IDs or carry a transform
/// model across ACELP. Replay in order and keep just one parsed AU.
/// A malformed predecessor breaks the chain. Subsequent headers can
/// restart it, and a missing model stays explicit in the selected tree.
fn previous_frame(
    access: &Access<'_>,
    config: &UsacConfig,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Option<UsacFrame>, AudioIssue> {
    let mut depth = 0;
    for distance in 1..=MAX_ANALYSIS_RECORDS {
        check(stop)?;
        match access.prior(distance) {
            Ok(Some(_)) => depth = distance,
            Ok(None) | Err(AudioIssue::History(_)) => break,
            Err(error) => return Err(error),
        }
    }
    let mut previous = None;
    for distance in (1..=depth).rev() {
        check(stop)?;
        let prior = access.prior(distance)?.ok_or(AudioIssue::InvalidUnit)?;
        let bytes = prior
            .bounded_bytes(MAX_PACKET_BYTES)
            .map_err(|error| error.preroll(prior.frame, "usac.inspect_history"))?;
        previous = UsacFrame::decode_with_exact(bytes, context(config, previous.as_ref())).ok();
    }
    Ok(previous)
}
