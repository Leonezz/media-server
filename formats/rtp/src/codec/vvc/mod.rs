//! RFC 9328 H.266 RTP payloads. Decoding order by default, with bounded
//! interleaved reception and opt-in first-slice prioritization.

mod binding;
mod interleaving;
mod operating;
mod packet;
mod parameters;
mod transport;

pub use binding::{RtpVvcBufferItem, RtpVvcPacketizer, RtpVvcSequencer};
pub use interleaving::RtpVvcApsSource;
pub use operating::RtpVvcBinding;
pub use packet::{VvcDonMode, VvcFragment, VvcRtpPacket, VvcRtpPayload};
pub use parameters::{RtpVvcFmtp, VvcInterleaving, VvcInteropConstraints, VvcSendMode};
pub use transport::{VvcDepacketizer, VvcPacketizer};

use crate::errors::{RtpError, RtpResult};
use codec_vvc::{VvcNaluHeader, VvcNaluType, VvcTemporalIdPlus1};

/// Bound the number of reconstructed NALs before passing them to the AU assembler.
const MAX_NALUS: usize = codec_vvc::annexb::MAX_ANNEX_B_UNITS;

fn check_count(count: usize) -> RtpResult<()> {
    if count > MAX_NALUS {
        return Err(RtpError::payload_field(
            "vvc.nalu_count",
            count,
            0,
            MAX_NALUS,
        ));
    }
    Ok(())
}

// RFC 9328 §6 forbids forwarding types 28..=31. Reject the future header
// layout as well rather than synthesizing Z on a fragmented NAL.
fn check_header(header: VvcNaluHeader) -> RtpResult<()> {
    if header.nuh_reserved_zero_bit {
        return Err(RtpError::payload_field("vvc.z", 1usize, 0, 0));
    }
    let kind = header.nal_unit_type;
    if kind.is_unspecified() {
        return Err(RtpError::payload_field(
            "vvc.type",
            kind.code(),
            0,
            VvcNaluType::RsvNvcl27.code() as usize,
        ));
    }
    header.to_bytes()?;
    Ok(())
}

fn check_vcl_tid(tid: &mut Option<VvcTemporalIdPlus1>, nal: VvcNaluHeader) -> RtpResult<()> {
    let expected = *tid.get_or_insert(nal.nuh_temporal_id_plus1);
    if nal.nuh_temporal_id_plus1 != expected {
        let value = usize::from(expected.get());
        return Err(RtpError::payload_field(
            "vvc.vcl_tid",
            nal.nuh_temporal_id_plus1.get(),
            value,
            value,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
