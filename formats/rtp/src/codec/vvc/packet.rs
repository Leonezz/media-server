use std::fmt;

use bytes::{Buf, Bytes};
use codec_vvc::{VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcTemporalIdPlus1};
use wire_codec::{
    BitCursor, BitPos, ByteCursor, ByteReader, ByteWriter, LengthPrefix, StructSchema, SyntaxValue,
    WireDecodeWith, WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use super::{check_count, check_header};
use crate::errors::{RtpError, RtpResult};

// H.266 leaves these codepoints unspecified. RFC 9328 §§4.3.2–3 assigns
// their meaning only in the outer payload header.
const AP: VvcNaluType = VvcNaluType::Unspec28;
const FU: VvcNaluType = VvcNaluType::Unspec29;

// The same numbers in an embedded NAL header retain their H.266 meanings.
// Only the outer payload header identifies the RTP packetization form.
wire_codec::value_table! {
    VvcPayloadKind, "rtp.vvc.payload_kind", media_standards::RFC9328, "4.3",
    [
        (Range(0, VvcNaluType::RsvNvcl27.code() as u64), Assigned, "Single", "A single VVC NAL unit."),
        (Exact(AP.code() as u64), Assigned, "AP", "An aggregation packet carrying multiple complete NAL units."),
        (Exact(FU.code() as u64), Assigned, "FU", "A fragment of one VVC NAL unit."),
    ]
}

const FU_START: u8 = 1 << 7;
const FU_END: u8 = 1 << 6;
const FU_PICTURE_END: u8 = 1 << 5;
const FU_TYPE_BITS: u32 = 5;
// RFC 9328 §4.2. Offsets are used only to locate cross-field errors in
// the original payload header, never to extract values a second time.
const Z_START: usize = 1;
const LAYER_START: usize = 2;
const TYPE_START: usize = 8;
const TID_START: usize = TYPE_START + FU_TYPE_BITS as usize;
pub(super) const FU_OVERHEAD: usize = VvcNaluHeader::LEN + 1;
pub(super) const SIZE_BYTES: usize = size_of::<u16>();
pub(super) const DONL_BYTES: usize = size_of::<u16>();
pub(super) const MIN_AP_UNITS: usize = 2;

/// Presence of a decoding-order number is negotiated out of band. There
/// is no discriminator in the RTP payload itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VvcDonMode {
    InOrder,
    Donl,
}

impl VvcDonMode {
    pub(super) fn require_in_order(self) -> RtpResult<()> {
        match self {
            Self::InOrder => Ok(()),
            Self::Donl => Err(RtpError::VvcInterleavingUnsupported),
        }
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_fu", spec = media_standards::RFC9328, syntax = "4.3.3")]
#[wire_scope(fu_header, doc = "Start, end, picture boundary and original NAL type.")]
pub struct VvcFragment {
    /// First fragment of the NAL unit.
    #[wire(domain = Flag)]
    pub start: bool,
    /// Last fragment of the NAL unit.
    #[wire(domain = Flag)]
    pub end: bool,
    /// Last fragment of the last VCL NAL of a picture, independent of RTP M.
    #[wire(domain = Flag)]
    pub picture_end: bool,
    /// Original NAL type, excluding transport types.
    #[wire(values = VvcNaluType)]
    pub fu_type: VvcNaluType,
    #[wire(skip)]
    pub layer_id: VvcLayerId,
    #[wire(skip)]
    pub tid: VvcTemporalIdPlus1,
    /// Consecutive portion of the NAL payload, excluding its two-byte header.
    #[wire(domain = Opaque)]
    pub data: Bytes,
}

impl fmt::Debug for VvcFragment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VvcFragment")
            .field("header", &self.header())
            .field("start", &self.start)
            .field("end", &self.end)
            .field("picture_end", &self.picture_end)
            .field("data_len", &self.data.len())
            .finish()
    }
}

