//! ISO/IEC 13818-1 Transport Stream packet, adaptation field, and BDAV M2TS packet syntax.

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, InspectValues, RefRole,
    StructSchema, ValueInfo, ValueKey, ValueStatus, ValueTable, WireCodecError, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::errors::{MpegTsFormatError, MpegTsFormatResult};

pub const TS_PACKET_LEN: usize = 188;
pub const TS_HEADER_LEN: usize = 4;
pub const TS_MAX_PAYLOAD_LEN: usize = TS_PACKET_LEN - TS_HEADER_LEN;
pub const M2TS_EXTRA_HEADER_LEN: usize = 4;
pub const M2TS_PACKET_LEN: usize = TS_PACKET_LEN + M2TS_EXTRA_HEADER_LEN;
pub const DVB_RS_PARITY_LEN: usize = 16;
pub const TS_204_PACKET_LEN: usize = TS_PACKET_LEN + DVB_RS_PARITY_LEN;
pub const TS_SYNC_BYTE: u8 = 0x47;
pub const PCR_BASE_MASK_33: u64 = (1u64 << 33) - 1;
pub const PCR_EXTENSION_MOD: u64 = 300;
pub const PCR_TICKS_27MHZ_MOD: u64 = (1u64 << 33) * PCR_EXTENSION_MOD;

/// 13-bit Packet Identifier (`0x0000..=0x1FFF`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pid(u16);

impl Pid {
    pub const PAT: Self = Self(0x0000);
    pub const CAT: Self = Self(0x0001);
    pub const TSDT: Self = Self(0x0002);
    pub const NULL: Self = Self(0x1FFF);
    pub const MAX: u16 = 0x1FFF;
    /// H.222.0 V9 Table 2-3. The first PID assignable to a PMT or an elementary stream.
    pub const FIRST_ASSIGNABLE: Self = Self(0x0010);

    #[inline]
    pub const fn is_assignable(self) -> bool {
        self.0 >= Self::FIRST_ASSIGNABLE.0 && !self.is_null()
    }

    #[inline]
    pub const fn new(raw: u16) -> MpegTsFormatResult<Self> {
        if raw <= Self::MAX {
            Ok(Self(raw))
        } else {
            Err(MpegTsFormatError::InvalidPid { value: raw })
        }
    }

    #[inline]
    pub const fn from_masked(raw: u16) -> Self {
        Self(raw & Self::MAX)
    }

    #[inline]
    pub const fn get(self) -> u16 {
        self.0
    }

    #[inline]
    pub const fn is_null(self) -> bool {
        self.0 == Self::NULL.0
    }
}

impl From<Pid> for u16 {
    fn from(pid: Pid) -> Self {
        pid.0
    }
}

impl TryFrom<u16> for Pid {
    type Error = MpegTsFormatError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

// Only packet headers use the complete PID code space. In a PMT, PCR_PID
// 0x1FFF instead signals that the program has no associated clock reference.
wire_codec::value_table! {
    PidAssignments, "mpegts.pid", media_standards::H222_0_V9, "Table 2-3",
    [
        (Exact(Pid::PAT.get() as u64), Assigned, "PAT", "Program association table."),
        (Exact(Pid::CAT.get() as u64), Assigned, "CAT", "Conditional access table."),
        (Exact(Pid::TSDT.get() as u64), Assigned, "TSDT", "Transport stream description table."),
        (Exact(0x0003), Assigned, "IPMP control", "Intellectual property management and protection control information."),
        (Exact(0x0004), Assigned, "Adaptive streaming", "Adaptive streaming information."),
        (Range(0x0005, 0x000F), Reserved, "Reserved", "Reserved transport packet identifiers."),
        (Range(Pid::FIRST_ASSIGNABLE.get() as u64, Pid::NULL.get() as u64 - 1), Dynamic, "Assignable PID", "The transport stream assigns this PID to a table, an elementary stream or another use."),
        (Exact(Pid::NULL.get() as u64), Assigned, "Null packet", "Padding for transport stream rate adaptation."),
    ]
}

impl InspectValues for Pid {
    const TABLE: &'static ValueTable = PidAssignments::TABLE;
}

/// ISO/IEC 13818-1 leaves all three nonzero scrambling codes to the user.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
#[inspect(
    table = "mpegts.transport_scrambling_control",
    spec = media_standards::ISO_13818_1_2022,
    clause = "Table 2-4"
)]
pub enum ScramblingControl {
    /// The transport stream packet payload is not scrambled.
    #[default]
    NotScrambled = 0b00,
    /// The scrambling mode for this payload is user-defined.
    #[inspect(label = "User-defined", status = private)]
    UserDefined01 = 0b01,
    /// The scrambling mode for this payload is user-defined.
    #[inspect(label = "User-defined", status = private)]
    UserDefined10 = 0b10,
    /// The scrambling mode for this payload is user-defined.
    #[inspect(label = "User-defined", status = private)]
    UserDefined11 = 0b11,
}

