use super::RtpMpeg4GenericPacket;
use crate::{
    codec::mpeg4_generic::{
        access_unit::{AccessUnit, AccessUnitFragment},
        errors::{RtpMpeg4Error, RtpMpeg4Result},
        parameters::rfc3640::RtpMpeg4Fmtp,
    },
    errors::RtpError,
    header::RtpHeader,
    packet::sequencer::{RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer},
};
use de_interleaving::RtpMpeg4GenericDeInterleavingBuffer;
use fragments::RtpMpeg4GenericFragmentationBuffer;
use tokio_util::either::Either;
use utils::traits::buffer::{GenericFragmentComposer, GenericSequencer};
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

pub mod de_interleaving;
pub mod fragments;

#[derive(Debug)]
pub struct RtpMpeg4GenericBufferItem {
    pub access_unit: AccessUnit,
    pub rtp_header: RtpHeader,
}

pub struct RtpMpeg4GenericSequencer {
    params: RtpMpeg4Fmtp,
    de_interleaving_buffer: RtpMpeg4GenericDeInterleavingBuffer,
    fragmentation_buffer: Option<RtpMpeg4GenericFragmentationBuffer>,
}

impl RtpMpeg4GenericSequencer {
    pub fn new(param: RtpMpeg4Fmtp, capacity: usize, initial_buffer_size: usize) -> Self {
        let de_interleaving_buffer = RtpMpeg4GenericDeInterleavingBuffer::new(
            capacity,
            param.max_displacement.unwrap_or(0),
            initial_buffer_size,
        );
        let fragmentation_buffer = if param.allow_fragmentation() {
            Some(RtpMpeg4GenericFragmentationBuffer::new(capacity))
        } else {
            None
        };
        Self {
            params: param,
            de_interleaving_buffer,
            fragmentation_buffer,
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
        let to_buffer_items = || -> Vec<_> {
            access_units
                .into_iter()
                .map(|item| RtpMpeg4GenericBufferItem {
                    rtp_header: rtp_header.clone(),
                    access_unit: item,
                })
                .collect()
        };
        self.de_interleaving_buffer.enqueue(to_buffer_items())?;
        Ok(())
    }
    fn process(&mut self, packet: RtpMpeg4GenericPacket) -> RtpMpeg4Result<()> {
        let actual = packet
            .au_header_section
            .as_ref()
            .map_or(0, |section| section.headers().len());
        if actual == 0 {
            return Err(RtpMpeg4Error::MissingAuHeaders);
        }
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
    fn enqueue(&mut self, packet: crate::packet::RtpTrivialPacket) -> Result<(), RtpError> {
        let sequence = packet.header.sequence_number;
        let packet = RtpMpeg4GenericPacket::decode_with_exact(
            packet.payload,
            (&self.params, &packet.header),
        )
        .ctx(RtpError::Mpeg4SequenceFailed, |e| {
            frame!("rtp.mpeg4_decode", sequence).with_reason(e.diagnostic())
        })?;
        self.process(packet)
            .ctx(RtpError::Mpeg4SequenceFailed, |e| {
                frame!("rtp.mpeg4_sequence", sequence).with_reason(e.diagnostic())
            })
    }

    fn try_dump(&mut self) -> Vec<crate::packet::sequencer::RtpBufferItem> {
        self.de_interleaving_buffer
            .try_dump()
            .into_iter()
            .map(|item| RtpBufferItem::Audio(RtpBufferAudioItem::AAC(item)))
            .collect()
    }
}