impl VvcFragment {
    pub fn header(&self) -> VvcNaluHeader {
        VvcNaluHeader {
            nuh_reserved_zero_bit: false,
            nuh_layer_id: self.layer_id,
            nal_unit_type: self.fu_type,
            nuh_temporal_id_plus1: self.tid,
        }
    }

    fn validate(&self, donl: Option<u16>) -> RtpResult<()> {
        check_header(self.header())?;
        check_end(self.start, self.end)?;
        check_picture_end(self.picture_end, self.end, self.fu_type)?;
        if !self.start && donl.is_some() {
            return Err(RtpError::payload_field("vvc.fu.donl_present", 1usize, 0, 0));
        }
        if self.data.is_empty() {
            return Err(RtpError::EmptyPayload);
        }
        Ok(())
    }
}

fn check_end(start: bool, end: bool) -> RtpResult<bool> {
    if start && end {
        return Err(RtpError::payload_field("vvc.fu.end", 1usize, 0, 0));
    }
    Ok(end)
}

fn check_picture_end(picture_end: bool, end: bool, kind: VvcNaluType) -> RtpResult<()> {
    if picture_end && (!end || !kind.is_vcl()) {
        return Err(RtpError::payload_field("vvc.fu.picture_end", 1usize, 0, 0));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VvcRtpPayload {
    Single(VvcNalUnit),
    Aggregation(Vec<VvcNalUnit>),
    Fragment(VvcFragment),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_rtp", spec = media_standards::RFC9328, syntax = "4.3")]
#[wire_scope(
    aggregation_unit,
    doc = "One size-delimited NAL unit in decoding order.",
    syntax = "4.3.2"
)]
#[wire_transient(
    nalu_size,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Size including the two-byte NAL header.",
    syntax = "4.3.2"
)]
#[wire_computed(payload_kind, values = VvcPayloadKind, doc = "RTP meaning of the H.266 type field.")]
pub struct VvcRtpPacket {
    /// Low 16 bits of the first NAL decoding-order number. Absent on non-start FUs.
    #[wire(domain = Numeric)]
    pub donl: Option<u16>,
    #[wire(skip)]
    pub payload: VvcRtpPayload,
}

impl VvcRtpPacket {
    /// RFC 9328 §4.3.2 increments the first DON by one for each subsequent
    /// aggregation unit. There is no per-unit difference field.
    pub fn decoding_order_number(&self, index: usize) -> Option<u16> {
        let count = match &self.payload {
            VvcRtpPayload::Aggregation(units) => units.len(),
            _ => 1,
        };
        if index >= count {
            return None;
        }
        Self::don_at(self.donl, index)
    }

    pub(super) fn don_at(first: Option<u16>, index: usize) -> Option<u16> {
        first.map(|don| don.wrapping_add(index as u16))
    }

    // Validate the accumulated RTP payload length before copying any NAL data.
    fn check_length(&self) -> RtpResult<()> {
        let length = match &self.payload {
            VvcRtpPayload::Single(unit) => unit.encoded_len(),
            VvcRtpPayload::Fragment(fu) => FU_OVERHEAD.saturating_add(fu.data.len()),
            VvcRtpPayload::Aggregation(units) => {
                check_count(units.len())?;
                units.iter().fold(VvcNaluHeader::LEN, |n, unit| {
                    n.saturating_add(SIZE_BYTES)
                        .saturating_add(unit.encoded_len())
                })
            }
        }
        .saturating_add(if self.donl.is_some() { DONL_BYTES } else { 0 });
        if length > u16::MAX as usize {
            return Err(RtpError::PayloadTooLarge(length));
        }
        Ok(())
    }

    fn read_donl(c: &mut impl ByteCursor, mode: VvcDonMode) -> RtpResult<Option<u16>> {
        match mode {
            VvcDonMode::Donl => Ok(Some(c.u16_be(Self::F.donl)?)),
            VvcDonMode::InOrder => Ok(None),
        }
    }