impl ScramblingControl {
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            b if b == Self::NotScrambled as u8 => Self::NotScrambled,
            b if b == Self::UserDefined01 as u8 => Self::UserDefined01,
            b if b == Self::UserDefined10 as u8 => Self::UserDefined10,
            _ => Self::UserDefined11,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AdaptationFieldControl {
    PayloadOnly = 0b01,
    AdaptationOnly = 0b10,
    AdaptationAndPayload = 0b11,
}

impl AdaptationFieldControl {
    #[inline]
    pub const fn has_adaptation(self) -> bool {
        matches!(self, Self::AdaptationOnly | Self::AdaptationAndPayload)
    }

    #[inline]
    pub const fn has_payload(self) -> bool {
        matches!(self, Self::PayloadOnly | Self::AdaptationAndPayload)
    }

    #[inline]
    pub fn try_from_bits(bits: u8) -> MpegTsFormatResult<Self> {
        match bits {
            b if b == Self::PayloadOnly as u8 => Ok(Self::PayloadOnly),
            b if b == Self::AdaptationOnly as u8 => Ok(Self::AdaptationOnly),
            b if b == Self::AdaptationAndPayload as u8 => Ok(Self::AdaptationAndPayload),
            _ => Err(MpegTsFormatError::ForbiddenAdaptationControl),
        }
    }

    const fn row(self, label: &'static str, summary: &'static str) -> ValueInfo {
        ValueInfo {
            key: ValueKey::Exact(self as u64),
            label,
            summary: Some(summary),
            status: ValueStatus::Assigned,
            refs: &[],
        }
    }
}

// A rejected packet still has an observable 00 code. Keep that row out of
// the type accepted by TsPacket's writer.
impl InspectValues for AdaptationFieldControl {
    const TABLE: &'static ValueTable = {
        static TABLE: ValueTable = ValueTable::new(
            "mpegts.adaptation_field_control",
            &[media_standards::ISO_13818_1_2022.reference(RefRole::ValueTable, Some("Table 2-5"))],
            &[
                ValueInfo {
                    key: ValueKey::Exact(0b00),
                    label: "Reserved",
                    summary: Some("Decoders shall discard the transport stream packet."),
                    status: ValueStatus::Reserved,
                    refs: &[],
                },
                AdaptationFieldControl::PayloadOnly
                    .row("PayloadOnly", "Only a payload follows the packet header."),
                AdaptationFieldControl::AdaptationOnly.row(
                    "AdaptationOnly",
                    "Only an adaptation field follows the packet header.",
                ),
                AdaptationFieldControl::AdaptationAndPayload.row(
                    "AdaptationAndPayload",
                    "An adaptation field precedes the payload.",
                ),
            ],
        );
        &TABLE
    };
}

impl InspectLabel for AdaptationFieldControl {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.value_info().map(|row| row.label.into())
    }

    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(*self as u64)
    }
}

/// 27 MHz Program Clock Reference (33-bit 90 kHz base + 9-bit 0..300 extension).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "pcr",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.4",
    semantics = "2.4.3.5"
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Six reserved bits set to 1 between base and extension."
)]
pub struct Pcr {
    /// 33-bit base value of the program clock reference sampled at 90 kHz.
    #[wire(domain = Numeric)]
    pub base: u64,
    /// 9-bit extension value of the program clock reference in 27 MHz ticks modulo 300.
    #[wire(domain = Numeric)]
    pub extension: u16,
}

impl Pcr {
    pub const LEN: usize = 6;

    #[inline]
    pub const fn new(base: u64, extension: u16) -> MpegTsFormatResult<Self> {
        if base > PCR_BASE_MASK_33 {
            return Err(MpegTsFormatError::InvalidPcrBase { value: base });
        }
        if extension >= PCR_EXTENSION_MOD as u16 {
            return Err(MpegTsFormatError::InvalidPcrExtension { value: extension });
        }
        Ok(Self { base, extension })
    }

    #[inline]
    pub const fn from_ticks_27mhz(ticks: u64) -> Self {
        let wrapped = ticks % PCR_TICKS_27MHZ_MOD;
        Self {
            base: wrapped / PCR_EXTENSION_MOD,
            extension: (wrapped % PCR_EXTENSION_MOD) as u16,
        }
    }

    #[inline]
    pub const fn ticks_27mhz(self) -> u64 {
        (self.base & PCR_BASE_MASK_33) * PCR_EXTENSION_MOD + self.extension as u64
    }

    #[inline]
    pub const fn to_ns(self) -> u64 {
        ((self.ticks_27mhz() as u128) * 1_000_000_000 / 27_000_000) as u64
    }

    pub(crate) fn decode_field<C: ByteCursor>(
        c: &mut C,
        field: wire_codec::FieldSpec,
    ) -> MpegTsFormatResult<Self> {
        c.msb_fields::<6, _, _, _, _>(field, |b| {
            let base = b.bits(Self::F.base, 33)?;
            let _reserved = b.u8_bits(Self::F.reserved, 6)?;
            let extension = b.try_map_bits(Self::F.extension, 9, |raw| {
                let value = raw as u16;
                if value < PCR_EXTENSION_MOD as u16 {
                    Ok(value)
                } else {
                    Err(MpegTsFormatError::InvalidPcrExtension { value })
                }
            })?;
            Ok(Self { base, extension })
        })
    }

