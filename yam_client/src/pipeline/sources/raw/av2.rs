//! AV2 Annex B. A TD starts a temporal unit, not a new presentation clock.

use codec_av2::{
    assembly::{Av2Output, Av2OutputOrder, Av2TemporalAssembler, Av2TemporalUnit},
    frame::{Av2FrameSources, Av2ReferenceSources},
    obu::Av2Obu,
};
use codec_common::video::VideoFrameUnit;
use wire_codec::{WireDecode, WireFrame};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::super::av2::{Pictures, Presentation, check_duration};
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
    for output in std::mem::take(&mut stream.order).finish() {
        stream.display(pass, output)?;
    }
    Ok(true)
}

// §7.3.6 gives each present embedded layer an output instruction. Carry
// its originating TU through the DPB, including implicit releases at EOF.
#[derive(Clone, Copy)]
struct Output {
    index: usize,
    remaining: usize,
}

#[derive(Default)]
struct Stream {
    pictures: Pictures,
    references: Av2ReferenceSources<()>,
    order: Av2OutputOrder<Output>,
    pending: Option<Output>,
}

impl Stream {
    // §E.5.7. Only a contiguous group can share one presentation time.
    // Count every layer, even if the last one is released by a later TU.
    fn display(&mut self, pass: &mut Pass<'_>, output: Output) -> ClientResult<()> {
        let group = self.pending.get_or_insert(output);
        if group.index != output.index || group.remaining == 0 {
            return Err(invalid("AV2 temporal unit outputs are interleaved"));
        }
        group.remaining -= 1;
        if group.remaining == 0 {
            self.pending = None;
            pass.display(output.index)?;
        }
        Ok(())
    }

    fn submit(&mut self, pass: &mut Pass<'_>, unit: Av2TemporalUnit) -> ClientResult<bool> {
        let index = pass.index();
        let rate = pass.rate();
        let time = pass.presentation_position()?.map(|at| Presentation {
            at,
            tick_num: rate.denominator,
            tick_den: rate.numerator,
            allow_initial: at == 0,
        });
        if time.is_none() {
            pass.check_clock |= unit
                .frames()
                .iter()
                .any(|f| f.temporal_points().next().is_some());
        }
        let config = self.pictures.configure(&unit, time)?;
        // configure has established one active configuration for this X.
        let active = unit.frames()[0].config();
        if let Some(ci) = active
            .content_interpretation()
            .and_then(|ci| ci.timing_info)
        {
            check_duration(1, rate.denominator, rate.numerator, ci)?;
        }
        let output = Output {
            index,
            remaining: unit
                .frames()
                .iter()
                .filter(|frame| frame.output() != Av2Output::NotOutput)
                .count(),
        };
        let batches = self
            .order
            .observe_unit(&unit, |_| output)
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
            if frame.is_discarded() {
                return Err(invalid("AV2 file input cannot discard leading pictures"));
            }
            // An explicit redisplay uses the SEF's time, not the producer's.
            displays.extend(batch.before);
            if matches!(
                frame.output(),
                Av2Output::Immediate | Av2Output::ShowExisting
            ) {
                displays.push(output);
            }
            displays.extend(batch.after);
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
            self.display(pass, id)?;
        }
        Ok(true)
    }
}