    fn read_ap(
        c: &mut impl ByteCursor,
        header: VvcNaluHeader,
        start: u32,
    ) -> RtpResult<VvcRtpPayload> {
        let mut units = Vec::new();
        while c.remaining() != 0 {
            check_count(units.len() + 1)?;
            let unit = c.scope_indexed(Self::F.aggregation_unit, units.len() as u32, |c| {
                c.try_length_prefixed(
                    Self::F.nalu_size,
                    LengthPrefix::U16Be,
                    VvcNalUnit::SCHEMA.root,
                    |size| {
                        if size < VvcNaluHeader::LEN {
                            return Err(RtpError::payload_field(
                                "vvc.nalu_size",
                                size,
                                VvcNaluHeader::LEN,
                                u16::MAX as usize,
                            ));
                        }
                        Ok(())
                    },
                    |sub| {
                        let nested_start = sub.current_byte_offset() as u32;
                        let unit = VvcNalUnit::decode_wire(sub)?;
                        check_payload_header(sub, nested_start, unit.header())?;
                        Ok(unit)
                    },
                )
            })?;
            units.push(unit);
        }
        let expected = ap_header(&units)?;
        if expected.nuh_layer_id != header.nuh_layer_id {
            let layer = usize::from(expected.nuh_layer_id.get());
            return Err(c.field_error_at(
                VvcNaluHeader::F.nuh_layer_id,
                BitPos::from_total_bits(start, LAYER_START),
                RtpError::payload_field("vvc.ap.layer", header.nuh_layer_id.get(), layer, layer),
            ));
        }
        if expected.nuh_temporal_id_plus1 != header.nuh_temporal_id_plus1 {
            let tid = usize::from(expected.nuh_temporal_id_plus1.get());
            return Err(c.field_error_at(
                VvcNaluHeader::F.nuh_temporal_id_plus1,
                BitPos::from_total_bits(start, TID_START),
                RtpError::payload_field("vvc.ap.tid", header.nuh_temporal_id_plus1.get(), tid, tid),
            ));
        }
        Ok(VvcRtpPayload::Aggregation(units))
    }

    fn read_fu(
        c: &mut impl ByteCursor,
        header: VvcNaluHeader,
        mode: VvcDonMode,
    ) -> RtpResult<Self> {
        let f = &VvcFragment::F;
        let (start, end, picture_end, fu_type) =
            c.msb_fields::<1, _, _, RtpError, _>(f.fu_header, |b| {
                let start = b.bit(f.start)?;
                let end = b.try_map_bit(f.end, |end| check_end(start, end))?;
                let picture_end = b.try_map_bit(f.picture_end, |value| {
                    if value && !end {
                        return Err(RtpError::payload_field("vvc.fu.picture_end", 1usize, 0, 0));
                    }
                    Ok(value)
                })?;
                let fu_type = b.try_map_bits(f.fu_type, FU_TYPE_BITS, |value| {
                    let kind = VvcNaluType::try_from(value as u8)?;
                    check_header(VvcNaluHeader {
                        nal_unit_type: kind,
                        ..header
                    })?;
                    check_picture_end(picture_end, end, kind)?;
                    Ok::<_, RtpError>(kind)
                })?;
                Ok((start, end, picture_end, fu_type))
            })?;
        let donl = if start {
            Self::read_donl(c, mode)?
        } else {
            None
        };
        let data = c.bytes(f.data, c.remaining().max(1))?;
        Ok(Self {
            donl,
            payload: VvcRtpPayload::Fragment(VvcFragment {
                start,
                end,
                picture_end,
                fu_type,
                layer_id: header.nuh_layer_id,
                tid: header.nuh_temporal_id_plus1,
                data,
            }),
        })
    }
}

fn check_payload_header(
    c: &mut impl ByteCursor,
    start: u32,
    header: VvcNaluHeader,
) -> RtpResult<()> {
    check_header(header).map_err(|error| {
        let (field, bit) = if header.nuh_reserved_zero_bit {
            (VvcNaluHeader::F.nuh_reserved_zero_bit, Z_START)
        } else {
            (VvcNaluHeader::F.nal_unit_type, TYPE_START)
        };
        c.field_error_at(field, BitPos::from_total_bits(start, bit), error)
    })
}

