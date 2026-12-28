use super::RtpMpeg4GenericPacket;
use crate::{
    codec::mpeg4_generic::{
        access_unit::{AccessUnit, AccessUnitFragment},
        errors::{RtpMpeg4Error, RtpMpeg4Result},
        parameters::rfc3640::RtpMpeg4Fmtp,
    },
    errors::RtpError,
    header::RtpHeader,
    packet::sequencer::{
        ReassemblyBudget, RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer,
    },
};
use de_interleaving::Interleaving;
use either::Either;
use fragments::RtpMpeg4GenericFragmentationBuffer;
use utils::traits::buffer::GenericFragmentComposer;
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

mod de_interleaving;
pub mod fragments;

#[derive(Debug)]
pub struct RtpMpeg4GenericBufferItem {
    pub access_unit: AccessUnit,
    pub rtp_header: RtpHeader,
}

pub struct RtpMpeg4GenericSequencer {
    params: RtpMpeg4Fmtp,
    interleaving: Option<Interleaving>,
    ready: Vec<RtpMpeg4GenericBufferItem>,
    ready_bytes: usize,
    fragmentation_buffer: Option<RtpMpeg4GenericFragmentationBuffer>,
}

impl TryFrom<RtpMpeg4Fmtp> for RtpMpeg4GenericSequencer {
    type Error = RtpMpeg4Error;

    fn try_from(params: RtpMpeg4Fmtp) -> RtpMpeg4Result<Self> {
        Self::try_new(params, ReassemblyBudget::MAX_BYTES)
    }
}

impl RtpMpeg4GenericSequencer {
    /// Reject unusable receive windows before a track is selected.
    pub fn validate_parameters(params: &RtpMpeg4Fmtp) -> RtpMpeg4Result<()> {
        Interleaving::negotiate(params).map(drop)
    }

    pub(super) fn try_new(params: RtpMpeg4Fmtp, max_fragment_bytes: usize) -> RtpMpeg4Result<Self> {
        let interleaving = Interleaving::negotiate(&params)?;
        let fragmentation_buffer = params
            .allow_fragmentation()
            .then(|| RtpMpeg4GenericFragmentationBuffer::new(max_fragment_bytes));
        Ok(Self {
            params,
            interleaving,
            fragmentation_buffer,
            ready: Vec::new(),
            ready_bytes: 0,
        })
    }

    fn abandon_packet(&mut self) {
        if let Some(buffer) = &mut self.fragmentation_buffer {
            buffer.discard();
        }
        if let Some(order) = &mut self.interleaving {
            order.abandon_packet();
        }
    }

    fn on_fragmented(
        &mut self,
        rtp_header: RtpHeader,
        fragment: AccessUnitFragment,
    ) -> RtpMpeg4Result<()> {
        if let Some(fragment_buffer) = &mut self.fragmentation_buffer {
            let packet = fragment_buffer.enqueue((rtp_header, fragment))?;
            if let Some(packet) = packet {
                self.on_access_units(packet.rtp_header, vec![packet.access_unit])?;
            }
        } else {
            return Err(RtpMpeg4Error::FragmentationDisabled);
        }

        Ok(())
    }

    fn on_access_units(
        &mut self,
        rtp_header: RtpHeader,
        access_units: Vec<AccessUnit>,
    ) -> RtpMpeg4Result<()> {
        // Bound ready output independently of early AUs. A full interleaving
        // window must still accept a packet that can release its contents.
        let mut bytes = self.ready_bytes;
        if self.ready.len().saturating_add(access_units.len()) > ReassemblyBudget::MAX_PACKETS {
            return Err(RtpError::ReorderCapacity.into());
        }
        for item in &access_units {
            if self.interleaving.is_none() && item.header.au_index_delta().unwrap_or(0) > 0 {
                return Err(RtpMpeg4Error::IncompatibleFmtp {
                    mode: self.params.mode,
                    reason: "interleaved AUs require maxDisplacement and constantDuration",
                });
            }
            bytes = bytes.saturating_add(item.body.len());
            if bytes > ReassemblyBudget::MAX_BYTES {
                return Err(RtpError::ReorderCapacity.into());
            }
        }
        let items = access_units
            .into_iter()
            .map(|access_unit| RtpMpeg4GenericBufferItem {
                rtp_header: rtp_header.clone(),
                access_unit,
            });
        let first_new = self.ready.len();
        if let Some(order) = &mut self.interleaving {
            order.enqueue(rtp_header.timestamp, items, &mut self.ready)?;
        } else {
            self.ready.extend(items);
        }
        for item in &self.ready[first_new..] {
            self.ready_bytes += item.access_unit.body.len();
        }
        Ok(())
    }

