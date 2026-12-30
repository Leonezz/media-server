//! AV2 Annex B. A TD starts a temporal unit, not a new presentation clock.

use codec_av2::{
    assembly::{Av2Output, Av2OutputOrder, Av2TemporalAssembler, Av2TemporalUnit},
    frame::{Av2FrameSources, Av2ReferenceSources},
    obu::Av2Obu,
};
use codec_common::video::VideoFrameUnit;
use wire_codec::{WireDecode, WireFrame};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::super::av2::{Pictures, check_duration};
use super::{Input, Pass, invalid};
use crate::errors::{ClientError, ClientResult};

pub(super) fn read(input: &mut Input<'_>, pass: &mut Pass<'_>) -> ClientResult<bool> {
    let mut assembler = Av2TemporalAssembler::default();
    let mut stream = Stream::default();
    let mut end = 0;
    while let Some((offset, bytes)) =
        input.next_record(Av2TemporalAssembler::MAX_UNIT_BYTES, |buf, _| {
            Av2Obu::peek_frame_len(buf).ctx(ClientError::RawInput, |err| {
                frame!("raw.av2_length", offset = end).with_reason(err.diagnostic())
            })
        })?
    {
        end = offset + bytes.len();
        let obu = Av2Obu::decode_exact(bytes).ctx(ClientError::RawInput, |err| {
            frame!("raw.av2_obu", offset = offset).with_reason(err.diagnostic())
        })?;
        let prior = assembler
            .push(offset, obu)
            .ctx(ClientError::RawInput, |err| {
                let at = err.assembly_offset().unwrap_or(offset);
                frame!("raw.av2_assemble", offset = at).with_reason(err.diagnostic())
            })?;
        if let Some(unit) = prior
            && !stream.submit(pass, unit)?
        {
            return Ok(false);
        }
    }
    // Only a clean, complete file end authorizes §7.21.5 output.
    let last = assembler
        .finish_bitstream()
        .ctx(ClientError::RawInput, |err| {
            let at = err.assembly_offset().unwrap_or(end);
            frame!("raw.av2_eof", offset = at).with_reason(err.diagnostic())
        })?;
    if let Some(unit) = last
        && !stream.submit(pass, unit)?
    {
        return Ok(false);
    }
    for index in stream.order.finish() {
        pass.display(index)?;
    }
    Ok(true)
}

#[derive(Default)]
struct Stream {
    pictures: Pictures,
    references: Av2ReferenceSources<()>,
    order: Av2OutputOrder<usize>,
}

impl Stream {
    fn submit(&mut self, pass: &mut Pass<'_>, unit: Av2TemporalUnit) -> ClientResult<bool> {
        let index = pass.index();
        let config = self.pictures.configure(&unit)?;
        // configure has established one active configuration for this X.
        let active = unit.frames()[0].config();
        if let Some(ci) = active
            .content_interpretation()
            .and_then(|ci| ci.timing_info)
        {
            let rate = pass.rate();
            check_duration(1, rate.denominator, rate.numerator, ci)?;
        }
        let layered = active.syntax().prefix.max_mlayer_id != 0;
        let batches = self
            .order
            .observe_unit(&unit, |_| index)
            .ok_or_else(|| invalid("AV2 output order requires continuous reference history"))?;
        let mut displays = Vec::new();
        for (i, (frame, batch)) in unit.frames().iter().zip(batches).enumerate() {
            let missing = match self.references.observe(frame, i == 0, ()) {
                None => true,
                Some(Av2FrameSources::References(slots)) => slots.iter().any(Option::is_none),
                Some(Av2FrameSources::ShowExisting(())) => false,
            };
            if missing || frame.info().missing_reference_history() {
                return Err(invalid("AV2 picture requires unavailable references"));
            }
            if layered {
                // §E.5.7. All present embedded layers share one display instant.
                if frame.is_discarded()
                    || !matches!(frame.output(), Av2Output::NotOutput | Av2Output::Immediate)
                    || !batch.before.is_empty()
                    || !batch.after.is_empty()
                {
                    return Err(invalid(
                        "layered AV2 requires immediate output in every present layer",
                    ));
                }
                continue;
            }
            // §7.3.6 gives this single-M TU one output instruction. A SEF
            // consumes this TU's time, but implicit outputs keep their own TU.
            displays.extend(batch.before);
            if matches!(
                frame.output(),
                Av2Output::Immediate | Av2Output::ShowExisting
            ) {
                displays.push(index);
            }
            displays.extend(batch.after);
        }
        if layered {
            displays.push(index);
        }
        if !pass.submit(
            VideoFrameUnit::Av2 {
                unit: Box::new(unit),
            },
            config,
        )? {
            return Ok(false);
        }
        for id in displays {
            pass.display(id)?;
        }
        Ok(true)
    }
}