    pub(crate) fn write_bytes(self, w: &mut ByteWriter<'_>) -> MpegTsFormatResult<()> {
        if self.base > PCR_BASE_MASK_33 {
            return Err(MpegTsFormatError::InvalidPcrBase { value: self.base });
        }
        if self.extension >= PCR_EXTENSION_MOD as u16 {
            return Err(MpegTsFormatError::InvalidPcrExtension {
                value: self.extension,
            });
        }
        let base = self.base;
        let ext = self.extension & 0x01FF;
        w.write_u8((base >> 25) as u8);
        w.write_u8((base >> 17) as u8);
        w.write_u8((base >> 9) as u8);
        w.write_u8((base >> 1) as u8);
        w.write_u8((((base & 1) as u8) << 7) | 0x7E | ((ext >> 8) as u8));
        w.write_u8((ext & 0xFF) as u8);
        Ok(())
    }
}

/// Optional adaptation field payload (excluding the leading length byte).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "adaptation_field",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.4",
    semantics = "2.4.3.5"
)]
#[wire_scope(flags, doc = "Eight single-bit adaptation field indicator flags.")]
#[wire_transient(
    length,
    domain = Numeric,
    unit = "bytes",
    doc = "Number of bytes following this field in the adaptation field."
)]
#[wire_transient(
    private_data_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Number of bytes of transport_private_data following this length byte."
)]
#[wire_transient(
    extension_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Number of bytes following this length byte in the adaptation field extension."
)]
#[wire_transient(
    stuffing,
    domain = Reserved,
    unit = "bytes",
    doc = "Trailing 0xFF stuffing bytes filling the remainder of the adaptation field."
)]
#[wire_transient(pcr_flag, domain = Flag, doc = "Signals presence of the 48-bit PCR field.")]
#[wire_transient(opcr_flag, domain = Flag, doc = "Signals presence of the 48-bit OPCR field.")]
#[wire_transient(
    splicing_point_flag,
    domain = Flag,
    doc = "Signals presence of the 8-bit splice_countdown field."
)]
#[wire_transient(
    transport_private_data_flag,
    domain = Flag,
    doc = "Signals presence of length-prefixed transport private data bytes."
)]
#[wire_transient(
    adaptation_field_extension_flag,
    domain = Flag,
    doc = "Signals presence of a length-prefixed adaptation field extension."
)]
pub struct AdaptationField {
    /// Indicates a discontinuity state for the transport stream packet.
    #[wire(domain = Flag)]
    pub discontinuity_indicator: bool,
    /// Indicates that the packet contains information aiding random access.
    #[wire(domain = Flag)]
    pub random_access_indicator: bool,
    /// Prioritizes the elementary stream data carried in this packet.
    #[wire(domain = Flag)]
    pub elementary_stream_priority_indicator: bool,
    /// Program clock reference value derived from the 27 MHz system clock.
    #[wire(domain = Structure)]
    pub pcr: Option<Pcr>,
    /// Original program clock reference value copied during re-multiplexing.
    #[wire(domain = Structure)]
    pub opcr: Option<Pcr>,
    /// Signed count of packets with the same PID until a splice point occurs.
    #[wire(domain = Numeric)]
    pub splice_countdown: Option<i8>,
    /// Application-specific private data carried in the adaptation field.
    #[wire(domain = Opaque)]
    pub transport_private_data: Option<Bytes>,
    /// Optional adaptation field extension payload bytes.
    #[wire(domain = Opaque)]
    pub extension_data: Option<Bytes>,
    #[wire(skip)]
    pub stuffing_len: usize,
    /// When `true`, emit the 1-byte flags field even if all flags are false and `stuffing_len == 0`
    /// (required for `adaptation_field_length == 1`, e.g. 182-byte payload packing).
    #[wire(skip)]
    pub force_flags_byte: bool,
}

impl AdaptationField {
    /// Serialized length excluding the leading `adaptation_field_length` byte.
    pub fn body_len(&self) -> MpegTsFormatResult<usize> {
        let has_any_flag_or_field = self.force_flags_byte
            || self.discontinuity_indicator
            || self.random_access_indicator
            || self.elementary_stream_priority_indicator
            || self.pcr.is_some()
            || self.opcr.is_some()
            || self.splice_countdown.is_some()
            || self.transport_private_data.is_some()
            || self.extension_data.is_some()
            || self.stuffing_len > 0;
        if !has_any_flag_or_field {
            return Ok(0);
        }
        let mut len = 1usize; // flags byte
        if self.pcr.is_some() {
            len += Pcr::LEN;
        }
        if self.opcr.is_some() {
            len += Pcr::LEN;
        }
        if self.splice_countdown.is_some() {
            len += 1;
        }
        if let Some(priv_data) = &self.transport_private_data {
            if priv_data.len() > u8::MAX as usize {
                return Err(MpegTsFormatError::FieldOutOfRange(
                    "transport_private_data exceeds 255 bytes",
                ));
            }
            len += 1 + priv_data.len();
        }
        if let Some(ext) = &self.extension_data {
            if ext.len() > u8::MAX as usize {
                return Err(MpegTsFormatError::FieldOutOfRange(
                    "adaptation_field_extension exceeds 255 bytes",
                ));
            }
            len += 1 + ext.len();
        }
        len = len.saturating_add(self.stuffing_len);
        Ok(len)
    }

