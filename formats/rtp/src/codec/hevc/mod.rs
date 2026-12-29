//! RFC 7798 RTP Payload Format for High Efficiency Video Coding (`H265/90000`):
//! - **§4.4.1**: Single NAL Unit Packet (`Type` `0..=47`)
//! - **§4.4.2**: Aggregation Packet (`AP`, `Type == 48`, `[2B PayloadHdr][u16_be size + nalu]...`)
//! - **§4.4.3**: Fragmentation Unit (`FU`, `Type == 49`, `[2B PayloadHdr][1B FUHdr: S|E|FuType][slice]`)

pub mod parameters;

use std::{
    collections::{BTreeMap, HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};

use codec_common::{
    errors::{CodecCommonError, CodecCommonResult},
    video::{
        ParameterCommit, ParameterEffect, ParameterKey, ParameterKind, ParameterPhase, VideoConfig,
    },
};

use bytes::{Bytes, BytesMut};
use codec_hevc::nalu::{
    HevcAccessUnitHeaders, HevcLayerId, HevcNalUnit, HevcNaluHeader, HevcNaluType,
    HevcTemporalIdPlus1,
};
use codec_hevc::{
    errors::HevcCodecResult,
    params::{HevcPps, HevcSps, HevcVps},
};
use utils::random::{random_u16, random_u32};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{ReassemblyError, RtpError},
    header::{PayloadType, RtpHeader, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        packetizer::{
            RtpPacketizerItem, RtpPacketizerVideoItem, RtpPayloadizer, RtpTrivialPacketPacketizer,
            rtp_timestamp_from_pts_ns,
        },
        sequencer::{
            PacketOrigins, ParameterBinding, ParameterChanges, ParameterOrigin, ParameterOrigins,
            RtpBufferItem, RtpBufferVideoItem, RtpBufferedSequencer, RtpTrivialSequencer,
            drain_ordered,
        },
    },
    payload_types::rtp_payload_type::HEVC_VIDEO,
};

pub use parameters::RtpHevcFmtp;

pub const HEVC_RTP_CLOCK_RATE: u64 = 90_000;
pub const HEVC_RTP_AP_TYPE: u8 = 48;
pub const HEVC_RTP_FU_TYPE: u8 = 49;
pub const HEVC_RTP_PACI_TYPE: u8 = 50;

const FU_OVERHEAD_LEN: usize = 3; // 2-byte PayloadHdr + 1-byte FU Header

/// Normative 1-byte RFC 7798 §4.4.3 Fragmentation Unit header (`S | E | FuType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HevcFuHeader {
    pub start: bool,
    pub end: bool,
    pub fu_type: HevcNaluType,
}

impl HevcFuHeader {
    pub fn from_byte(b: u8) -> Result<Self, RtpError> {
        let start = (b & 0x80) != 0;
        let end = (b & 0x40) != 0;
        if start && end {
            return Err(RtpError::payload_field("hevc.fu_flags", b >> 6, 0, 2));
        }
        let raw_type = b & 0x3F;
        check_media_type(raw_type)?;
        Ok(Self {
            start,
            end,
            fu_type: HevcNaluType::from_6bits(raw_type),
        })
    }

    #[inline]
    pub const fn to_byte(self) -> u8 {
        ((self.start as u8) << 7) | ((self.end as u8) << 6) | (self.fu_type.as_u8() & 0x3F)
    }
}

impl TryFrom<u8> for HevcFuHeader {
    type Error = RtpError;

    #[inline]
    fn try_from(byte: u8) -> Result<Self, Self::Error> {
        Self::from_byte(byte)
    }
}

impl From<HevcFuHeader> for u8 {
    #[inline]
    fn from(header: HevcFuHeader) -> Self {
        header.to_byte()
    }
}

/// Decoded RFC 7798 §4.4 HEVC RTP payload packet structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HevcRtpPacket {
    /// §4.4.1 Single NAL Unit packet (`Type` `0..=47`).
    SingleNalu(HevcNalUnit),
    /// §4.4.2 Aggregation Packet (`Type == 48`, without DONL).
    Aggregation(Vec<HevcNalUnit>),
    /// §4.4.3 Fragmentation Unit (`Type == 49`, without DONL).
    Fragmentation {
        layer_id: HevcLayerId,
        temporal_id_plus1: HevcTemporalIdPlus1,
        fu_header: HevcFuHeader,
        fragment: Bytes,
    },
    /// §4.4.4 Payload Content Information (`Type == 50`).
    Paci(Bytes),
}

impl HevcRtpPacket {
    pub fn decode_payload(payload: Bytes) -> Result<Self, RtpError> {
        let bytes = payload.len();
        let mut reader = ByteReader::from_bytes(payload);
        let payload_hdr = HevcNaluHeader::decode(&mut reader)
            .ctx(RtpError::HevcSequenceFailed, |error| {
                frame!("rtp.hevc_header", bytes).with_reason(error.diagnostic())
            })?;
        match payload_hdr.nal_unit_type.as_u8() {
            0..=47 => Ok(Self::SingleNalu(HevcNalUnit::new(
                payload_hdr,
                reader.read_remaining_bytes(),
            ))),
            HEVC_RTP_AP_TYPE => {
                let mut units = Vec::new();
                while !reader.is_empty() {
                    let index = units.len();
                    check_nalu_count(index + 1)?;
                    let offset = bytes - reader.remaining();
                    let size = reader
                        .read_u16_be()
                        .ctx(RtpError::HevcSequenceFailed, |error| {
                            frame!("rtp.hevc_ap_length", index, offset)
                                .with_reason(error.diagnostic())
                        })? as usize;
                    let unit =
                        reader
                            .read_bytes(size)
                            .ctx(RtpError::HevcSequenceFailed, |error| {
                                frame!("rtp.hevc_ap_data", index, offset, size)
                                    .with_reason(error.diagnostic())
                            })?;
                    let nalu = HevcNalUnit::decode_exact(unit).ctx(
                        RtpError::HevcSequenceFailed,
                        |error| {
                            frame!("rtp.hevc_ap_unit", index, offset, size)
                                .with_reason(error.diagnostic())
                        },
                    )?;
                    check_media_type(nalu.header.nal_unit_type.as_u8())?;
                    units.push(nalu);
                }
                if units.is_empty() {
                    return Err(RtpError::EmptyPayload);
                }
                Ok(Self::Aggregation(units))
            }
            HEVC_RTP_FU_TYPE => {
                let raw = reader
                    .read_u8()
                    .ctx(RtpError::HevcSequenceFailed, |error| {
                        frame!("rtp.hevc_fu_header", bytes).with_reason(error.diagnostic())
                    })?;
                let fu_header = HevcFuHeader::try_from(raw)?;
                let fragment = reader.read_remaining_bytes();
                if fragment.is_empty() {
                    return Err(RtpError::EmptyPayload);
                }
                Ok(Self::Fragmentation {
                    layer_id: payload_hdr.layer_id,
                    temporal_id_plus1: payload_hdr.temporal_id_plus1,
                    fu_header,
                    fragment,
                })
            }
            HEVC_RTP_PACI_TYPE => Ok(Self::Paci(reader.read_remaining_bytes())),
            kind => Err(RtpError::UnsupportedHevcPayload { kind }),
        }
    }
}

// Independently limit small NAL units expanded out of aggregation packets.
fn check_nalu_count(count: usize) -> Result<(), RtpError> {
    const MAX_NALUS: usize = 16_384;
    if count > MAX_NALUS {
        return Err(RtpError::payload_field(
            "hevc.nalu_count",
            count,
            1,
            MAX_NALUS,
        ));
    }
    Ok(())
}

fn check_media_type(kind: u8) -> Result<(), RtpError> {
    if kind >= HEVC_RTP_AP_TYPE {
        return Err(RtpError::payload_field("hevc.nalu_type", kind, 0, 47));
    }
    Ok(())
}

fn validate_parameter_set(nalu: &HevcNalUnit) -> HevcCodecResult<Option<ParameterKey>> {
    if nalu.header.layer_id != HevcLayerId::BASE {
        return Ok(None);
    }
    Ok(Some(match nalu.header.nal_unit_type {
        HevcNaluType::VpsNut => {
            ParameterKey::new(ParameterKind::Vps, HevcVps::try_from(nalu)?.vps_id.get())
        }
        HevcNaluType::SpsNut => {
            ParameterKey::new(ParameterKind::Sps, HevcSps::try_from(nalu)?.sps_id.get())
        }
        HevcNaluType::PpsNut => {
            ParameterKey::new(ParameterKind::Pps, HevcPps::try_from(nalu)?.pps_id.get())
        }
        _ => return Ok(None),
    }))
}