    fn process(&mut self, packet: RtpMpeg4GenericPacket) -> RtpMpeg4Result<()> {
        let headers = packet
            .au_header_section
            .as_ref()
            .ok_or(RtpMpeg4Error::MissingAuHeaders)?
            .headers();
        let first = headers.first().ok_or(RtpMpeg4Error::MissingAuHeaders)?;
        if self.interleaving.is_some() && first.au_index() != Some(0) {
            return Err(RtpMpeg4Error::IncompatibleFmtp {
                mode: self.params.mode,
                reason: "constant-duration interleaving requires a zero first AU-Index",
            });
        }
        let actual = headers.len();
        match packet.au_section.access_units_or_fragment {
            Either::Left(aus) => {
                if aus.len() != actual {
                    return Err(RtpMpeg4Error::AuHeaderCount {
                        expected: aus.len(),
                        actual,
                    });
                }
                self.on_access_units(packet.header, aus)
            }
            Either::Right(frag) => {
                if actual != 1 {
                    return Err(RtpMpeg4Error::AuHeaderCount {
                        expected: 1,
                        actual,
                    });
                }
                self.on_fragmented(packet.header, frag)
            }
        }
    }
}

impl RtpBufferedSequencer for RtpMpeg4GenericSequencer {
    fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        if let Some(order) = &mut self.interleaving {
            order.observe_sequence(sequence);
        }
        if let Some(buffer) = &mut self.fragmentation_buffer {
            buffer.account_non_media(ssrc, sequence);
        }
    }

    fn enqueue(&mut self, packet: crate::packet::RtpTrivialPacket) -> Result<(), RtpError> {
        let sequence = packet.header.sequence_number;
        if let Some(order) = &mut self.interleaving {
            order.observe_sequence(sequence);
        }
        // A new AU cannot complete the preceding fragment, even when
        // both packets have consecutive sequence numbers.
        if self
            .fragmentation_buffer
            .as_ref()
            .and_then(|buffer| buffer.pending_timestamp())
            .is_some_and(|ts| ts != packet.header.timestamp)
        {
            self.abandon_packet();
        }
        let packet = RtpMpeg4GenericPacket::decode_with_exact(
            packet.payload,
            (&self.params, &packet.header),
        )
        .inspect_err(|_| self.abandon_packet())
        .ctx(RtpError::Mpeg4SequenceFailed, |e| {
            frame!("rtp.mpeg4_decode", sequence).with_reason(e.diagnostic())
        })?;
        self.process(packet)
            .inspect_err(|e| {
                // Rejecting an excessive reorder window is not evidence
                // of loss and must not relax the next admission check.
                if !matches!(e, RtpMpeg4Error::RtpError(RtpError::ReorderCapacity)) {
                    self.abandon_packet();
                }
            })
            .ctx(RtpError::Mpeg4SequenceFailed, |e| {
                frame!("rtp.mpeg4_sequence", sequence).with_reason(e.diagnostic())
            })
    }

    fn try_dump(&mut self) -> Vec<crate::packet::sequencer::RtpBufferItem> {
        self.ready_bytes = 0;
        self.ready
            .drain(..)
            .map(|item| RtpBufferItem::Audio(RtpBufferAudioItem::AAC(item)))
            .collect()
    }

    fn output_batch_limit(&self) -> Option<usize> {
        Some(ReassemblyBudget::MAX_PACKETS)
    }

    fn visit_pending_packet_timestamps(&self, visit: &mut dyn FnMut(u32)) {
        if let Some(order) = &self.interleaving {
            order.visit_pending_packet_timestamps(visit);
        }
        if let Some(buffer) = &self.fragmentation_buffer
            && let Some(timestamp) = buffer.pending_timestamp()
        {
            visit(timestamp);
        }
    }

    fn finish(&mut self) -> Vec<RtpBufferItem> {
        if let Some(order) = &mut self.interleaving {
            order.finish(&mut self.ready);
        }
        self.fragmentation_buffer = None;
        self.try_dump()
    }
}