    pub fn total_len(&self) -> MpegTsFormatResult<usize> {
        Ok(1 + self.body_len()?)
    }

    fn decode_from_packet<C: ByteCursor>(
        c: &mut C,
        afc: AdaptationFieldControl,
    ) -> MpegTsFormatResult<(Self, usize)> {
        let f = Self::F;
        let af_len = c.try_map_u8(f.length, |declared| {
            let max = if afc == AdaptationFieldControl::AdaptationOnly {
                TS_MAX_PAYLOAD_LEN - 1
            } else {
                TS_MAX_PAYLOAD_LEN - 2
            };
            if afc == AdaptationFieldControl::AdaptationOnly && usize::from(declared) != max {
                return Err(MpegTsFormatError::AdaptationFieldLength {
                    declared,
                    expected: "183 when adaptation_field_control is 0b10",
                });
            }
            if afc == AdaptationFieldControl::AdaptationAndPayload && usize::from(declared) > max {
                return Err(MpegTsFormatError::AdaptationFieldLength {
                    declared,
                    expected: "0..=182 when adaptation_field_control is 0b11",
                });
            }
            Ok(declared)
        })?;
        let af_len_usize = usize::from(af_len);
        if af_len_usize == 0 {
            return Ok((Self::default(), 1));
        }

        let af = c.sub_bytes(
            TsPacket::F.adaptation_field,
            af_len_usize,
            |sub| -> MpegTsFormatResult<Self> {
                let mut af = AdaptationField {
                    force_flags_byte: af_len_usize == 1,
                    ..AdaptationField::default()
                };
                let (
                    pcr_flag,
                    opcr_flag,
                    splicing_point_flag,
                    transport_private_data_flag,
                    adaptation_field_extension_flag,
                ) = sub.msb_fields::<1, _, _, _, _>(f.flags, |b| {
                    af.discontinuity_indicator = b.bit(f.discontinuity_indicator)?;
                    af.random_access_indicator = b.bit(f.random_access_indicator)?;
                    af.elementary_stream_priority_indicator =
                        b.bit(f.elementary_stream_priority_indicator)?;
                    Ok::<_, MpegTsFormatError>((
                        b.bit(f.pcr_flag)?,
                        b.bit(f.opcr_flag)?,
                        b.bit(f.splicing_point_flag)?,
                        b.bit(f.transport_private_data_flag)?,
                        b.bit(f.adaptation_field_extension_flag)?,
                    ))
                })?;
                if pcr_flag {
                    if sub.remaining() < Pcr::LEN {
                        return Err(MpegTsFormatError::AdaptationFieldBodyTooShort {
                            flag: "pcr",
                            needed: Pcr::LEN,
                            remaining: sub.remaining(),
                        });
                    }
                    af.pcr = Some(Pcr::decode_field(sub, f.pcr)?);
                }
                if opcr_flag {
                    if sub.remaining() < Pcr::LEN {
                        return Err(MpegTsFormatError::AdaptationFieldBodyTooShort {
                            flag: "opcr",
                            needed: Pcr::LEN,
                            remaining: sub.remaining(),
                        });
                    }
                    af.opcr = Some(Pcr::decode_field(sub, f.opcr)?);
                }
                if splicing_point_flag {
                    if sub.remaining() < 1 {
                        return Err(MpegTsFormatError::AdaptationFieldBodyTooShort {
                            flag: "splice_countdown",
                            needed: 1,
                            remaining: sub.remaining(),
                        });
                    }
                    af.splice_countdown = Some(sub.i8(f.splice_countdown)?);
                }
                if transport_private_data_flag {
                    if sub.remaining() < 1 {
                        return Err(MpegTsFormatError::AdaptationFieldBodyTooShort {
                            flag: "transport_private_data_length",
                            needed: 1,
                            remaining: sub.remaining(),
                        });
                    }
                    let remaining_after_len = sub.remaining().saturating_sub(1);
                    let priv_len = sub.try_map_u8(f.private_data_length, |declared| {
                        if usize::from(declared) > remaining_after_len {
                            Err(MpegTsFormatError::AdaptationPrivateDataLength {
                                declared,
                                remaining: remaining_after_len,
                            })
                        } else {
                            Ok(declared)
                        }
                    })?;
                    af.transport_private_data =
                        Some(sub.bytes(f.transport_private_data, usize::from(priv_len))?);
                }
                if adaptation_field_extension_flag {
                    if sub.remaining() < 1 {
                        return Err(MpegTsFormatError::AdaptationFieldBodyTooShort {
                            flag: "adaptation_field_extension_length",
                            needed: 1,
                            remaining: sub.remaining(),
                        });
                    }
                    let remaining_after_len = sub.remaining().saturating_sub(1);
                    let ext_len = sub.try_map_u8(f.extension_length, |declared| {
                        if usize::from(declared) > remaining_after_len {
                            Err(MpegTsFormatError::AdaptationExtensionLength {
                                declared,
                                remaining: remaining_after_len,
                            })
                        } else {
                            Ok(declared)
                        }
                    })?;
                    af.extension_data = Some(sub.bytes(f.extension_data, usize::from(ext_len))?);
                }
                let stuffing_len = sub.remaining();
                if stuffing_len > 0 {
                    let _ = sub.bytes(f.stuffing, stuffing_len)?;
                    af.stuffing_len = stuffing_len;
                }
                Ok(af)
            },
        )?;
        Ok((af, 1 + af_len_usize))
    }