#[derive(Clone, Copy, Debug)]
struct Member {
    key: ParameterKey,
    /// None until the entire dependency-checked batch commits.
    version: Option<u64>,
}

#[derive(Debug, Default, Clone)]
struct ParameterInputs {
    origins: ParameterOrigins,
    members: BTreeMap<usize, Member>,
}

#[derive(Debug, Default, Clone)]
struct ParameterBatch {
    units: Vec<HevcNalUnit>,
    inputs: ParameterInputs,
}

impl ParameterBatch {
    /// Replacing one HEVC kind replaces its whole list. A cached list keeps
    /// its versions, including while a dependent replacement is pending.
    /// Validation has already rejected conflicting duplicate IDs in a list.
    fn commit(&mut self, previous: &Self, version: &mut u64, changes: &mut ParameterChanges) {
        // A repeat has its own packet in the journal, but the selected
        // installation keeps its original packet, including across epochs.
        struct Installation<'a> {
            unit: &'a HevcNalUnit,
            version: u64,
            source: ParameterOrigin,
        }

        let mut active = HashMap::new();
        let retained = self
            .inputs
            .members
            .values()
            .map(|m| m.key)
            .collect::<HashSet<_>>();
        for (&index, member) in &previous.inputs.members {
            let Some(installed) = member.version else {
                continue;
            };
            let Entry::Vacant(slot) = active.entry(member.key) else {
                continue;
            };
            slot.insert(Installation {
                unit: &previous.units[index],
                version: installed,
                source: previous.inputs.origins.at(index),
            });
            if !retained.contains(&member.key) {
                // The first declaration of this kind selected a replacement
                // list. Removed IDs have no output position in that list.
                let source = self
                    .inputs
                    .members
                    .iter()
                    .find(|(_, new)| new.key.kind == member.key.kind)
                    .map_or(ParameterOrigin::Unavailable, |(&i, _)| {
                        self.inputs.origins.at(i)
                    });
                changes.push(ParameterCommit {
                    effect: ParameterEffect::Invalidated(member.key),
                    phase: ParameterPhase::Prefix,
                    version: *version,
                    source,
                    sample_ordinal: None,
                    config_ordinal: None,
                });
            }
        }
        let mut owners = ParameterOrigins::default();
        for (index, unit) in self.units.iter().enumerate() {
            let source = self.inputs.origins.at(index);
            let Some(member) = self.inputs.members.get_mut(&index) else {
                // Already present when observation began.
                owners.push(index, source);
                continue;
            };
            if let Some(installed) = member.version {
                // A cached list contributes no new decision.
                owners.push(index, source);
                owners.bind(index, installed);
                continue;
            }
            let key = member.key;
            let (effect, installed) = match active.entry(key) {
                Entry::Occupied(slot) if slot.get().unit == unit => {
                    (ParameterEffect::Unchanged(key), slot.into_mut())
                }
                slot => {
                    *version += 1;
                    let owner = slot.insert_entry(Installation {
                        unit,
                        version: *version,
                        source: source.clone(),
                    });
                    (ParameterEffect::Installed(key), owner.into_mut())
                }
            };
            changes.push(ParameterCommit {
                effect,
                phase: ParameterPhase::Prefix,
                version: *version,
                source,
                sample_ordinal: None,
                config_ordinal: None,
            });
            member.version = Some(installed.version);
            owners.push(index, installed.source.clone());
            owners.bind(index, installed.version);
        }
        self.inputs.origins = owners;
    }
}

/// Keep the latest complete layer-zero parameter batch for each kind.
/// Other layers stay in the access unit. They cannot replace the base prefix.
#[derive(Debug, Default, Clone)]
struct ParameterSets {
    prefix: ParameterBatch,
    pending: Option<ParameterBatch>,
    config: Option<Arc<(Vec<u8>, VideoConfig)>>,
    version: u64,
    changes: ParameterChanges,
}

impl ParameterSets {
    fn take_binding(&mut self, is_irap: bool) -> ParameterBinding {
        let mut binding = ParameterBinding {
            prefix: std::mem::take(&mut self.changes),
            ..Default::default()
        };
        if self.config.is_some() {
            binding.version = self.version;
            binding.config = self.prefix.inputs.origins.clone();
            if is_irap {
                binding.inserted_prefix = self.prefix.units.len();
            }
        } else if is_irap {
            // Before the first complete hvcC, cached VPS/SPS declarations
            // are carried by the IRAP itself.
            binding.sample = self.prefix.inputs.origins.clone();
        }
        binding
    }

    fn update(
        &mut self,
        units: &mut Vec<HevcNalUnit>,
        inputs: Option<&ParameterInputs>,
    ) -> CodecCommonResult<()> {
        let Some(first) = units.iter().find(|n| {
            n.header.layer_id == HevcLayerId::BASE && n.header.nal_unit_type.is_parameter_set()
        }) else {
            return Ok(());
        };
        let first_kind = first.header.nal_unit_type;
        let previous = self.pending.as_ref().unwrap_or(&self.prefix);
        let mut prefix = ParameterBatch::default();
        let mut collect = |kind| -> HevcCodecResult<Vec<Bytes>> {
            let matches = |n: &HevcNalUnit| {
                n.header.layer_id == HevcLayerId::BASE && n.header.nal_unit_type == kind
            };
            let (source, origins) = if units.iter().any(matches) {
                (&*units, inputs)
            } else {
                (&previous.units, inputs.map(|_| &previous.inputs))
            };
            source
                .iter()
                .enumerate()
                .filter(|(_, n)| matches(n))
                .map(|(index, n)| {
                    if let Some(inputs) = origins {
                        let ordinal = prefix.units.len();
                        prefix
                            .inputs
                            .origins
                            .push(ordinal, inputs.origins.at(index));
                        if let Some(member) = inputs.members.get(&index) {
                            prefix.inputs.members.insert(ordinal, *member);
                        }
                    }
                    prefix.units.push(n.clone());
                    n.encode_to_bytes()
                })
                .collect()
        };
        let config = match VideoConfig::from_inband_hevc(
            &collect(HevcNaluType::VpsNut)?,
            &collect(HevcNaluType::SpsNut)?,
            &collect(HevcNaluType::PpsNut)?,
        ) {
            // A parameter-only update of a single kind may precede its
            // dependency. Keep it out of the active prefix until it resolves.
            Err(CodecCommonError::MissingHevcReference { .. })
                if units.iter().all(|n| {
                    n.header.layer_id == HevcLayerId::BASE && n.header.nal_unit_type == first_kind
                }) =>
            {
                self.pending = Some(prefix);
                units.clear();
                return Ok(());
            }
            result => result?,
        };
        if inputs.is_some() {
            prefix.commit(&self.prefix, &mut self.version, &mut self.changes);
            if config.is_some() {
                self.changes.select();
            }
        }
        self.prefix = prefix;
        self.pending = None;
        self.config = config.map(Arc::new);
        units.retain(|n| {
            n.header.layer_id != HevcLayerId::BASE || !n.header.nal_unit_type.is_parameter_set()
        });
        Ok(())
    }
}

/// Reassembled HEVC access unit output by [`RtpHevcSequencer`].
#[derive(Debug, Clone)]
pub struct RtpHevcBufferItem {
    pub rtp_header: RtpHeader,
    /// Random-access units include the complete, validated parameter prefix.
    pub nal_units: Vec<HevcNalUnit>,
    pub is_irap: bool,
    config: Option<Arc<(Vec<u8>, VideoConfig)>>,
    pub parameters: ParameterBinding,
}

impl RtpHevcBufferItem {
    /// Snapshot at this unit. A later update in the same drain cannot change it.
    pub fn inband_config(&self) -> Option<&(Vec<u8>, VideoConfig)> {
        self.config.as_deref()
    }
}

/// RFC 7798 HEVC RTP packetizer supporting Single NALU (`0..=47`), `AP` (`48`), and `FU` (`49`).
#[derive(Debug, Clone)]
pub struct RtpHevcPacketizer {
    header: RtpHeader,
    mtu: usize,
    nal_units: Vec<HevcNalUnit>,
    parameters: ParameterSets,
    origin_ns: Option<u64>,
    base_rtp_ts: u32,
    frame_timestamp_ns: u64,
}

impl RtpHevcPacketizer {
    pub fn new(mtu: usize, ssrc: u32, payload_type: PayloadType) -> Self {
        let header = RtpHeaderBuilder::new(payload_type)
            .sequence_number(random_u16())
            .timestamp(random_u32())
            .ssrc(ssrc)
            .build();
        let base_rtp_ts = header.timestamp;
        Self {
            header,
            mtu,
            nal_units: Vec::new(),
            parameters: ParameterSets::default(),
            origin_ns: None,
            base_rtp_ts,
            frame_timestamp_ns: 0,
        }
    }

