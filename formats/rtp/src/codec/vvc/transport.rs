use bytes::BytesMut;
use codec_vvc::{VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcTemporalIdPlus1};
use wire_codec::{WireDecodeWith, WireEncode};

use super::{
    VvcDonMode, VvcFragment, VvcRtpPacket, VvcRtpPayload, check_count, check_header,
    packet::{FU_OVERHEAD, MIN_AP_UNITS, SIZE_BYTES},
};
use crate::{
    errors::{ReassemblyError, RtpError, RtpResult},
    header::RtpHeader,
    packet::{RtpTrivialPacket, sequencer::ReassemblyBudget},
    payload_types::RTP_ENCODING_H266,
};

/// A mode-checked packetizer for AUs supplied in decoding order.
#[derive(Debug, Default)]
pub struct VvcPacketizer {
    _private: (),
}

impl VvcPacketizer {
    pub fn try_new(mode: VvcDonMode) -> RtpResult<Self> {
        mode.require_in_order()?;
        Ok(Self { _private: () })
    }

    /// The caller supplies the first sequence number and a 90 kHz timestamp.
    /// MTU includes this RTP header (CSRCs and extensions included), excludes
    /// any outer transport or protection overhead. No padding is generated.
    /// The caller retains ownership of its sequence cursor until success.
    pub fn packetize(
        &self,
        header: &RtpHeader,
        mtu: usize,
        units: &[VvcNalUnit],
    ) -> RtpResult<Vec<RtpTrivialPacket>> {
        if units.is_empty() {
            return Err(RtpError::EmptyPayload);
        }
        check_count(units.len())?;
        let capacity = mtu
            .min(u16::MAX as usize)
            .saturating_sub(header.encoded_len());
        // P marks the final VCL fragment, even when a suffix SEI follows.
        let mut last_vcl = None;
        let mut picture = Picture::default();
        for (index, unit) in units.iter().enumerate() {
            let nal = unit.header();
            check_header(nal)?;
            if nal.nal_unit_type.is_vcl() {
                picture.accept(nal, false)?;
                last_vcl = Some(index);
            }
        }

        let mut packets = Vec::new();
        let mut budget = ReassemblyBudget::default();
        let mut emit = |payload| -> RtpResult<()> {
            let payload = VvcRtpPacket {
                donl: None,
                payload,
            }
            .encode_to_bytes()?;
            let mut h = header.clone();
            h.sequence_number = h.sequence_number.wrapping_add(packets.len() as u16);
            h.marker = false;
            let packet = RtpTrivialPacket::new(h, payload).with_padding(0);
            budget.admit(&packet)?;
            packets.push(packet);
            Ok(())
        };
        let mut index = 0;
        while index < units.len() {
            let unit = &units[index];
            if unit.encoded_len() > capacity {
                if capacity <= FU_OVERHEAD {
                    return Err(RtpError::MTUTooSmall(mtu));
                }
                let nal = unit.header();
                let last = last_vcl == Some(index);
                let data = unit.payload();
                let mut offset = 0;
                while offset < data.len() {
                    let next = (offset + capacity - FU_OVERHEAD).min(data.len());
                    let end = next == data.len();
                    emit(VvcRtpPayload::Fragment(VvcFragment {
                        start: offset == 0,
                        end,
                        picture_end: end && last,
                        fu_type: nal.nal_unit_type,
                        layer_id: nal.nuh_layer_id,
                        tid: nal.nuh_temporal_id_plus1,
                        data: data.slice(offset..next),
                    }))?;
                    offset = next;
                }
                index += 1;
                continue;
            }

            let mut len = VvcNaluHeader::LEN;
            let mut next = index;
            while let Some(candidate) = units.get(next) {
                len += SIZE_BYTES + candidate.encoded_len();
                if len > capacity {
                    break;
                }
                next += 1;
            }
            if next - index >= MIN_AP_UNITS {
                emit(VvcRtpPayload::Aggregation(units[index..next].to_vec()))?;
                index = next;
            } else {
                emit(VvcRtpPayload::Single(unit.clone()))?;
                index += 1;
            }
        }
        if let Some(last) = packets.last_mut() {
            last.header.marker = true;
        }
        Ok(packets)
    }
}

#[derive(Default)]
struct Picture {
    layer: Option<VvcLayerId>,
    tid: Option<VvcTemporalIdPlus1>,
    ended: bool,
}

impl Picture {
    fn accept(&mut self, header: VvcNaluHeader, picture_end: bool) -> RtpResult<()> {
        super::check_vcl_tid(&mut self.tid, header)?;
        if *self.layer.get_or_insert(header.nuh_layer_id) != header.nuh_layer_id {
            return Err(RtpError::VvcConfiguration("multiple VCL layers"));
        }
        if self.ended {
            return Err(RtpError::payload_field(
                "vvc.after_picture_end",
                1usize,
                0,
                0,
            ));
        }
        self.ended = picture_end;
        Ok(())
    }
}