    fn write_bytes(&self, w: &mut ByteWriter<'_>) -> MpegTsFormatResult<()> {
        let body_len = self.body_len()?;
        let body_len_u8 = u8::try_from(body_len).map_err(|_| {
            MpegTsFormatError::FieldOutOfRange("adaptation_field_length exceeds 255 bytes")
        })?;
        w.write_u8(body_len_u8);
        if body_len == 0 {
            return Ok(());
        }
        let flags = (u8::from(self.discontinuity_indicator) << 7)
            | (u8::from(self.random_access_indicator) << 6)
            | (u8::from(self.elementary_stream_priority_indicator) << 5)
            | (u8::from(self.pcr.is_some()) << 4)
            | (u8::from(self.opcr.is_some()) << 3)
            | (u8::from(self.splice_countdown.is_some()) << 2)
            | (u8::from(self.transport_private_data.is_some()) << 1)
            | u8::from(self.extension_data.is_some());
        w.write_u8(flags);
        if let Some(pcr) = self.pcr {
            pcr.write_bytes(w)?;
        }
        if let Some(opcr) = self.opcr {
            opcr.write_bytes(w)?;
        }
        if let Some(countdown) = self.splice_countdown {
            w.write_i8(countdown);
        }
        if let Some(priv_data) = &self.transport_private_data {
            let len = u8::try_from(priv_data.len()).map_err(|_| {
                MpegTsFormatError::FieldOutOfRange("transport_private_data exceeds 255 bytes")
            })?;
            w.write_u8(len);
            w.write_slice(priv_data);
        }
        if let Some(ext) = &self.extension_data {
            let len = u8::try_from(ext.len()).map_err(|_| {
                MpegTsFormatError::FieldOutOfRange("adaptation_field_extension exceeds 255 bytes")
            })?;
            w.write_u8(len);
            w.write_slice(ext);
        }
        for _ in 0..self.stuffing_len {
            w.write_u8(0xFF);
        }
        Ok(())
    }
}

/// Complete 188-byte MPEG-2 Transport Stream packet.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "mpegts_packet",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.2",
    semantics = "2.4.3.3"
)]
#[wire_scope(header, doc = "Fixed 4-byte transport stream packet header.")]
#[wire_scope(header_bits, doc = "Bit-packed header fields following sync_byte.")]
#[wire_transient(sync_byte, domain = Fixed, hex, doc = "Fixed 0x47 packet synchronization byte.")]
pub struct TsPacket {
    /// Indicates at least one uncorrectable bit error exists in the packet.
    #[wire(domain = Flag)]
    pub transport_error_indicator: bool,
    /// Signals start of a new PES packet or PSI section within the payload.
    #[wire(domain = Flag)]
    pub payload_unit_start_indicator: bool,
    /// Marks the packet as higher priority than other packets with the same PID.
    #[wire(domain = Flag)]
    pub transport_priority: bool,
    /// 13-bit packet identifier selecting the elementary stream or PSI table.
    #[wire(values = Pid, hex)]
    pub pid: Pid,
    /// 2-bit scrambling mode applied to the packet payload.
    #[wire(values = ScramblingControl)]
    pub transport_scrambling_control: ScramblingControl,
    /// 2-bit indicator specifying whether an adaptation field and/or payload follows.
    #[wire(values = AdaptationFieldControl)]
    pub adaptation_field_control: AdaptationFieldControl,
    /// 4-bit counter incrementing modulo 16 with each packet carrying payload on the same PID.
    #[wire(domain = Numeric)]
    pub continuity_counter: u8,
    /// Optional adaptation field carrying flags, PCR/OPCR, splice data, or stuffing.
    #[wire(domain = Structure)]
    pub adaptation_field: Option<AdaptationField>,
    /// Elementary stream or PSI payload bytes following the header and adaptation field.
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

impl TsPacket {
    /// Pack a slice of payload bytes into one 188-byte packet, inserting minimal
    /// `0xFF` stuffing inside an adaptation field when `payload.len() < 184`.
    pub fn pack_payload(
        pid: Pid,
        payload_unit_start_indicator: bool,
        continuity_counter: u8,
        mut adaptation: Option<AdaptationField>,
        payload: &[u8],
    ) -> MpegTsFormatResult<(Self, usize)> {
        let base_af_len = match &adaptation {
            Some(af) => af.total_len()?,
            None => 0,
        };
        if base_af_len > TS_MAX_PAYLOAD_LEN {
            return Err(MpegTsFormatError::PayloadOverflow {
                actual: base_af_len,
                max: TS_MAX_PAYLOAD_LEN,
            });
        }
        let available_for_payload = TS_MAX_PAYLOAD_LEN - base_af_len;
        let take = payload.len().min(available_for_payload);
        let shortfall = available_for_payload - take;

        let afc = if take == 0 {
            let af = adaptation.get_or_insert_with(AdaptationField::default);
            let current_body = af.body_len()?;
            if current_body == 0 {
                // `af_len = 183` requires the flags byte (`1 + 182 stuffing`).
                af.stuffing_len = TS_MAX_PAYLOAD_LEN - 2;
            } else {
                af.stuffing_len += TS_MAX_PAYLOAD_LEN - 1 - current_body;
            }
            AdaptationFieldControl::AdaptationOnly
        } else if shortfall > 0 {
            let af = adaptation.get_or_insert_with(AdaptationField::default);
            let current_total = af.total_len()?;
            let current_body = af.body_len()?;
            let needed_total = TS_MAX_PAYLOAD_LEN - take;
            if needed_total == 1 {
                // Only `adaptation_field_length = 0` fits (1 byte, zero flags/stuffing).
                debug_assert_eq!(current_body, 0);
            } else if current_body == 0 {
                // First stuffing byte (or 2-byte `af_len=1, flags=0x00`) needs the flags byte right after `af_len`.
                af.force_flags_byte = needed_total == 2;
                af.stuffing_len = needed_total - 2;
            } else {
                af.stuffing_len += needed_total - current_total;
            }
            AdaptationFieldControl::AdaptationAndPayload
        } else if adaptation.is_some() {
            AdaptationFieldControl::AdaptationAndPayload
        } else {
            AdaptationFieldControl::PayloadOnly
        };

        Ok((
            Self {
                transport_error_indicator: false,
                payload_unit_start_indicator,
                transport_priority: false,
                pid,
                transport_scrambling_control: ScramblingControl::NotScrambled,
                adaptation_field_control: afc,
                continuity_counter: continuity_counter & 0x0F,
                adaptation_field: adaptation,
                payload: Bytes::copy_from_slice(&payload[..take]),
            },
            take,
        ))
    }