    pub fn with_mtu_and_ssrc(mtu: usize, ssrc: u32) -> Self {
        Self::new(
            mtu,
            ssrc,
            HEVC_VIDEO.try_into().expect("static RTP payload type"),
        )
    }

    fn encode_ap(batch: &[HevcNalUnit]) -> Result<Bytes, RtpError> {
        let min_layer = batch
            .iter()
            .map(|n| n.header.layer_id)
            .min()
            .unwrap_or(HevcLayerId::BASE);
        let min_tid = batch
            .iter()
            .map(|n| n.header.temporal_id_plus1)
            .min()
            .unwrap_or(HevcTemporalIdPlus1::TID0);
        let ap_hdr = HevcNaluHeader {
            nal_unit_type: HevcNaluType::Unspecified(HEVC_RTP_AP_TYPE),
            layer_id: min_layer,
            temporal_id_plus1: min_tid,
        };
        let total_len =
            HevcNaluHeader::LEN + batch.iter().map(|n| 2 + n.encoded_len()).sum::<usize>();
        let mut buf = BytesMut::with_capacity(total_len);
        {
            let mut w = ByteWriter::new(&mut buf);
            ap_hdr
                .encode(&mut w)
                .ctx(RtpError::HevcPacketizationFailed, |error| {
                    frame!("rtp.hevc_ap_header", count = batch.len())
                        .with_reason(error.diagnostic())
                })?;
            for (index, nalu) in batch.iter().enumerate() {
                let len = u16::try_from(nalu.encoded_len()).map_err(|_| {
                    RtpError::payload_field(
                        "hevc.ap_bytes",
                        nalu.encoded_len(),
                        HevcNaluHeader::LEN,
                        u16::MAX as usize,
                    )
                })?;
                w.write_u16_be(len);
                nalu.encode(&mut w)
                    .ctx(RtpError::HevcPacketizationFailed, |error| {
                        frame!("rtp.hevc_ap_unit", index, bytes = len)
                            .with_reason(error.diagnostic())
                    })?;
            }
        }
        Ok(buf.freeze())
    }
}

impl RtpPayloadizer for RtpHevcPacketizer {
    type Frame = Vec<HevcNalUnit>;
    type Error = RtpError;

    fn payloadize(
        &mut self,
        nalus: Self::Frame,
        max_payload_len: usize,
        out: &mut Vec<(bool, Bytes)>,
    ) -> Result<(), Self::Error> {
        if max_payload_len <= FU_OVERHEAD_LEN + 1 {
            return Err(RtpError::MTUTooSmall(max_payload_len));
        }
        if nalus.is_empty() {
            return Ok(());
        }

        let start_idx = out.len();
        let mut ap_batch: Vec<HevcNalUnit> = Vec::new();
        let mut ap_bytes: usize = HevcNaluHeader::LEN;

        let flush_ap = |batch: &mut Vec<HevcNalUnit>,
                        ap_len: &mut usize,
                        dst: &mut Vec<(bool, Bytes)>|
         -> Result<(), RtpError> {
            if batch.is_empty() {
                return Ok(());
            }
            if batch.len() == 1 {
                let single = batch.pop().unwrap();
                let bytes =
                    single
                        .encode_to_bytes()
                        .ctx(RtpError::HevcPacketizationFailed, |error| {
                            frame!("rtp.hevc_single", max_payload_len)
                                .with_reason(error.diagnostic())
                        })?;
                dst.push((false, bytes));
            } else {
                let bytes = Self::encode_ap(batch)?;
                batch.clear();
                dst.push((false, bytes));
            }
            *ap_len = HevcNaluHeader::LEN;
            Ok(())
        };

        for nalu in nalus {
            let nalu_len = nalu.encoded_len();
            if nalu_len <= max_payload_len && nalu_len <= u16::MAX as usize {
                // Can this NALU join the current AP batch?
                let candidate_ap_len = if ap_batch.is_empty() {
                    // Single NALU costs `nalu_len`; AP of >=2 costs `2 + sum(2 + len)`
                    HevcNaluHeader::LEN + 2 + nalu_len
                } else {
                    ap_bytes + 2 + nalu_len
                };
                if candidate_ap_len <= max_payload_len {
                    ap_bytes = candidate_ap_len;
                    ap_batch.push(nalu);
                    continue;
                }
                flush_ap(&mut ap_batch, &mut ap_bytes, out)?;
                if HevcNaluHeader::LEN + 2 + nalu_len <= max_payload_len {
                    ap_bytes = HevcNaluHeader::LEN + 2 + nalu_len;
                    ap_batch.push(nalu);
                } else {
                    let bytes =
                        nalu.encode_to_bytes()
                            .ctx(RtpError::HevcPacketizationFailed, |error| {
                                frame!("rtp.hevc_single", max_payload_len)
                                    .with_reason(error.diagnostic())
                            })?;
                    out.push((false, bytes));
                }
            } else {
                // Oversized NALU -> RFC 7798 §4.4.3 Fragmentation Units (`FU`, Type = 49)
                flush_ap(&mut ap_batch, &mut ap_bytes, out)?;
                let fu_payload_hdr = HevcNaluHeader {
                    nal_unit_type: HevcNaluType::Unspecified(HEVC_RTP_FU_TYPE),
                    layer_id: nalu.header.layer_id,
                    temporal_id_plus1: nalu.header.temporal_id_plus1,
                }
                .to_bytes();
                let max_frag = max_payload_len - FU_OVERHEAD_LEN;
                let body = &nalu.payload;
                if body.len() <= max_frag {
                    // Edge case where `nalu_len == max_payload_len + 1`: force at least 2 fragments so !(S && E)
                    let mid = (body.len() / 2).max(1);
                    for (idx, slice) in [&body[..mid], &body[mid..]].into_iter().enumerate() {
                        let fu_hdr = HevcFuHeader {
                            start: idx == 0,
                            end: idx == 1,
                            fu_type: nalu.header.nal_unit_type,
                        };
                        let mut buf = BytesMut::with_capacity(FU_OVERHEAD_LEN + slice.len());
                        buf.extend_from_slice(&fu_payload_hdr);
                        buf.extend_from_slice(&[fu_hdr.to_byte()]);
                        buf.extend_from_slice(slice);
                        out.push((false, buf.freeze()));
                    }
                } else {
                    let mut offset = 0usize;
                    while offset < body.len() {
                        let end = (offset + max_frag).min(body.len());
                        let fu_hdr = HevcFuHeader {
                            start: offset == 0,
                            end: end == body.len(),
                            fu_type: nalu.header.nal_unit_type,
                        };
                        let mut buf = BytesMut::with_capacity(FU_OVERHEAD_LEN + (end - offset));
                        buf.extend_from_slice(&fu_payload_hdr);
                        buf.extend_from_slice(&[fu_hdr.to_byte()]);
                        buf.extend_from_slice(&body[offset..end]);
                        out.push((false, buf.freeze()));
                        offset = end;
                    }
                }
            }
        }
        flush_ap(&mut ap_batch, &mut ap_bytes, out)?;
        if out.len() > start_idx
            && let Some(last) = out.last_mut()
        {
            last.0 = true;
        }
        Ok(())
    }
}

