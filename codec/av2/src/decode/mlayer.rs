//! Embedded layers share one reference map within an extended stream.
//! Keep the original M and T identifiers. The assembler filters and ranks
//! references before the backend sees the resulting explicit slot list.

use super::DecodeError;
use crate::{assembly::Av2CodedFrame, obu::Av2ObuType};

/// The backend can disagree on a smaller producer itself, or on a full
/// size picture using scaled references. Unused slots do not participate.
pub(super) fn requires_raw_hash(frame: &Av2CodedFrame) -> bool {
    let seq = frame.config().syntax();
    let s = &seq.prefix;
    let info = frame.info();
    s.max_mlayer_id != 0
        && (info.scaled_prediction
            || info.coded_size(seq, super::mfh::selected(frame))
                != Some((s.max_frame_width(), s.max_frame_height())))
}

pub(super) fn check(frame: &Av2CodedFrame) -> Result<(), DecodeError> {
    let seq = frame.config().syntax();
    let embedded = seq.prefix.max_mlayer_id != 0;
    if !embedded && seq.prefix.max_tlayer_id == 0 {
        return Ok(());
    }
    let kind = frame.header().obu_type;
    match kind {
        Av2ObuType::ClosedLoopKey | Av2ObuType::RegularSef => return Ok(()),
        Av2ObuType::RegularTileGroup => {}
        Av2ObuType::RegularTip if embedded => {}
        // Switch/RAS carry explicit T0 references. A bridge uses its
        // original, layer-checked slot. Neither handles partial M resets.
        Av2ObuType::BridgeFrame | Av2ObuType::Switch | Av2ObuType::RasFrame if !embedded => {
            return Ok(());
        }
        _ if embedded => {
            return Err(DecodeError::Unsupported(
                "special frame in an embedded-layer sequence",
            ));
        }
        _ => {
            return Err(DecodeError::Unsupported(
                "temporal layers with special frame types",
            ));
        }
    }
    let info = frame.info();
    if info.frame_is_inter == Some(true) || kind.is_tip_frame() {
        if seq.sequence_inter_config.enable_bru {
            return Err(DecodeError::Unsupported(
                "layered prediction with BRU signalling",
            ));
        }
        if info.reference_slots().is_none_or(<[u8]>::is_empty)
            || info
                .parameters
                .as_ref()
                .is_none_or(|p| p.reference_map_bit.is_none())
            || info.prediction.is_none()
        {
            return Err(DecodeError::Unsupported(
                "unresolved layered reference list",
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "decode")]
use {
    super::projection::copy_to,
    crate::{errors::Av2CodecError, obu::Av2Obu},
    std::ops::Range,
    wire_codec::{BitRead, BitWrite, ByteWriter, MsbBitReader, MsbBitWriter, WireEncode},
};

/// rav2d omits seq_max_mlayer_cnt_minus_1 in §5.4.1. Preserve the validated
/// AV2 sequence through all projections. Drop only the original count bits
/// at the backend boundary, before writing the private Annex B length.
#[cfg(feature = "decode")]
pub(super) struct Sequence {
    pub(super) obu: Av2Obu,
    pub(super) count: Range<usize>,
}

#[cfg(feature = "decode")]
impl Sequence {
    pub(super) fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), DecodeError> {
        if self.count.is_empty() {
            return Ok(self.obu.encode(writer)?);
        }
        let mut input = MsbBitReader::new(self.obu.payload());
        let mut output = MsbBitWriter::with_capacity(self.obu.payload().len());
        copy_to(&mut input, &mut output, self.count.start)?;
        input
            .skip_bits(u32::try_from(self.count.len()).map_err(|_| DecodeError::Limit)?)
            .map_err(Av2CodecError::from)?;
        let end = input.total_bits();
        copy_to(&mut input, &mut output, end)?;
        let payload = output.into_bytes();
        let header = self.obu.header();
        let size = header
            .encoded_len()
            .checked_add(payload.len())
            .ok_or(DecodeError::Limit)?;
        writer.transaction(|w| {
            w.write_uleb128(u64::try_from(size).map_err(|_| DecodeError::Limit)?);
            header.encode(w)?;
            w.write_slice(&payload);
            Ok(())
        })
    }
}

/// In an embedded sequence rav2d reads every short refresh as a key
/// index. Full masks preserve a key's one slot, a non-key's optional
/// refresh (including zero), and the original shared DPB across layers.
#[cfg(feature = "decode")]
pub(super) fn write_refresh(
    frame: &Av2CodedFrame,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    let info = frame.info();
    let Some((start, end)) = info.parameters.as_ref().and_then(|p| p.short_refresh_bits) else {
        return Ok(());
    };
    copy_to(input, output, usize::from(start))?;
    let width = end
        .checked_sub(start)
        .ok_or(DecodeError::InconsistentPicture)?;
    input
        .skip_bits(u32::from(width))
        .map_err(Av2CodecError::from)?;
    let mask = info.refresh_mask().ok_or(DecodeError::MissingReference)?;
    output
        .write_bits(
            u32::from(frame.config().syntax().reference_slots()),
            u64::from(mask),
        )
        .map_err(Av2CodecError::from)?;
    Ok(())
}

#[test]
fn one_native_map_per_stream_includes_all_embedded_layers() {
    use super::{
        MAX_REFERENCE_SAMPLES, ReconstructionHistory, assembled_units, can_keep_key, check_frame,
    };

    let stream = assembled_units(include_bytes!("../../tests/data/avm-mlayer-tip.obu"));
    let unit = &stream[0];
    let first = &unit.frames()[0];
    let seq = first.config().syntax();
    let samples = 64 * 64 * (u64::from(seq.reference_slots()) + 1);
    let history = ReconstructionHistory::advance(None, unit).unwrap();
    assert_eq!(history.reservations.iter().sum::<u64>(), samples);
    assert!(!can_keep_key(seq, first.header().obu_type));
    let other = MAX_REFERENCE_SAMPLES - samples;
    for frame in unit.frames() {
        assert_eq!(check_frame(frame, other).unwrap(), samples);
        assert!(matches!(
            check_frame(frame, other + 1),
            Err(DecodeError::Limit)
        ));
    }
}