    /// Construct a standard 188-byte NULL padding packet (`PID = 0x1FFF`).
    pub fn null_packet(continuity_counter: u8) -> Self {
        Self {
            transport_error_indicator: false,
            payload_unit_start_indicator: false,
            transport_priority: false,
            pid: Pid::NULL,
            transport_scrambling_control: ScramblingControl::NotScrambled,
            adaptation_field_control: AdaptationFieldControl::PayloadOnly,
            continuity_counter: continuity_counter & 0x0F,
            adaptation_field: None,
            payload: Bytes::from_static(&[0xFF; TS_MAX_PAYLOAD_LEN]),
        }
    }

    /// Byte offset of the TS payload within this 188-byte packet (equals 188 when payload is absent).
    pub fn payload_offset(&self) -> usize {
        TS_PACKET_LEN - self.payload.len()
    }
}

impl WireInspect for TsPacket {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let (
            transport_error_indicator,
            payload_unit_start_indicator,
            transport_priority,
            pid,
            transport_scrambling_control,
            adaptation_field_control,
            continuity_counter,
        ) = c.scope(f.header, |c| -> MpegTsFormatResult<_> {
            c.try_map_u8(f.sync_byte, |byte| {
                if byte == TS_SYNC_BYTE {
                    Ok(byte)
                } else {
                    Err(MpegTsFormatError::SyncByte { actual: byte })
                }
            })?;
            c.msb_fields::<3, _, _, _, _>(f.header_bits, |b| {
                let tei = b.bit(f.transport_error_indicator)?;
                let pusi = b.bit(f.payload_unit_start_indicator)?;
                let prio = b.bit(f.transport_priority)?;
                let pid = Pid::from_masked(b.u16_bits(f.pid, 13)?);
                let scrambling =
                    ScramblingControl::from_bits(b.u8_bits(f.transport_scrambling_control, 2)?);
                let afc = b.try_map_bits(f.adaptation_field_control, 2, |raw| {
                    AdaptationFieldControl::try_from_bits(raw as u8)
                })?;
                let cc = b.u8_bits(f.continuity_counter, 4)?;
                Ok::<_, MpegTsFormatError>((tei, pusi, prio, pid, scrambling, afc, cc))
            })
        })?;
        let mut consumed = TS_HEADER_LEN;
        let adaptation_field = if adaptation_field_control.has_adaptation() {
            let (af, af_total) = AdaptationField::decode_from_packet(c, adaptation_field_control)?;
            consumed += af_total;
            Some(af)
        } else {
            None
        };
        let payload = if adaptation_field_control.has_payload() {
            c.bytes(f.payload, TS_PACKET_LEN - consumed)?
        } else {
            Bytes::new()
        };
        Ok(Self {
            transport_error_indicator,
            payload_unit_start_indicator,
            transport_priority,
            pid,
            transport_scrambling_control,
            adaptation_field_control,
            continuity_counter,
            adaptation_field,
            payload,
        })
    }
}