impl RtpTrivialPacketPacketizer for RtpHevcPacketizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        self.base_rtp_ts = header.timestamp;
        self.header = header;
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        if self.frame_timestamp_ns != timestamp {
            self.discard_unbuilt();
        }
        self.frame_timestamp_ns = timestamp;
    }

    fn discard_unbuilt(&mut self) {
        self.nal_units.clear();
    }

    fn get_rtp_clockrate(&self) -> u64 {
        HEVC_RTP_CLOCK_RATE
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError> {
        let mut nalus = match item {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(hevc_item)) => hevc_item.nalus,
            _ => return Err(RtpError::WrongPacketizer { expected: "hevc" }),
        };
        check_nalu_count(self.nal_units.len() + nalus.len())?;
        for (index, nalu) in nalus.iter().enumerate() {
            check_media_type(nalu.header.nal_unit_type.as_u8())?;
            validate_parameter_set(nalu).ctx(RtpError::HevcPacketizationFailed, |error| {
                frame!(
                    "rtp.hevc_parameter_set",
                    index,
                    kind = nalu.header.nal_unit_type.as_u8()
                )
                .with_reason(error.diagnostic())
            })?;
        }
        let count = nalus.len();
        self.parameters
            .update(&mut nalus, None)
            .ctx(RtpError::HevcPacketizationFailed, |e| {
                frame!("rtp.hevc_configuration", count).with_reason(e.diagnostic())
            })?;
        self.nal_units.extend(nalus);
        Ok(())
    }

    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        if self.nal_units.is_empty() {
            return Ok(Vec::new());
        }
        let capacity = (self.mtu & !3).saturating_sub(self.header.encoded_len());
        if capacity <= FU_OVERHEAD_LEN + 8 {
            return Err(RtpError::MTUTooSmall(self.mtu));
        }

        let has_irap = HevcAccessUnitHeaders::from_nalus(&self.nal_units).is_random_access();
        let mut frame_nalus = if has_irap {
            self.parameters.prefix.units.clone()
        } else {
            Vec::new()
        };
        frame_nalus.append(&mut self.nal_units);

        let mut payloads = Vec::new();
        self.payloadize(frame_nalus, capacity, &mut payloads)?;

        let base_wc = *self.origin_ns.get_or_insert(self.frame_timestamp_ns);
        let rtp_ts = rtp_timestamp_from_pts_ns(
            self.frame_timestamp_ns,
            base_wc,
            u64::from(self.base_rtp_ts),
            HEVC_RTP_CLOCK_RATE,
        );

        let mut packets = Vec::with_capacity(payloads.len());
        for (marker, payload) in payloads {
            let mut pkt_hdr = self.header.clone();
            pkt_hdr.timestamp = rtp_ts;
            pkt_hdr.marker = marker;
            self.header.sequence_number = self.header.sequence_number.wrapping_add(1);
            packets.push(RtpTrivialPacket::new(pkt_hdr, payload));
        }
        Ok(packets)
    }
}

#[derive(Debug)]
struct InProgressHevcAccessUnit {
    first_header: RtpHeader,
    nal_units: Vec<HevcNalUnit>,
    fragment: Option<(HevcNaluHeader, BytesMut, Option<PacketOrigins>)>,
    parameter_epoch: Option<u64>,
    parameter_nals: ParameterInputs,
}

impl InProgressHevcAccessUnit {
    fn push(
        &mut self,
        nalu: HevcNalUnit,
        sequence: u16,
        packet_nal: usize,
        origins: &PacketOrigins,
    ) -> Result<(), RtpError> {
        check_nalu_count(self.nal_units.len() + 1)?;
        let key = validate_parameter_set(&nalu).ctx(RtpError::HevcSequenceFailed, |error| {
            frame!(
                "rtp.hevc_parameter_set",
                sequence,
                index = self.nal_units.len(),
                kind = nalu.header.nal_unit_type.as_u8()
            )
            .with_reason(error.diagnostic())
        })?;
        if let (Some(epoch), Some(key)) = (self.parameter_epoch, key) {
            self.parameter_nals
                .members
                .insert(self.nal_units.len(), Member { key, version: None });
            self.parameter_nals.origins.push(
                self.nal_units.len(),
                ParameterOrigin::from_packets(epoch, packet_nal, origins),
            );
        }
        self.nal_units.push(nalu);
        Ok(())
    }

    fn receive(
        &mut self,
        packet: HevcRtpPacket,
        sequence: u16,
        origins: &PacketOrigins,
    ) -> Result<(), RtpError> {
        let mismatch = ReassemblyError::FragmentMismatch {
            codec: "hevc",
            sequence,
        };
        let continuation =
            matches!(&packet, HevcRtpPacket::Fragmentation { fu_header, .. } if !fu_header.start);
        if continuation != self.fragment.is_some() {
            return Err(mismatch.into());
        }
        match packet {
            HevcRtpPacket::SingleNalu(nalu) => self.push(nalu, sequence, 0, origins)?,
            HevcRtpPacket::Aggregation(nalus) => {
                for (index, nalu) in nalus.into_iter().enumerate() {
                    self.push(nalu, sequence, index, origins)?;
                }
            }
            HevcRtpPacket::Fragmentation {
                layer_id,
                temporal_id_plus1,
                fu_header,
                fragment,
            } => {
                let header = HevcNaluHeader {
                    nal_unit_type: fu_header.fu_type,
                    layer_id,
                    temporal_id_plus1,
                };
                if let Some((first, mut buf, mut parts)) = self.fragment.take() {
                    if first != header {
                        return Err(mismatch.into());
                    }
                    buf.extend_from_slice(&fragment);
                    if let Some(parts) = &mut parts {
                        parts.append(origins);
                    }
                    if fu_header.end {
                        self.push(
                            HevcNalUnit::new(first, buf.freeze()),
                            sequence,
                            0,
                            &parts.unwrap_or_default(),
                        )?;
                    } else {
                        self.fragment = Some((first, buf, parts));
                    }
                } else {
                    // A known contributor can arrive after an unobserved
                    // start. PacketOrigins stays inline while unobserved.
                    let parts = (header.layer_id == HevcLayerId::BASE
                        && header.nal_unit_type.is_parameter_set())
                    .then(|| origins.clone());
                    self.fragment = Some((header, BytesMut::from(fragment.as_ref()), parts));
                }
            }
            HevcRtpPacket::Paci(_) => {
                return Err(RtpError::UnsupportedHevcPayload {
                    kind: HEVC_RTP_PACI_TYPE,
                });
            }
        }
        Ok(())
    }
}

/// RFC 7798 HEVC RTP jitter-buffer sequencer & access-unit reassembler (`Single NALU` + `AP` + `FU`).
#[derive(Debug)]
pub struct RtpHevcSequencer {
    seq: RtpTrivialSequencer,
    current_au: Option<InProgressHevcAccessUnit>,
    parameters: ParameterSets,
    parameter_epoch: Option<u64>,
    budget: crate::packet::sequencer::ReassemblyBudget,
    ready: Vec<RtpBufferItem>,
}