fn ap_header(units: &[VvcNalUnit]) -> RtpResult<VvcNaluHeader> {
    check_count(units.len())?;
    if units.len() < MIN_AP_UNITS {
        return Err(RtpError::payload_field(
            "vvc.ap.count",
            units.len(),
            MIN_AP_UNITS,
            super::MAX_NALUS,
        ));
    }
    let mut header = VvcNaluHeader {
        nal_unit_type: AP,
        ..units[0].header()
    };
    let mut vcl_tid = None;
    for unit in units {
        let nal = unit.header();
        check_header(nal)?;
        if nal.nal_unit_type.is_vcl() {
            super::check_vcl_tid(&mut vcl_tid, nal)?;
        }
        if nal.nuh_layer_id.get() < header.nuh_layer_id.get() {
            header.nuh_layer_id = nal.nuh_layer_id;
        }
        if nal.nuh_temporal_id_plus1.get() < header.nuh_temporal_id_plus1.get() {
            header.nuh_temporal_id_plus1 = nal.nuh_temporal_id_plus1;
        }
    }
    Ok(header)
}

impl WireInspectWith<VvcDonMode> for VvcRtpPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, mode: VvcDonMode) -> RtpResult<Self> {
        if c.remaining() > u16::MAX as usize {
            return Err(RtpError::PayloadTooLarge(c.remaining()));
        }
        let start = c.current_byte_offset() as u32;
        let header = VvcNaluHeader::decode_wire(c)?;
        let kind = header.nal_unit_type;
        if header.nuh_reserved_zero_bit || !matches!(kind, AP | FU) {
            check_payload_header(c, start, header)?;
        }
        c.computed(Self::F.payload_kind, || {
            let label = match kind {
                AP => "AP",
                FU => "FU",
                _ if kind.is_unspecified() => "Unsupported",
                _ => "Single",
            };
            (SyntaxValue::UInt(kind.code().into()), Some(label.into()))
        });
        if kind == FU {
            return Self::read_fu(c, header, mode);
        }
        let donl = Self::read_donl(c, mode)?;
        let payload = if kind == AP {
            Self::read_ap(c, header, start)?
        } else {
            VvcRtpPayload::Single(VvcNalUnit::decode_payload(c, header)?)
        };
        Ok(Self { donl, payload })
    }
}

impl WireDecodeWith<VvcDonMode> for VvcRtpPacket {
    type Error = RtpError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        mode: VvcDonMode,
    ) -> RtpResult<Self> {
        Self::decode_wire_with(reader, mode)
    }
}

impl WireEncode for VvcRtpPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> RtpResult<()> {
        self.check_length()?;
        writer.transaction(|w| {
            let header = match &self.payload {
                VvcRtpPayload::Single(unit) => {
                    check_header(unit.header())?;
                    unit.header()
                }
                VvcRtpPayload::Aggregation(units) => ap_header(units)?,
                VvcRtpPayload::Fragment(fragment) => {
                    fragment.validate(self.donl)?;
                    VvcNaluHeader {
                        nal_unit_type: FU,
                        ..fragment.header()
                    }
                }
            };
            header.encode(w)?;
            if let VvcRtpPayload::Fragment(fu) = &self.payload {
                w.write_u8(
                    (u8::from(fu.start) * FU_START)
                        | (u8::from(fu.end) * FU_END)
                        | (u8::from(fu.picture_end) * FU_PICTURE_END)
                        | fu.fu_type.code(),
                );
            }
            if let Some(donl) = self.donl {
                w.write_u16_be(donl);
            }
            match &self.payload {
                VvcRtpPayload::Single(unit) => w.write_slice(unit.payload()),
                VvcRtpPayload::Fragment(fu) => w.write_slice(&fu.data),
                VvcRtpPayload::Aggregation(units) => {
                    for unit in units {
                        w.try_with_u16_be_len(|w| unit.encode(w))?;
                    }
                }
            }
            Ok(())
        })
    }
}