impl WireDecode for TsPacket {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TsPacket {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.continuity_counter > 0x0F {
            return Err(MpegTsFormatError::FieldOutOfRange(
                "continuity_counter exceeds 4 bits",
            ));
        }
        let af_total = match (&self.adaptation_field, self.adaptation_field_control) {
            (Some(af), afc) if afc.has_adaptation() => af.total_len()?,
            (None, afc) if !afc.has_adaptation() => 0,
            _ => {
                return Err(MpegTsFormatError::FieldOutOfRange(
                    "adaptation_field presence disagrees with adaptation_field_control",
                ));
            }
        };
        let total = TS_HEADER_LEN + af_total + self.payload.len();
        if total != TS_PACKET_LEN {
            return Err(MpegTsFormatError::PayloadOverflow {
                actual: total,
                max: TS_PACKET_LEN,
            });
        }
        if self.adaptation_field_control.has_payload() && self.payload.is_empty() {
            return Err(MpegTsFormatError::FieldOutOfRange(
                "payload missing when adaptation_field_control requires payload",
            ));
        }
        if !self.adaptation_field_control.has_payload() && !self.payload.is_empty() {
            return Err(MpegTsFormatError::FieldOutOfRange(
                "payload present when adaptation_field_control omits payload",
            ));
        }
        w.transaction(|w| -> MpegTsFormatResult<()> {
            w.write_u8(TS_SYNC_BYTE);
            let pid = self.pid.get();
            let b1 = (u8::from(self.transport_error_indicator) << 7)
                | (u8::from(self.payload_unit_start_indicator) << 6)
                | (u8::from(self.transport_priority) << 5)
                | ((pid >> 8) as u8 & 0x1F);
            w.write_u8(b1);
            w.write_u8((pid & 0xFF) as u8);
            let b3 = ((self.transport_scrambling_control as u8) << 6)
                | ((self.adaptation_field_control as u8) << 4)
                | (self.continuity_counter & 0x0F);
            w.write_u8(b3);
            if let Some(af) = &self.adaptation_field {
                af.write_bytes(w)?;
            }
            w.write_slice(&self.payload);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        TS_PACKET_LEN
    }
}

wire_codec::value_table! {
    CopyPermission, "m2ts.copy_permission_indicator", media_standards::AACS_BD_PRERECORDED_0953, "Table 7-1",
    [
        (Exact(0), Assigned, "Unencrypted", "The BD-ROM clip content is unencrypted."),
        (Range(1, 2), Reserved, "Reserved", "AACS players treat either reserved code as encrypted."),
        (Exact(3), Assigned, "Encrypted", "The BD-ROM clip content is encrypted."),
    ]
}

/// 192-byte BDAV M2TS packet (`4-byte TP_extra_header + 188-byte TS packet`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "m2ts_packet", spec = media_standards::BDMV_PART_3)]
#[wire_scope(
    tp_extra_header,
    doc = "4-byte TP_extra_header prepended to each 188-byte transport packet."
)]
pub struct M2tsPacket {
    /// Copy permission code in the extra header, interpreted here for AACS pre-recorded BD-ROM.
    #[wire(values = CopyPermission)]
    pub copy_permission_indicator: u8,
    /// 30-bit arrival time stamp clocked at 27 MHz for variable-bitrate delivery.
    #[wire(domain = Numeric)]
    pub arrival_time_stamp: u32,
    /// Encapsulated 188-byte MPEG-2 Transport Stream packet.
    #[wire(
        domain = Structure,
        direct_only,
        spec = media_standards::ISO_13818_1_2022,
        syntax = "2.4.3.2",
        semantics = "2.4.3.3"
    )]
    pub packet: TsPacket,
}

impl WireInspect for M2tsPacket {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let (copy_permission_indicator, arrival_time_stamp) =
            c.msb_fields::<4, _, _, _, _>(f.tp_extra_header, |b| {
                let cpi = b.u8_bits(f.copy_permission_indicator, 2)?;
                let ats = b.u32_bits(f.arrival_time_stamp, 30)?;
                Ok::<_, WireCodecError>((cpi, ats))
            })?;
        let packet = c.scope(f.packet, TsPacket::decode_wire)?;
        Ok(Self {
            copy_permission_indicator,
            arrival_time_stamp,
            packet,
        })
    }
}

impl WireDecode for M2tsPacket {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for M2tsPacket {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.copy_permission_indicator > 0x03 || self.arrival_time_stamp > 0x3FFF_FFFF {
            return Err(MpegTsFormatError::FieldOutOfRange(
                "TP_extra_header field exceeds bit width",
            ));
        }
        w.transaction(|w| -> MpegTsFormatResult<()> {
            let word = (u32::from(self.copy_permission_indicator) << 30) | self.arrival_time_stamp;
            w.write_u32_be(word);
            self.packet.encode(w)
        })
    }

    fn encoded_size_hint(&self) -> usize {
        M2TS_PACKET_LEN
    }
}