impl RtpHevcSequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new(capacity, initial_buffer_packets),
            parameter_epoch: None,
            current_au: None,
            parameters: ParameterSets::default(),
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_realtime(capacity: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new_realtime(capacity),
            parameter_epoch: None,
            current_au: None,
            parameters: ParameterSets::default(),
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_passthru() -> Self {
        Self {
            seq: RtpTrivialSequencer::new_passthru(),
            parameter_epoch: None,
            current_au: None,
            parameters: ParameterSets::default(),
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    fn flush_current_au(&mut self) -> Result<(), RtpError> {
        let Some(mut au) = self.current_au.take() else {
            return Ok(());
        };
        self.parameters
            .update(
                &mut au.nal_units,
                au.parameter_epoch.map(|_| &au.parameter_nals),
            )
            .ctx(RtpError::HevcSequenceFailed, |e| {
                frame!(
                    "rtp.hevc_configuration",
                    sequence = au.first_header.sequence_number,
                    timestamp = au.first_header.timestamp
                )
                .with_reason(e.diagnostic())
            })?;
        if au.nal_units.is_empty() {
            return Ok(());
        }
        let is_irap = HevcAccessUnitHeaders::from_nalus(&au.nal_units).is_random_access();
        if is_irap {
            au.nal_units
                .splice(..0, self.parameters.prefix.units.iter().cloned());
        }
        self.ready
            .push(RtpBufferItem::Video(RtpBufferVideoItem::Hevc(
                RtpHevcBufferItem {
                    rtp_header: au.first_header,
                    nal_units: au.nal_units,
                    is_irap,
                    config: self.parameters.config.clone(),
                    parameters: self.parameters.take_binding(is_irap),
                },
            )));
        Ok(())
    }

    fn process_ordered_packet(&mut self, pkt: RtpTrivialPacket) -> Result<(), RtpError> {
        self.budget.admit(&pkt)?;
        if self.current_au.as_ref().is_some_and(|unit| {
            unit.first_header.ssrc != pkt.header.ssrc
                || unit.first_header.timestamp != pkt.header.timestamp
        }) {
            self.current_au = None;
        }
        let sequence = pkt.header.sequence_number;
        let bytes = pkt.payload.len();
        let packet = HevcRtpPacket::decode_payload(pkt.payload)
            .ctx(RtpError::HevcSequenceFailed, |error| {
                frame!("rtp.hevc_payload", sequence, bytes).with_reason(error.diagnostic())
            })?;
        if let Some(current) = &mut self.current_au {
            current.first_header.origins.append(&pkt.header.origins);
        }
        let au = self
            .current_au
            .get_or_insert_with(|| InProgressHevcAccessUnit {
                first_header: pkt.header.clone(),
                nal_units: Vec::new(),
                fragment: None,
                parameter_epoch: self.parameter_epoch,
                parameter_nals: ParameterInputs::default(),
            });
        au.receive(packet, sequence, &pkt.header.origins)?;
        if pkt.header.marker {
            if au.fragment.is_some() {
                return Err(ReassemblyError::UnfinishedFragment {
                    codec: "hevc",
                    sequence,
                }
                .into());
            }
            self.flush_current_au()?;
        }
        Ok(())
    }
}

impl RtpBufferedSequencer for RtpHevcSequencer {
    fn begin_parameter_epoch(&mut self, epoch: u64) {
        self.parameter_epoch = Some(epoch);
        if let Some(au) = &mut self.current_au {
            au.parameter_epoch.get_or_insert(epoch);
        }
    }

    fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        self.budget.account_non_media(ssrc, sequence);
    }

    fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        let queued = self.seq.enqueue(packet);
        let drained = drain_ordered(self.seq.try_dump(), |pkt| {
            let sequence = pkt.header.sequence_number;
            self.process_ordered_packet(pkt).inspect_err(|_| {
                self.budget.reject(sequence);
                self.current_au = None;
            })
        });
        queued.and(drained)
    }

    fn try_dump(&mut self) -> Vec<RtpBufferItem> {
        std::mem::take(&mut self.ready)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use codec_common::video::HevcVideoConfig;
    use codec_hevc::{
        params::{HevcPps, HevcSps, HevcVps},
        ptl::HevcProfileTierLevel,
    };

    use super::*;
    use crate::packet::packetizer::RtpTrivialPacketizerHevcItem;

    fn sample_hevc_config() -> (HevcVps, HevcSps, HevcPps, HevcVideoConfig) {
        let ptl = HevcProfileTierLevel::default();
        let vps = HevcVps {
            profile_tier_level: ptl.into(),
            ..Default::default()
        };
        let sps = HevcSps::minimal_main(
            NonZeroU32::new(1280).unwrap(),
            NonZeroU32::new(720).unwrap(),
            ptl,
        );
        let pps = HevcPps::default();
        let cfg = HevcVideoConfig {
            vps: Some(vps.clone()),
            sps: Some(sps.clone()),
            pps: Some(pps),
            hvcc: None,
        };
        (vps, sps, pps, cfg)
    }

    #[test]
    fn failed_build_keeps_the_batch_retryable_until_a_new_timestamp() {
        let mut p = RtpHevcPacketizer::with_mtu_and_ssrc(16, 42);
        let header = p.rtp_header().clone();
        let frame = || {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(RtpTrivialPacketizerHevcItem {
                nalus: vec![HevcNalUnit::new(
                    HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                    Bytes::from_static(&[0x80]),
                )],
            }))
        };
        p.set_frame_timestamp_ns(0);
        p.packetize(frame()).unwrap();
        for _ in 0..2 {
            assert!(matches!(p.build(), Err(RtpError::MTUTooSmall(16))));
            assert_eq!(p.rtp_header().sequence_number, header.sequence_number);
        }
        p.set_frame_timestamp_ns(1_000_000_000);
        p.mtu = 1200;
        p.packetize(frame()).unwrap();
        let output = p.build().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].header.sequence_number, header.sequence_number);
        assert_eq!(output[0].header.timestamp, header.timestamp);
        assert!(matches!(
            HevcRtpPacket::decode_payload(output[0].payload.clone()).unwrap(),
            HevcRtpPacket::SingleNalu(_)
        ));
    }

    fn packet(sequence: u16, timestamp: u32, marker: bool, payload: Bytes) -> RtpTrivialPacket {
        let header = RtpHeaderBuilder::new(Default::default())
            .sequence_number(sequence)
            .timestamp(timestamp)
            .marker(marker)
            .build();
        RtpTrivialPacket::new(header, payload)
    }

    #[test]
    fn repeats_keep_installation_owners_in_partial_iraps_and_complete_records() {
        fn send(seq: &mut RtpHevcSequencer, number: u16, bytes: &Bytes) {
            let mut input = packet(number, u32::from(number), true, bytes.clone());
            input.header.origins = PacketOrigins::single(u64::from(number));
            seq.enqueue(input).unwrap();
        }

        fn irap(seq: &mut RtpHevcSequencer, number: u16) -> ParameterBinding {
            send(seq, number, &Bytes::from_static(&[0x26, 1, 0xaa]));
            let mut frames = seq.try_dump();
            assert_eq!(frames.len(), 1);
            let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = frames.pop().unwrap() else {
                panic!("expected HEVC picture")
            };
            item.parameters
        }

        let origin = |epoch, number| ParameterOrigin::Packets {
            epoch,
            packet_nal: 0,
            packets: PacketOrigins::single(number),
        };
        let (vps, sps, pps, _) = sample_hevc_config();
        let [vps, sps, pps] =
            [vps.to_nalu(), sps.to_nalu(), pps.to_nalu()].map(|nal| nal.encode_to_bytes().unwrap());
        let mut seq = RtpHevcSequencer::new_passthru();
        seq.begin_parameter_epoch(0);
        send(&mut seq, 1, &vps);
        send(&mut seq, 2, &vps);
        let mut partial = irap(&mut seq, 3);
        assert_eq!(partial.sample.entries(), &[(0, origin(0, 1))]);
        partial.prefix.bind(&partial.config, Some(&partial.sample));
        let [first, repeat] = partial.prefix.entries() else {
            panic!("expected both VPS declarations")
        };
        assert_eq!(first.sample_ordinal, Some(0));
        assert_eq!(repeat.sample_ordinal, None);
        assert_eq!(repeat.source, origin(0, 2));

        // All three kinds repeat before the first complete configuration.
        send(&mut seq, 4, &vps);
        send(&mut seq, 5, &sps);
        send(&mut seq, 6, &sps);
        send(&mut seq, 7, &pps);
        send(&mut seq, 8, &pps);
        let mut full = irap(&mut seq, 9);
        let owners = [(0, origin(0, 1)), (1, origin(0, 5)), (2, origin(0, 7))];
        assert_eq!(full.version, 3);
        assert_eq!(full.config.entries(), &owners);
        full.prefix.bind(&full.config, None);
        let [_, new_sps, same_sps, new_pps, same_pps] = full.prefix.entries() else {
            panic!("missing prefix decisions")
        };
        assert_eq!(new_sps.config_ordinal, Some(1));
        assert_eq!(new_pps.config_ordinal, Some(2));
        assert_eq!(same_sps.source, origin(0, 6));
        assert_eq!(same_pps.source, origin(0, 8));

        // A later repeat cannot turn a pre-gap installation into a new one.
        seq.begin_parameter_epoch(1);
        send(&mut seq, 10, &vps);
        send(&mut seq, 11, &sps);
        send(&mut seq, 12, &pps);
        let repeated = irap(&mut seq, 13);
        assert_eq!(repeated.version, 3);
        assert_eq!(repeated.config.entries(), &owners);
        assert_eq!(repeated.prefix.total(), 3);
        for (i, change) in repeated.prefix.entries().iter().enumerate() {
            assert!(matches!(change.effect, ParameterEffect::Unchanged(_)));
            assert_eq!(change.source, origin(1, 10 + i as u64));
        }

        // Reinstalling the original bytes after a replacement does transfer ownership.
        let size = NonZeroU32::new(128).unwrap();
        let replacement = HevcSps::minimal_main(size, size, Default::default())
            .to_nalu()
            .encode_to_bytes()
            .unwrap();
        send(&mut seq, 14, &replacement);
        send(&mut seq, 15, &sps);
        let mut restored = irap(&mut seq, 16);
        assert_eq!(restored.version, 5);
        assert_eq!(restored.config.at(1), origin(1, 15));
        restored.prefix.bind(&restored.config, None);
        let [replaced, installed] = restored.prefix.entries() else {
            panic!("expected replacement and restoration")
        };
        assert_eq!(replaced.config_ordinal, None);
        assert_eq!(installed.config_ordinal, Some(1));
    }

    #[test]
    fn bad_aggregation_identifies_the_inner_unit_and_the_actual_decode_error() {
        use codec_hevc::errors::HevcCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};
        for (suffix, operation) in [
            (&[0][..], "rtp.hevc_ap_length"),
            (&[0, 3, 0x26, 1][..], "rtp.hevc_ap_data"),
            (&[0, 2, 0x26, 0][..], "rtp.hevc_ap_unit"),
        ] {
            let mut bytes = vec![0x60, 1, 0, 3, 0x26, 1, 0xaa];
            bytes.extend_from_slice(suffix);
            let mut seq = RtpHevcSequencer::new_passthru();
            let error = seq.enqueue(packet(7, 10, true, bytes.into())).unwrap_err();
            let report = DiagnosticReport::capture(&error).to_string();
            for field in [operation, "index=1", "offset=7", "sequence=7"] {
                assert!(report.contains(field), "{report}");
            }
            if operation == "rtp.hevc_ap_unit" {
                assert!(matches!(
                    find_source::<HevcCodecError>(&error),
                    Some(HevcCodecError::InvalidTemporalIdPlus1(0))
                ));
            } else {
                assert!(find_source::<wire_codec::WireCodecError>(&error).is_some());
            }
            assert!(seq.try_dump().is_empty());
        }
    }

    #[test]
    fn invalid_fu_continuation_or_paci_drops_the_suffix_not_the_next_unit() {
        for (payload, code) in [
            (&[0x62, 9, 0x53, 0xbb][..], "rtp.fragment_mismatch"), // layer
            (&[0x62, 2, 0x53, 0xbb][..], "rtp.fragment_mismatch"), // temporal id
            (&[0x62, 1, 0x54, 0xbb][..], "rtp.fragment_mismatch"), // type
            (&[0x62, 1, 0x93, 0xbb][..], "rtp.fragment_mismatch"), // restart
            (&[0x64, 1, 0, 0][..], "rtp.hevc_unsupported_payload"),
        ] {
            let mut seq = RtpHevcSequencer::new_passthru();
            let good = Bytes::from_static(&[0x26, 1, 0xaa]);
            let first = if code == "rtp.fragment_mismatch" {
                Bytes::from_static(&[0x62, 1, 0x93, 0xaa])
            } else {
                good.clone()
            };
            seq.enqueue(packet(1, 10, false, first)).unwrap();
            let error = seq
                .enqueue(packet(2, 10, false, Bytes::from_static(payload)))
                .unwrap_err();
            assert_eq!(error.diagnostic().unwrap().code(), code);
            let suffix = seq.enqueue(packet(3, 10, true, good.clone())).unwrap_err();
            assert_eq!(suffix.diagnostic().unwrap().code(), "rtp.rejected_prefix");
            assert!(seq.try_dump().is_empty());
            seq.enqueue(packet(4, 11, true, good)).unwrap();
            assert_eq!(seq.try_dump()[0].get_sequence_number(), 4);
        }
    }

    #[test]
    fn layered_parameters_and_irap_stay_in_their_own_access_unit() {
        let (vps, sps, pps, _) = sample_hevc_config();
        let mut seq = RtpHevcSequencer::new_passthru();
        for (i, n) in [vps.to_nalu(), sps.to_nalu(), pps.to_nalu()]
            .into_iter()
            .enumerate()
        {
            seq.enqueue(packet(i as u16, 10, i == 2, n.encode_to_bytes().unwrap()))
                .unwrap();
        }
        assert!(seq.try_dump().is_empty());
        let other = Bytes::from_static(&[0x42, 9, 0x80]);
        seq.enqueue(packet(3, 20, false, other.clone())).unwrap();
        seq.enqueue(packet(4, 20, true, Bytes::from_static(&[0x26, 9, 0xab])))
            .unwrap();
        let ready = seq.try_dump();
        let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = &ready[0] else {
            panic!("missing enhancement layer")
        };
        assert!(!item.is_irap);
        assert_eq!(item.nal_units.len(), 2);
        assert_eq!(item.nal_units[0].encode_to_bytes().unwrap(), other);
        seq.enqueue(packet(5, 30, true, Bytes::from_static(&[0x26, 1, 0xab])))
            .unwrap();
        let ready = seq.try_dump();
        let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = &ready[0] else {
            panic!("missing base layer")
        };
        assert!(item.is_irap);
        assert_eq!(item.nal_units.len(), 4);
        assert_eq!(item.nal_units[1], sps.to_nalu());
    }

    #[test]
    fn rejected_unit_cannot_install_a_parameter_set_or_replay_a_previous_frame() {
        let (_, sps, _, _) = sample_hevc_config();
        let mut seq = RtpHevcSequencer::new_passthru();
        let header = HevcNalUnit::from(&sps).encode_to_bytes().unwrap();
        seq.enqueue(packet(1, 10, false, header)).unwrap();
        let error = seq
            .enqueue(packet(2, 10, true, Bytes::from_static(&[0x44, 1])))
            .unwrap_err();
        assert!(
            yams_diagnostics::find_source::<codec_hevc::errors::HevcCodecError>(&error).is_some()
        );
        assert!(seq.try_dump().is_empty());
        seq.enqueue(packet(3, 20, true, Bytes::from_static(&[0x26, 1, 0xaa])))
            .unwrap();
        let ready = seq.try_dump();
        let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = &ready[0] else {
            panic!("missing HEVC frame")
        };
        assert!(item.inband_config().is_none());
        assert_eq!(item.nal_units.len(), 1);
    }

    #[test]
    fn invalid_references_do_not_poison_the_next_irap() {
        use yams_diagnostics::{DiagnosticReport, find_source};

        let (vps, sps, mut pps, _) = sample_hevc_config();
        let good = [vps.to_nalu(), sps.to_nalu(), pps.to_nalu()];
        let idr = Bytes::from_static(&[0x26, 1, 0xaa]);
        let mut seq = RtpHevcSequencer::new_passthru();
        for (i, nalu) in good.iter().enumerate() {
            seq.enqueue(packet(i as u16, 10, false, nalu.encode_to_bytes().unwrap()))
                .unwrap();
        }
        seq.enqueue(packet(3, 10, true, idr.clone())).unwrap();
        assert_eq!(seq.try_dump().len(), 1);

        pps.sps_id = codec_hevc::params::HevcSpsId::try_new(1).unwrap();
        let invalid = pps.to_nalu();
        seq.enqueue(packet(4, 20, false, invalid.encode_to_bytes().unwrap()))
            .unwrap();
        let error = seq.enqueue(packet(5, 20, true, idr.clone())).unwrap_err();
        assert!(matches!(
            find_source::<CodecCommonError>(&error),
            Some(CodecCommonError::MissingHevcReference { target_id: 1, .. })
        ));
        let report = DiagnosticReport::capture(&error).to_string();
        for part in [
            "rtp.hevc_configuration",
            "sequence=4",
            "timestamp=20",
            "codec.hevc_reference",
        ] {
            assert!(report.contains(part), "{report}");
        }
        assert!(seq.try_dump().is_empty());
        seq.enqueue(packet(6, 30, true, idr.clone())).unwrap();
        let ready = seq.try_dump();
        let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = &ready[0] else {
            panic!()
        };
        assert_eq!(item.nal_units[..3], good);
        assert!(item.inband_config().is_some());

        let mut tx = RtpHevcPacketizer::with_mtu_and_ssrc(1200, 42);
        let video = |nalus| {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(RtpTrivialPacketizerHevcItem {
                nalus,
            }))
        };
        tx.packetize(video(good.to_vec())).unwrap();
        let err = tx
            .packetize(video(vec![sps.to_nalu(), invalid]))
            .unwrap_err();
        assert_eq!(err.diagnostic().unwrap().code(), "codec.hevc_reference");
        tx.packetize(video(vec![HevcNalUnit::decode_exact(idr).unwrap()]))
            .unwrap();
        let packets = tx.build().unwrap();
        let HevcRtpPacket::Aggregation(units) =
            HevcRtpPacket::decode_payload(packets[0].payload.clone()).unwrap()
        else {
            panic!()
        };
        assert_eq!(units[..3], good);
    }

    #[test]
    fn split_configuration_updates_do_not_replace_an_active_chain_early() {
        let (vps, mut sps, mut pps, _) = sample_hevc_config();
        let mut seq = RtpHevcSequencer::new_passthru();
        let original = [vps.to_nalu(), sps.to_nalu(), pps.to_nalu()];
        for (i, nalu) in original.iter().enumerate() {
            seq.enqueue(packet(
                i as u16,
                10,
                i == 2,
                nalu.encode_to_bytes().unwrap(),
            ))
            .unwrap();
        }
        assert!(seq.try_dump().is_empty());
        sps.sps_id = codec_hevc::params::HevcSpsId::try_new(1).unwrap();
        pps.sps_id = sps.sps_id;
        let idr = Bytes::from_static(&[0x26, 1, 0xaa]);
        seq.enqueue(packet(
            3,
            20,
            true,
            sps.to_nalu().encode_to_bytes().unwrap(),
        ))
        .unwrap();
        seq.enqueue(packet(4, 30, true, idr.clone())).unwrap();
        seq.enqueue(packet(
            5,
            40,
            false,
            pps.to_nalu().encode_to_bytes().unwrap(),
        ))
        .unwrap();
        seq.enqueue(packet(6, 40, true, idr)).unwrap();

        let frames = seq.try_dump();
        assert_eq!(frames.len(), 2);
        let expected = [original, [vps.to_nalu(), sps.to_nalu(), pps.to_nalu()]];
        for (frame, prefix) in frames.iter().zip(expected) {
            let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = frame else {
                panic!()
            };
            assert_eq!(item.nal_units[..3], prefix);
            let (_, VideoConfig::Hevc(cfg)) = item.inband_config().unwrap() else {
                panic!()
            };
            assert_eq!(cfg.sps.as_ref().unwrap().to_nalu(), prefix[1]);
        }
    }

    #[test]
    fn irap_includes_each_cached_pps_in_order() {
        let (vps, sps, mut pps, _) = sample_hevc_config();
        let first = HevcNalUnit::from(&pps);
        pps.pps_id = codec_hevc::params::HevcPpsId::try_new(1).unwrap();
        let second = HevcNalUnit::from(&pps);
        let mut packetizer = RtpHevcPacketizer::with_mtu_and_ssrc(1200, 42);
        for nalus in [
            vec![
                HevcNalUnit::from(&vps),
                HevcNalUnit::from(&sps),
                first.clone(),
                second.clone(),
            ],
            vec![HevcNalUnit::new(
                HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                Bytes::from_static(&[1, 2, 3]),
            )],
        ] {
            packetizer
                .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(
                    RtpTrivialPacketizerHevcItem { nalus },
                )))
                .unwrap();
        }
        let packets = packetizer.build().unwrap();
        let HevcRtpPacket::Aggregation(units) =
            HevcRtpPacket::decode_payload(packets[0].payload.clone()).unwrap()
        else {
            panic!()
        };
        assert_eq!(&units[2..4], &[first, second]);
        let mut seq = RtpHevcSequencer::new_passthru();
        for packet in packets {
            seq.enqueue(packet).unwrap();
        }
        let frames = seq.try_dump();
        let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = &frames[0] else {
            panic!()
        };
        assert_eq!(item.nal_units, units);
        let (_, VideoConfig::Hevc(cfg)) = item.inband_config().unwrap() else {
            panic!()
        };
        assert_eq!(cfg.hvcc.as_ref().unwrap().arrays[2].nalus.len(), 2);
    }

    #[test]
    fn test_hevc_fu_header_rejects_both_start_and_end_set() {
        assert!(HevcFuHeader::try_from(0xC0 | 19).is_err());
        let valid = HevcFuHeader::try_from(0x80 | 19).unwrap();
        assert_eq!(u8::from(valid), 0x80 | 19);
    }

    #[test]
    fn test_hevc_packetizer_ap_and_fu_fragmentation_and_sequencer_roundtrip() {
        let (vps, sps, pps, _) = sample_hevc_config();
        let vps_nalu = HevcNalUnit::from(&vps);
        let sps_nalu = HevcNalUnit::from(&sps);
        let pps_nalu = HevcNalUnit::from(&pps);

        let mut packetizer = RtpHevcPacketizer::with_mtu_and_ssrc(400, 0xCAFE_1234);
        packetizer.set_frame_timestamp_ns(100);
        // Feed parameter sets first (like MediaFrame::VideoConfig)
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(
                RtpTrivialPacketizerHevcItem {
                    nalus: vec![vps_nalu.clone(), sps_nalu.clone(), pps_nalu.clone()],
                },
            )))
            .unwrap();
        assert!(packetizer.build().unwrap().is_empty());

        // Now feed SEI + 1200-byte IDR_W_RADL slice -> VPS+SPS+PPS+SEI aggregated into AP (48), IDR split into FUs (49)
        let sei_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::PrefixSeiNut),
            Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]),
        );
        let idr_body: Vec<u8> = (0..1200).map(|i| (i % 251) as u8).collect();
        let idr_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
            Bytes::from(idr_body),
        );
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(
                RtpTrivialPacketizerHevcItem {
                    nalus: vec![sei_nalu.clone(), idr_nalu.clone()],
                },
            )))
            .unwrap();
        let packets = packetizer.build().unwrap();
        assert!(packets.len() >= 4);
        // First packet must be an RFC 7798 AP (Type == 48)
        assert!(matches!(
            HevcRtpPacket::decode_payload(packets[0].payload.clone()).unwrap(),
            HevcRtpPacket::Aggregation(ref u) if u.len() == 4
        ));
        // Second packet must be an RFC 7798 FU (Type == 49) with start=true
        assert!(matches!(
            HevcRtpPacket::decode_payload(packets[1].payload.clone()).unwrap(),
            HevcRtpPacket::Fragmentation { fu_header, .. } if fu_header.start && !fu_header.end
        ));
        assert!(!packets[0].header.marker);
        assert!(packets.last().unwrap().header.marker);

        // A marker-less prefix from the preceding timestamp must not be
        // emitted when the next complete frame arrives.
        let mut prefix = packets[0].clone();
        prefix.header.timestamp = prefix.header.timestamp.wrapping_sub(1);
        prefix.header.sequence_number = prefix.header.sequence_number.wrapping_sub(1);
        prefix.header.marker = false;
        let mut sequencer = RtpHevcSequencer::new_realtime(64);
        sequencer.enqueue(prefix).unwrap();
        for pkt in packets {
            sequencer.enqueue(pkt).unwrap();
        }
        let dumped = sequencer.try_dump();
        assert_eq!(dumped.len(), 1);
        let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = &dumped[0] else {
            panic!("expected HEVC buffer item");
        };
        assert!(item.is_irap);
        assert_eq!(
            item.nal_units,
            vec![vps_nalu, sps_nalu, pps_nalu, sei_nalu, idr_nalu]
        );
        assert_eq!(
            item.inband_config().unwrap().1.dimensions(),
            Some((1280, 720))
        );
    }

    #[test]
    fn hevc_sdp_synthesis_preserves_unrepresentable_depth_and_missing_data() {
        use codec_hevc::{errors::HevcCodecError, params::HevcBitDepth};
        use yams_diagnostics::{DiagnosticReport, find_source};

        let (_, _, _, mut cfg) = sample_hevc_config();
        cfg.sps.as_mut().unwrap().bit_depth_chroma = HevcBitDepth::try_new(16).unwrap();
        let error = RtpHevcFmtp::try_from(&cfg).unwrap_err();
        assert!(matches!(
            find_source::<HevcCodecError>(&error),
            Some(HevcCodecError::HvccBitDepth {
                field: "bit_depth_chroma",
                bits: 16,
                ..
            })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "hevc.hvcc_bit_depth");
        for part in [
            "rtp.hevc_sprop",
            "codec.build_hvcc",
            "width=1280",
            "bits=16",
            "hvcc.rs",
        ] {
            assert!(report.to_string().contains(part), "{report}");
        }
        cfg.sps = None;
        assert_eq!(RtpHevcFmtp::try_from(&cfg).unwrap(), RtpHevcFmtp::default());
    }

    #[test]
    fn test_hevc_fmtp_sprop_parameter_sets_roundtrip() {
        let (_, _, _, cfg) = sample_hevc_config();
        let fmtp = RtpHevcFmtp::try_from(&cfg).unwrap();
        let rendered = fmtp.to_string();
        assert!(rendered.contains("profile-id=1"));
        assert!(rendered.contains("level-id=120"));
        assert!(rendered.contains("sprop-vps="));
        assert!(rendered.contains("sprop-sps="));
        assert!(rendered.contains("sprop-pps="));

        let parsed: RtpHevcFmtp = rendered.parse().unwrap();
        assert_eq!(parsed, fmtp);
        let rebuilt = parsed.to_video_config().unwrap().unwrap();
        assert_eq!(rebuilt.sps.as_ref().unwrap().cropped_width(), 1280);
        assert_eq!(rebuilt.sps.as_ref().unwrap().cropped_height(), 720);
    }

    #[test]
    fn hevc_sdp_rejects_corrupt_entries_even_after_a_valid_set_or_without_an_sps() {
        use codec_hevc::errors::HevcCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let (_, _, _, cfg) = sample_hevc_config();
        let mut params = RtpHevcFmtp::try_from(&cfg).unwrap();
        params.sprop_pps.push(Bytes::from_static(&[0x44, 1]));
        let error = params
            .to_string()
            .parse::<RtpHevcFmtp>()
            .unwrap()
            .to_video_config()
            .unwrap_err();
        assert!(matches!(error, RtpError::HevcFmtpError(_)));
        assert!(find_source::<HevcCodecError>(&error).is_some());
        let report = DiagnosticReport::capture(&error).to_string();
        for expected in [
            "rtp.hevc_config",
            "codec.hevc_parameter",
            "kind=pps",
            "index=1",
            "bytes=2",
        ] {
            assert!(report.contains(expected), "{report}");
        }

        let absent = RtpHevcFmtp::default();
        assert!(absent.to_video_config().unwrap().is_none());
        let mut partial = RtpHevcFmtp::try_from(&cfg).unwrap();
        partial.sprop_sps.clear();
        assert!(partial.to_video_config().unwrap().is_none());
        partial.sprop_vps[0] = partial.sprop_pps[0].clone();
        let error = partial.to_video_config().unwrap_err();
        assert!(matches!(
            find_source::<HevcCodecError>(&error),
            Some(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::VpsNut,
                actual: HevcNaluType::PpsNut
            })
        ));
        let error = "sprop-pps=RAE="
            .parse::<RtpHevcFmtp>()
            .unwrap()
            .to_video_config()
            .unwrap_err();
        assert!(find_source::<HevcCodecError>(&error).is_some());
    }

    #[test]
    fn hevc_sdp_resolves_the_pps_chain_without_reordering_raw_parameters() {
        use codec_hevc::params::{HevcSpsId, HevcVpsId};

        let (mut vps, mut sps, mut pps, cfg) = sample_hevc_config();
        let mut params = RtpHevcFmtp::try_from(&cfg).unwrap();
        sps.sps_id = HevcSpsId::try_new(1).unwrap();
        vps.vps_id = HevcVpsId::try_new(1).unwrap();
        sps.vps_id = vps.vps_id;
        pps.sps_id = sps.sps_id;
        params.sprop_pps[0] = HevcNalUnit::from(pps).encode_to_bytes().unwrap();
        assert!(params.to_video_config().is_err());
        params
            .sprop_sps
            .push(HevcNalUnit::from(&sps).encode_to_bytes().unwrap());
        assert!(params.to_video_config().is_err());
        params
            .sprop_vps
            .push(HevcNalUnit::from(&vps).encode_to_bytes().unwrap());
        let config = params.to_video_config().unwrap().unwrap();
        assert_eq!(
            (config.vps.as_ref(), config.sps.as_ref(), config.pps),
            (Some(&vps), Some(&sps), Some(pps))
        );
        config.validate_parameter_sets().unwrap();
        assert_eq!(RtpHevcFmtp::try_from(&config).unwrap(), params);
    }

    #[test]
    fn hevc_parameter_lists_keep_base64_coordinates_and_the_decoded_prefix() {
        use wire_codec::{BitHit, BitPos, NodeStatus, TextInspect};
        use yams_diagnostics::{DiagnosticReport, find_source};

        let (_, _, _, cfg) = sample_hevc_config();
        let mut params = RtpHevcFmtp::try_from(&cfg).unwrap();
        params.sprop_vps.clear();
        params.sprop_sps.clear();
        let prefix = format!("\u{2603}\u{2606}=PRIVATE_VALUE;{params}, ");
        let raw = format!("{prefix}PRIVATE_VALUE");
        let inspected = RtpHevcFmtp::inspect_text(&raw);
        let first = inspected.tree.find_by_path("sprop-pps[0]").unwrap();
        let attached: Vec<_> = inspected.tree.attachments_for(first.id).collect();
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].bytes, params.sprop_pps[0]);
        let last = inspected.tree.find_by_path("sprop-pps[1]").unwrap();
        assert_eq!(last.status, NodeStatus::Invalid);
        assert_eq!(last.span.byte_range(), prefix.len()..raw.len());
        assert_eq!(
            inspected.tree.node_at_bit(BitPos::from_byte(prefix.len())),
            BitHit::Node(last.id)
        );
        for error in [
            inspected.parsed.unwrap_err(),
            raw.parse::<RtpHevcFmtp>().unwrap_err(),
        ] {
            assert!(find_source::<base64::DecodeError>(&error).is_some());
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "rtp.invalid_base64");
            let rendered = format!("{error} {error:?} {report}");
            assert!(
                rendered.contains("index=1")
                    && rendered.contains(&format!("byte_offset={}", prefix.len())),
                "{rendered}"
            );
            assert!(!rendered.contains("PRIVATE_"));
        }
        let empty = RtpHevcFmtp::inspect_text(&prefix);
        assert!(empty.parsed.is_err());
        assert_eq!(
            empty.tree.find_by_path("sprop-pps[1]").unwrap().status,
            NodeStatus::Invalid
        );
    }

    #[test]
    fn test_rtsp_describe_sdp_hevc_fmtp_to_base64_sps_end_to_end_inspect() {
        use std::borrow::Cow;

        use rtsp_formats::response::RtspResponse;
        use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, TextInspectWith};

        use crate::codec::RtpFmtpSdpInspector;

        let (_, _, _, cfg) = sample_hevc_config();
        let fmtp = RtpHevcFmtp::try_from(&cfg).unwrap();
        let sdp_body = format!(
            "v=0\r\n\
             o=- 1001 1 IN IP4 127.0.0.1\r\n\
             s=yams-live\r\n\
             t=0 0\r\n\
             m=video 0 RTP/AVP 96\r\n\
             a=rtpmap:96 H265/90000\r\n\
             a=fmtp:96 {fmtp}\r\n"
        );
        let raw_rtsp = format!(
            "RTSP/1.0 200 OK\r\n\
             CSeq: 2\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {}\r\n\
             \r\n\
             {sdp_body}",
            sdp_body.len()
        );

        let report = RtspResponse::inspect_text_with(&raw_rtsp, &RtpFmtpSdpInspector);
        assert!(report.is_ok(), "tree:\n{}", report.tree);

        // 1. RTSP status line token span
        let status_node = report.tree.find_by_path("status_line.status").unwrap();
        assert_eq!(status_node.value, SyntaxValue::UInt(200));
        assert_eq!(status_node.meaning.as_deref(), Some("OK"));
        assert_eq!(&raw_rtsp[status_node.span.byte_range()], "200");

        // 2. Embedded SDP `a=rtpmap:96 H265/90000` span directly in RTSP packet coordinates
        let clock_node = report
            .tree
            .find_by_path("body.media_description[0].attributes[0].rtpmap.clock_rate")
            .unwrap();
        assert_eq!(clock_node.value, SyntaxValue::UInt(90_000));
        assert_eq!(clock_node.unit(), Some("Hz"));
        assert_eq!(&raw_rtsp[clock_node.span.byte_range()], "90000");
        assert_eq!(
            report
                .tree
                .node_at_bit(BitPos::new(clock_node.span.start.byte + 2, 0)),
            BitHit::Node(clock_node.id)
        );

        // 3. Decoupled `RtpFmtpSdpInspector` expansion of `a=fmtp:96 ...`
        let prof_node = report
            .tree
            .find_by_path("body.media_description[0].attributes[1].fmtp.hevc_fmtp.profile-id")
            .unwrap();
        assert_eq!(prof_node.value, SyntaxValue::UInt(1));
        assert_eq!(prof_node.meaning.as_deref(), Some("Main"));
        assert_eq!(&raw_rtsp[prof_node.span.byte_range()], "1");

        let sprop_sps_node = report
            .tree
            .find_by_path("body.media_description[0].attributes[1].fmtp.hevc_fmtp.sprop-sps[0]")
            .unwrap();
        let b64_slice = &raw_rtsp[sprop_sps_node.span.byte_range()];
        assert!(!b64_slice.is_empty() && !b64_slice.contains(';'));

        // 4. Transformed Base64 -> binary RBSP `HevcSps` attachment with 0x03 escapes & cropped resolution!
        let attachments: Vec<_> = report.tree.attachments_for(sprop_sps_node.id).collect();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].label, "base64_hevc_sps");
        let sps_tree = &attachments[0].tree;
        assert!(!sps_tree.ebsp_escapes.is_empty());
        assert_eq!(
            sps_tree
                .find_by_path("nalu_header.nal_unit_type")
                .unwrap()
                .meaning
                .as_deref(),
            Some("SPS_NUT")
        );
        assert_eq!(
            sps_tree
                .find_by_path("sps_rbsp.cropped_resolution")
                .unwrap()
                .value,
            SyntaxValue::Text(Cow::Borrowed("1280x720"))
        );

        // 5. Invalid `profile-id=99` pins diagnostic directly to the `"99"` token in the RTSP packet
        let bad_rtsp = raw_rtsp.replace("profile-id=1", "profile-id=99");
        let bad_len = sdp_body.len() + 1;
        let bad_rtsp = bad_rtsp.replace(
            &format!("Content-Length: {}", sdp_body.len()),
            &format!("Content-Length: {bad_len}"),
        );
        let bad_rep = RtspResponse::inspect_text_with(&bad_rtsp, &RtpFmtpSdpInspector);
        let bad_prof = bad_rep
            .tree
            .find_by_path("body.media_description[0].attributes[1].fmtp.hevc_fmtp.profile-id")
            .unwrap();
        assert_eq!(bad_prof.status, NodeStatus::Invalid);
        assert_eq!(&bad_rtsp[bad_prof.span.byte_range()], "99");
        assert_eq!(bad_rep.tree.diagnostics[0].node_id, bad_prof.id);
    }
}