/// Consumes already ordered primary packets from a single RTP binding.
/// Reordering and retransmission recovery belong to the upstream sequencer.
#[derive(Default)]
pub struct VvcDepacketizer {
    budget: ReassemblyBudget,
    current: Option<AccessUnit>,
}

struct AccessUnit {
    first: RtpHeader,
    units: Vec<VvcNalUnit>,
    fragment: Option<(VvcNaluHeader, BytesMut)>,
    picture: Picture,
}

impl AccessUnit {
    fn push(&mut self, unit: VvcNalUnit, picture_end: bool) -> RtpResult<()> {
        check_count(self.units.len() + 1)?;
        let nal = unit.header();
        if nal.nal_unit_type.is_vcl() {
            self.picture.accept(nal, picture_end)?;
        }
        self.units.push(unit);
        Ok(())
    }

    fn receive(&mut self, payload: VvcRtpPayload, sequence: u16) -> RtpResult<()> {
        let mismatch = ReassemblyError::FragmentMismatch {
            codec: RTP_ENCODING_H266,
            sequence,
        };
        match payload {
            VvcRtpPayload::Fragment(fu) => {
                let header = fu.header();
                if fu.start {
                    if self.fragment.is_some() {
                        return Err(mismatch.into());
                    }
                    check_count(self.units.len() + 1)?;
                    self.fragment = Some((header, BytesMut::from(fu.data.as_ref())));
                } else {
                    let (original, data) = self.fragment.as_mut().ok_or(mismatch)?;
                    if header != *original {
                        return Err(mismatch.into());
                    }
                    data.extend_from_slice(&fu.data);
                    if fu.end {
                        let (_, data) = self.fragment.take().ok_or(mismatch)?;
                        self.push(VvcNalUnit::try_new(header, data.freeze())?, fu.picture_end)?;
                    }
                }
            }
            _ if self.fragment.is_some() => return Err(mismatch.into()),
            VvcRtpPayload::Single(unit) => self.push(unit, false)?,
            VvcRtpPayload::Aggregation(units) => {
                check_count(self.units.len() + units.len())?;
                for unit in units {
                    self.push(unit, false)?;
                }
            }
        }
        Ok(())
    }
}

impl VvcDepacketizer {
    pub fn try_new(mode: VvcDonMode) -> RtpResult<Self> {
        mode.require_in_order()?;
        Ok(Self {
            budget: ReassemblyBudget::default(),
            current: None,
        })
    }

    /// An invalid packet rejects the whole AU, including its suffix. A new
    /// SSRC or timestamp drops any incomplete AU before reading the next one.
    pub fn push(&mut self, packet: &RtpTrivialPacket) -> RtpResult<Option<Vec<VvcNalUnit>>> {
        self.push_with_header(packet)
            .map(|au| au.map(|(_, units)| units))
    }

    pub(super) fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        self.budget.account_non_media(ssrc, sequence);
    }

    pub(super) fn push_with_header(
        &mut self,
        packet: &RtpTrivialPacket,
    ) -> RtpResult<Option<(RtpHeader, Vec<VvcNalUnit>)>> {
        self.receive(packet).inspect_err(|_| {
            self.budget.reject(packet.header.sequence_number);
            self.current = None;
        })
    }

    fn receive(
        &mut self,
        packet: &RtpTrivialPacket,
    ) -> RtpResult<Option<(RtpHeader, Vec<VvcNalUnit>)>> {
        self.budget.admit(packet)?;
        let h = &packet.header;
        if self
            .current
            .as_ref()
            .is_some_and(|au| (au.first.ssrc, au.first.timestamp) != (h.ssrc, h.timestamp))
        {
            self.current = None;
        }
        let continuing = self.current.is_some();
        let au = self.current.get_or_insert_with(|| AccessUnit {
            first: h.clone(),
            units: Vec::new(),
            fragment: None,
            picture: Picture::default(),
        });
        if au.first.payload_type() != h.payload_type() {
            return Err(RtpError::UnexpectedPayloadType {
                expected: au.first.payload_type(),
                received: h.payload_type(),
            });
        }
        let payload = VvcRtpPacket::decode_with_exact(packet.payload.clone(), VvcDonMode::InOrder)?;
        au.receive(payload.payload, h.sequence_number)?;
        // The first header already owns the initial contribution. Join
        // subsequent inputs only once their payload has been accepted.
        if continuing {
            au.first.origins.append(&h.origins);
        }
        if !h.marker {
            return Ok(None);
        }
        if au.fragment.is_some() {
            return Err(ReassemblyError::UnfinishedFragment {
                codec: RTP_ENCODING_H266,
                sequence: h.sequence_number,
            }
            .into());
        }
        Ok(self.current.take().map(|au| (au.first, au.units)))
    }
}