/// 204-byte DVB Transport Stream packet (`188-byte TS packet + 16-byte Reed-Solomon parity`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ts204_packet", spec = media_standards::ETSI_EN_300_421_V112)]
#[wire_transient(
    rs_parity,
    domain = Bytes,
    unit = "bytes",
    doc = "16-byte shortened Reed-Solomon RS(204,188) error-protection parity trailer."
)]
pub struct Ts204Packet {
    /// Encapsulated 188-byte MPEG-2 Transport Stream packet.
    #[wire(
        domain = Structure,
        direct_only,
        spec = media_standards::ISO_13818_1_2022,
        syntax = "2.4.3.2",
        semantics = "2.4.3.3"
    )]
    pub packet: TsPacket,
}

impl WireInspect for Ts204Packet {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let packet = c.scope(f.packet, TsPacket::decode_wire)?;
        let _parity = c.bytes(f.rs_parity, DVB_RS_PARITY_LEN)?;
        Ok(Self { packet })
    }
}

impl WireDecode for Ts204Packet {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Ts204Packet {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        w.transaction(|w| -> MpegTsFormatResult<()> {
            self.packet.encode(w)?;
            w.write_slice(&[0u8; DVB_RS_PARITY_LEN]);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        TS_204_PACKET_LEN
    }
}

/// Transport packet stride on the wire/container.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TsPacketStride {
    #[default]
    Ts188,
    M2ts192,
    Ts204,
}

impl TsPacketStride {
    #[inline]
    pub const fn packet_len(self) -> usize {
        match self {
            Self::Ts188 => TS_PACKET_LEN,
            Self::M2ts192 => M2TS_PACKET_LEN,
            Self::Ts204 => TS_204_PACKET_LEN,
        }
    }

    #[inline]
    pub const fn ts_offset(self) -> usize {
        match self {
            Self::Ts188 | Self::Ts204 => 0,
            Self::M2ts192 => M2TS_EXTRA_HEADER_LEN,
        }
    }
}

/// Detect framing on a streaming prefix using only `>= 3` consecutive `0x47` sync bytes.
/// Avoids locking falsely onto 1–2 packet modulo multiples before EOF.
pub fn detect_ts_stride_streaming(bytes: &[u8]) -> Option<(TsPacketStride, usize)> {
    for stride in [
        TsPacketStride::Ts188,
        TsPacketStride::M2ts192,
        TsPacketStride::Ts204,
    ] {
        if let Some(off) = find_sync_offset(bytes, stride, 3) {
            return Some((stride, off));
        }
    }
    None
}

/// Detect whether `bytes` contains 188-byte TS, 192-byte BDAV M2TS, or 204-byte DVB TS framing.
/// Prefers `>= 3` consecutive `0x47` sync bytes; accepts 1–2 packets only when
/// `bytes.len()` is an exact multiple aligned at offset 0 (for complete buffers / EOF).
pub fn detect_ts_stride(bytes: &[u8]) -> Option<(TsPacketStride, usize)> {
    if let Some(found) = detect_ts_stride_streaming(bytes) {
        return Some(found);
    }
    for stride in [
        TsPacketStride::Ts188,
        TsPacketStride::M2ts192,
        TsPacketStride::Ts204,
    ] {
        let step = stride.packet_len();
        let sync_off = stride.ts_offset();
        if bytes.len() >= step
            && bytes.len().is_multiple_of(step)
            && bytes[sync_off] == TS_SYNC_BYTE
            && (bytes.len() < step * 2 || bytes[step + sync_off] == TS_SYNC_BYTE)
        {
            return Some((stride, 0));
        }
    }
    None
}

/// Find the earliest offset starting `min_run` consecutive packets with `0x47` sync bytes.
pub fn find_sync_offset(bytes: &[u8], stride: TsPacketStride, min_run: usize) -> Option<usize> {
    let min_run = min_run.max(1);
    let step = stride.packet_len();
    let sync_off = stride.ts_offset();
    let required = (min_run - 1).checked_mul(step)?.checked_add(sync_off + 1)?;
    if bytes.len() < required {
        return None;
    }
    let last_start = bytes.len() - required;
    for start in 0..=last_start {
        if (0..min_run).all(|i| bytes[start + i * step + sync_off] == TS_SYNC_BYTE) {
            return Some(start);
        }
    }
    None
}

/// Split an arbitrary byte slice into 188-byte packet payloads (for convenience in tests/tools).
pub fn packetize_bytes(
    pid: Pid,
    cc: &mut u8,
    mut pusi: bool,
    mut first_adaptation: Option<AdaptationField>,
    data: &[u8],
) -> MpegTsFormatResult<Vec<Bytes>> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    loop {
        let mut buf = BytesMut::with_capacity(TS_PACKET_LEN);
        let (packet, taken) =
            TsPacket::pack_payload(pid, pusi, *cc, first_adaptation.take(), &data[offset..])?;
        *cc = (*cc + 1) & 0x0F;
        pusi = false;
        packet.encode(&mut ByteWriter::new(&mut buf))?;
        out.push(buf.freeze());
        offset += taken;
        if offset >= data.len() {
            break;
        }
    }
    Ok(out)
}
