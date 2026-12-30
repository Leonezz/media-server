//! Pure Sans-I/O ANSI/SCTE 35 `splice_info_section` wire syntax, MPEG-2 CRC-32, and `WireInspect`.

pub mod errors;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectValues, StructSchema, ValueTable,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

pub use errors::{Scte35Error, Scte35Result};

pub const SCTE35_TABLE_ID: u8 = 0xFC;
pub const SCTE35_SCHEME_ID_URI: &str = "urn:scte:scte35:2013:bin";
pub const MAX_SCTE35_DESCRIPTORS: usize = 64;
const CUEI_IDENTIFIER: u32 = u32::from_be_bytes(*b"CUEI");
/// The all-ones authorization tier is ignored by receivers (§9.6.1).
const LEGACY_TIER: u16 = 0x0FFF;
const SAP_UNSPECIFIED: u8 = 0x03;
const NO_ENCRYPTION: u8 = 0;

use wire_codec::crc::{crc32_mpeg2, crc32_mpeg2_chunks};

/// Format SCTE-35 binary section as uppercase `0x...` hex string for HLS `SCTE35-*` attributes.
pub fn encode_hex_0x(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Parse an HLS `0x...` / `0X...` hexadecimal SCTE-35 payload string.
pub fn decode_hex_0x(raw: &str) -> Scte35Result<Bytes> {
    let s = raw.trim();
    let hex = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .ok_or(Scte35Error::InvalidHex("missing 0x prefix"))?;
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return Err(Scte35Error::InvalidHex(
            "expected non-empty even hex digits",
        ));
    }
    let mut out = BytesMut::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.extend_from_slice(&[(hi << 4) | lo]);
    }
    Ok(out.freeze())
}

fn hex_nibble(b: u8) -> Scte35Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(Scte35Error::InvalidHex("invalid hex character")),
    }
}

/// Optional 33-bit 90 kHz PTS splice time (`splice_time()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_time", spec = media_standards::SCTE_35_2023, syntax = "9.8.1", semantics = "9.8.1.1")]
#[wire_scope(bits, doc = "Bit-aligned splice_time syntax fields.")]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Reserved bits padded with ones before pts_time or end of splice_time."
)]
#[wire_transient(
    time_specified_flag,
    domain = Flag,
    doc = "Flag indicating whether the 33-bit pts_time field follows."
)]
pub struct SpliceTime {
    /// Optional 33-bit splice presentation timestamp on a 90 kHz clock.
    #[wire(domain = Numeric, unit = "90kHz")]
    pub pts_time: Option<u64>,
}

impl SpliceTime {
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let mut peek = [0u8; 1];
        if c.peek_up_to(&mut peek) == 0 {
            return Err(Scte35Error::LengthMismatch {
                declared: 1,
                available: 0,
            });
        }
        if (peek[0] & 0x80) != 0 {
            let pts_time = c.msb_fields::<5, _, _, Scte35Error, _>(f.bits, |b| {
                b.bit(f.time_specified_flag)?;
                b.u8_bits(f.reserved, 6)?;
                Ok(b.bits(f.pts_time, 33)?)
            })?;
            Ok(Self {
                pts_time: Some(pts_time),
            })
        } else {
            c.msb_fields::<1, _, _, Scte35Error, _>(f.bits, |b| {
                b.bit(f.time_specified_flag)?;
                b.u8_bits(f.reserved, 7)?;
                Ok(())
            })?;
            Ok(Self { pts_time: None })
        }
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        if let Some(pts) = self.pts_time {
            if pts >= (1u64 << 33) {
                return Err(Scte35Error::InvalidField {
                    field: "pts_time",
                    reason: "exceeds 33 bits",
                });
            }
            let b0 = 0x80u8 | 0x7Eu8 | (((pts >> 32) as u8) & 0x01);
            w.write_u8(b0);
            w.write_u32_be(pts as u32);
        } else {
            w.write_u8(0x7F);
        }
        Ok(())
    }
}

/// Optional 33-bit 90 kHz break duration (`break_duration()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_break_duration", spec = media_standards::SCTE_35_2023, syntax = "9.8.2", semantics = "9.8.2.1")]
#[wire_scope(bits, doc = "Bit-aligned break_duration syntax fields.")]
#[wire_transient(reserved, domain = Reserved, doc = "Six reserved bits between auto_return and duration.")]
pub struct BreakDuration {
    /// Indicates whether receivers automatically return to the network after duration elapses.
    #[wire(domain = Flag)]
    pub auto_return: bool,
    /// Duration of the commercial break in 90 kHz clock ticks.
    #[wire(domain = Numeric, unit = "90kHz")]
    pub duration: u64,
}

impl BreakDuration {
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        c.msb_fields::<5, _, _, Scte35Error, _>(f.bits, |b| {
            let auto_return = b.bit(f.auto_return)?;
            let _ = b.u8_bits(f.reserved, 6)?;
            let duration = b.bits(f.duration, 33)?;
            Ok(Self {
                auto_return,
                duration,
            })
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        if self.duration >= (1u64 << 33) {
            return Err(Scte35Error::InvalidField {
                field: "duration",
                reason: "exceeds 33 bits",
            });
        }
        let b0 =
            (u8::from(self.auto_return) << 7) | 0x7Eu8 | (((self.duration >> 32) as u8) & 0x01);
        w.write_u8(b0);
        w.write_u32_be(self.duration as u32);
        Ok(())
    }
}

/// Component-level splice entry inside [`SpliceInsert`] when `program_splice_flag == false`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_insert_component", spec = media_standards::SCTE_35_2023, syntax = "9.7.3", semantics = "9.7.3.1")]
pub struct SpliceInsertComponent {
    /// Elementary stream component tag targeted by this splice point.
    #[wire(domain = Identifier)]
    pub component_tag: u8,
    /// Optional component-specific splice time when splice_immediate_flag is false.
    #[wire(domain = Structure)]
    pub splice_time: Option<SpliceTime>,
}

/// SCTE-35 `splice_insert()` command (command type `0x05`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_insert", spec = media_standards::SCTE_35_2023, syntax = "9.7.3", semantics = "9.7.3.1")]
#[wire_scope(
    cancel_byte,
    doc = "Byte carrying splice_event_cancel_indicator and trailing reserved bits."
)]
#[wire_scope(
    flags_byte,
    doc = "Splice control flags, event ID compliance indication and reserved bits."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Seven reserved bits in cancel_byte or three reserved bits in flags_byte."
)]
#[wire_transient(
    component_count,
    domain = Numeric,
    doc = "Number of component splice entries present when program_splice_flag is false."
)]
#[wire_transient(
    splice_event_cancel_indicator,
    domain = Flag,
    doc = "Cancels the identified splice event and omits its control flags and payload."
)]
#[wire_transient(
    duration_flag,
    domain = Flag,
    doc = "Indicates whether a break_duration structure follows."
)]
pub struct SpliceInsert {
    /// Unique identifier for the splice event.
    #[wire(domain = Identifier, hex)]
    pub splice_event_id: u32,
    /// Absent for cancellation. Zero asserts that splice_event_id meets the event ID constraints.
    /// One makes no assertion about compliance.
    #[wire(domain = Flag, semantics = "9.7.3.1", constraint = "9.9.3")]
    pub event_id_compliance_flag: Option<bool>,
    /// Indicates whether the splice event exits (true) or re-enters (false) the network feed.
    #[wire(domain = Flag)]
    pub out_of_network_indicator: bool,
    /// Indicates that the splice applies to all program components together.
    #[wire(domain = Flag)]
    pub program_splice_flag: bool,
    /// Indicates that the splice executes at the earliest possible opportunity without a splice_time.
    #[wire(domain = Flag)]
    pub splice_immediate_flag: bool,
    /// Optional program-level splice time when program_splice_flag is true and splice_immediate_flag is false.
    #[wire(domain = Structure)]
    pub splice_time: Option<SpliceTime>,
    /// Per-component splice entries present when program_splice_flag is false.
    #[wire(domain = Structure)]
    pub components: Vec<SpliceInsertComponent>,
    /// Optional break duration present when duration_flag is true.
    #[wire(domain = Structure)]
    pub break_duration: Option<BreakDuration>,
    /// Unique identifier for a viewing event within the service.
    #[wire(domain = Identifier)]
    pub unique_program_id: u16,
    /// Index of the specific avail within the current viewing event.
    #[wire(domain = Numeric)]
    pub avail_num: u8,
    /// Total number of expected avails within the current viewing event.
    #[wire(domain = Numeric)]
    pub avails_expected: u8,
}

impl SpliceInsert {
    /// Cancellation omits the entire flags byte, including event_id_compliance_flag.
    pub const fn splice_event_cancel_indicator(&self) -> bool {
        self.event_id_compliance_flag.is_none()
    }

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let cf = &SpliceInsertComponent::F;
        let splice_event_id = c.u32_be(f.splice_event_id)?;
        let splice_event_cancel_indicator =
            c.msb_fields::<1, _, _, Scte35Error, _>(f.cancel_byte, |b| {
                let cancel = b.bit(f.splice_event_cancel_indicator)?;
                let _ = b.u8_bits(f.reserved, 7)?;
                Ok(cancel)
            })?;
        if splice_event_cancel_indicator {
            return Ok(Self {
                splice_event_id,
                event_id_compliance_flag: None,
                out_of_network_indicator: false,
                program_splice_flag: false,
                splice_immediate_flag: false,
                splice_time: None,
                components: Vec::new(),
                break_duration: None,
                unique_program_id: 0,
                avail_num: 0,
                avails_expected: 0,
            });
        }
        let (
            out_of_network_indicator,
            program_splice_flag,
            duration_flag,
            splice_immediate_flag,
            event_id_compliance_flag,
        ) = c.msb_fields::<1, _, _, Scte35Error, _>(f.flags_byte, |b| {
            let oon = b.bit(f.out_of_network_indicator)?;
            let prog = b.bit(f.program_splice_flag)?;
            let dur = b.bit(f.duration_flag)?;
            let imm = b.bit(f.splice_immediate_flag)?;
            let compliance = b.bit(f.event_id_compliance_flag)?;
            let _ = b.u8_bits(f.reserved, 3)?;
            Ok((oon, prog, dur, imm, compliance))
        })?;
        let splice_time = if program_splice_flag && !splice_immediate_flag {
            Some(c.scope(f.splice_time, SpliceTime::decode_wire)?)
        } else {
            None
        };
        let mut components = Vec::new();
        if !program_splice_flag {
            let count = usize::from(c.u8(f.component_count)?);
            let min_entry_bytes = if splice_immediate_flag { 1 } else { 2 };
            let min_total = count.saturating_mul(min_entry_bytes);
            if c.remaining() < min_total {
                return Err(Scte35Error::LengthMismatch {
                    declared: min_total,
                    available: c.remaining(),
                });
            }
            components.reserve(count);
            for idx in 0..count {
                let comp = c.scope_indexed(f.components, idx as u32, |sc| {
                    let component_tag = sc.u8(cf.component_tag)?;
                    let st = if !splice_immediate_flag {
                        Some(sc.scope(cf.splice_time, SpliceTime::decode_wire)?)
                    } else {
                        None
                    };
                    Ok::<_, Scte35Error>(SpliceInsertComponent {
                        component_tag,
                        splice_time: st,
                    })
                })?;
                components.push(comp);
            }
        }
        let break_duration = if duration_flag {
            Some(c.scope(f.break_duration, BreakDuration::decode_wire)?)
        } else {
            None
        };
        let unique_program_id = c.u16_be(f.unique_program_id)?;
        let avail_num = c.u8(f.avail_num)?;
        let avails_expected = c.u8(f.avails_expected)?;
        Ok(Self {
            splice_event_id,
            event_id_compliance_flag: Some(event_id_compliance_flag),
            out_of_network_indicator,
            program_splice_flag,
            splice_immediate_flag,
            splice_time,
            components,
            break_duration,
            unique_program_id,
            avail_num,
            avails_expected,
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        if self.program_splice_flag && !self.components.is_empty() {
            return Err(Scte35Error::InvalidField {
                field: "components",
                reason: "components must be empty when program_splice_flag is true",
            });
        }
        w.write_u32_be(self.splice_event_id);
        w.write_u8((u8::from(self.splice_event_cancel_indicator()) << 7) | 0x7F);
        let Some(compliance) = self.event_id_compliance_flag else {
            return Ok(());
        };
        let flags = (u8::from(self.out_of_network_indicator) << 7)
            | (u8::from(self.program_splice_flag) << 6)
            | (u8::from(self.break_duration.is_some()) << 5)
            | (u8::from(self.splice_immediate_flag) << 4)
            | (u8::from(compliance) << 3)
            | 0x07;
        w.write_u8(flags);
        if self.program_splice_flag && !self.splice_immediate_flag {
            let st = self.splice_time.unwrap_or(SpliceTime { pts_time: None });
            st.encode_to(w)?;
        }
        if !self.program_splice_flag {
            let count =
                u8::try_from(self.components.len()).map_err(|_| Scte35Error::InvalidField {
                    field: "component_count",
                    reason: "exceeds 255 components",
                })?;
            w.write_u8(count);
            for comp in &self.components {
                w.write_u8(comp.component_tag);
                if !self.splice_immediate_flag {
                    let st = comp.splice_time.unwrap_or(SpliceTime { pts_time: None });
                    st.encode_to(w)?;
                }
            }
        }
        if let Some(bd) = self.break_duration {
            bd.encode_to(w)?;
        }
        w.write_u16_be(self.unique_program_id);
        w.write_u8(self.avail_num);
        w.write_u8(self.avails_expected);
        Ok(())
    }
}

wire_codec::value_table! {
    CommandType, "scte35.splice_command_type", media_standards::SCTE_35_2023, "Table 7",
    [
        (Exact(SpliceCommand::NULL as u64), Assigned, "splice_null", "Carries no splice event or command payload."),
        (Range(0x01, 0x03), Reserved, "Reserved", "Reserved for future splice commands."),
        (Exact(0x04), Assigned, "splice_schedule", "Schedules one or more splice events."),
        (Exact(SpliceCommand::INSERT as u64), Assigned, "splice_insert", "Inserts or cancels a splice event."),
        (Exact(SpliceCommand::TIME_SIGNAL as u64), Assigned, "time_signal", "Signals a splice time for associated descriptors."),
        (Exact(SpliceCommand::BANDWIDTH_RESERVATION as u64), Assigned, "bandwidth_reservation", "Reserves message bandwidth without a splice event."),
        (Range(0x08, 0xFE), Reserved, "Reserved", "Reserved for future splice commands."),
        (Exact(SpliceCommand::PRIVATE as u64), Assigned, "private_command", "A registered identifier selects the private command syntax."),
    ]
}

/// SCTE-35 `splice_command_type` discriminated payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_command", spec = media_standards::SCTE_35_2023, syntax = "9.7", semantics = "9.7", variant_scopes)]
#[wire_transient(
    command_identifier,
    domain = Identifier,
    hex,
    doc = "32-bit private_command registration identifier."
)]
#[wire_transient(
    private_payload,
    domain = Opaque,
    doc = "Opaque bytes belonging to a private_command payload."
)]
#[wire_transient(
    unknown_payload,
    domain = Opaque,
    doc = "Opaque bytes belonging to an unrecognized splice command type."
)]
pub enum SpliceCommand {
    /// Null splice command (`0x00`) carrying no payload.
    SpliceNull,
    /// Program or component splice insertion command (`0x05`).
    SpliceInsert(SpliceInsert),
    /// Program time signal command (`0x06`) carrying a single splice_time.
    TimeSignal(SpliceTime),
    /// Bandwidth reservation command (`0x07`) carrying no payload.
    BandwidthReservation,
    /// Private extension command (`0xFF`) carrying a 32-bit identifier and opaque bytes.
    PrivateCommand {
        #[wire(hex)]
        identifier: u32,
        private_bytes: Bytes,
    },
    /// Unrecognized splice command type preserved as raw bytes.
    Unknown {
        #[wire(hex)]
        command_type: u8,
        bytes: Bytes,
    },
}

impl SpliceCommand {
    const NULL: u8 = 0x00;
    const INSERT: u8 = 0x05;
    const TIME_SIGNAL: u8 = 0x06;
    const BANDWIDTH_RESERVATION: u8 = 0x07;
    const PRIVATE: u8 = 0xFF;

    pub fn command_type(&self) -> u8 {
        match self {
            Self::SpliceNull => Self::NULL,
            Self::SpliceInsert(_) => Self::INSERT,
            Self::TimeSignal(_) => Self::TIME_SIGNAL,
            Self::BandwidthReservation => Self::BANDWIDTH_RESERVATION,
            Self::PrivateCommand { .. } => Self::PRIVATE,
            Self::Unknown { command_type, .. } => *command_type,
        }
    }

    fn encode_to_bytes(&self) -> Scte35Result<Bytes> {
        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        match self {
            Self::SpliceNull | Self::BandwidthReservation => {}
            Self::SpliceInsert(ins) => ins.encode_to(&mut w)?,
            Self::TimeSignal(st) => st.encode_to(&mut w)?,
            Self::PrivateCommand {
                identifier,
                private_bytes,
            } => {
                w.write_u32_be(*identifier);
                w.write_slice(private_bytes);
            }
            Self::Unknown { bytes, .. } => w.write_slice(bytes),
        }
        Ok(buf.freeze())
    }

    fn decode_with_type<C: ByteCursor>(c: &mut C, cmd_type: u8) -> Scte35Result<Self> {
        let f = &Self::F;
        match cmd_type {
            Self::NULL => Ok(Self::SpliceNull),
            Self::INSERT => Ok(Self::SpliceInsert(
                c.scope(f.splice_insert, SpliceInsert::decode_wire)?,
            )),
            Self::TIME_SIGNAL => Ok(Self::TimeSignal(
                c.scope(f.time_signal, SpliceTime::decode_wire)?,
            )),
            Self::BANDWIDTH_RESERVATION => Ok(Self::BandwidthReservation),
            Self::PRIVATE => {
                let identifier = c.u32_be(f.command_identifier)?;
                let private_bytes = c.remaining_bytes(f.private_payload);
                Ok(Self::PrivateCommand {
                    identifier,
                    private_bytes,
                })
            }
            other => {
                let bytes = c.remaining_bytes(f.unknown_payload);
                Ok(Self::Unknown {
                    command_type: other,
                    bytes,
                })
            }
        }
    }
}

/// Component-level segmentation entry inside [`SegmentationDescriptor`] when `program_segmentation_flag == false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_segmentation_component", spec = media_standards::SCTE_35_2023, syntax = "10.3.3", semantics = "10.3.3.1")]
#[wire_scope(
    pts_offset_bits,
    doc = "Five-byte field holding seven reserved bits and the 33-bit pts_offset."
)]
#[wire_transient(reserved, domain = Reserved, doc = "Seven reserved bits preceding pts_offset.")]
pub struct SegmentationComponent {
    /// Elementary stream component tag for this segmentation entry.
    #[wire(domain = Identifier)]
    pub component_tag: u8,
    /// Signed-free 33-bit 90 kHz PTS offset applied to the component.
    #[wire(domain = Numeric, unit = "90kHz")]
    pub pts_offset: u64,
}

wire_codec::value_table! {
    DeviceRestrictions, "scte35.device_restrictions", media_standards::SCTE_35_2023, "Table 21",
    [
        (Exact(0), Assigned, "Restrict group 0", "Devices in externally defined group 0 are excluded."),
        (Exact(1), Assigned, "Restrict group 1", "Devices in externally defined group 1 are excluded."),
        (Exact(2), Assigned, "Restrict group 2", "Devices in externally defined group 2 are excluded."),
        (Exact(3), Assigned, "None", "No device restrictions apply."),
    ]
}

wire_codec::value_table! {
    UpidType, "scte35.segmentation_upid_type", media_standards::SCTE_35_2023, "Table 22",
    [
        (Exact(0x00), Assigned, "Not used", "No UPID is present and the length is zero."),
        (Exact(0x01), Deprecated, "User defined", "Legacy user-defined identifier, superseded by managed private UPID."),
        (Exact(0x02), Deprecated, "ISCI", "Eight-character commercial identifier, superseded by Ad-ID."),
        (Exact(0x03), Assigned, "Ad-ID", "Twelve-character advertising identifier."),
        (Exact(0x04), Assigned, "UMID", "32-byte SMPTE unique material identifier."),
        (Exact(0x05), Deprecated, "ISAN", "Legacy eight-byte audiovisual number, superseded by versioned ISAN."),
        (Exact(0x06), Assigned, "Versioned ISAN", "Twelve-byte versioned audiovisual number defined in ISO 15706-2."),
        (Exact(0x07), Assigned, "TID", "Twelve-character Tribune Media Systems program identifier."),
        (Exact(0x08), Assigned, "TI", "Eight-byte AiringID identifying one airing within a network."),
        (Exact(0x09), Assigned, "ADI", "CableLabs metadata identifier."),
        (Exact(0x0A), Assigned, "EIDR", "Twelve-byte compact binary identifier from the Entertainment Identifier Registry."),
        (Exact(0x0B), Assigned, "ATSC content identifier", "Content identifier structure defined by ATSC A/57B."),
        (Exact(0x0C), Assigned, "MPU", "Managed private UPID with its own format identifier."),
        (Exact(0x0D), Assigned, "MID", "Sequence of typed UPIDs with individual lengths."),
        (Exact(0x0E), Assigned, "ADS information", "Advertising decision service information."),
        (Exact(0x0F), Assigned, "URI", "Uniform resource identifier according to RFC 3986."),
        (Exact(0x10), Assigned, "UUID", "Sixteen-byte universally unique identifier."),
        (Exact(0x11), Assigned, "SCR", "Segment content reference."),
        (Range(0x12, 0xFF), Reserved, "Reserved", "Reserved for future UPID types."),
    ]
}

wire_codec::value_table! {
    SegmentationType, "scte35.segmentation_type_id", media_standards::SCTE_35_2023, "Table 23",
    [
        (Exact(0x00), Unspecified, "Not indicated", "No segmentation type is indicated."),
        (Exact(0x01), Assigned, "Content identification", "Identifies content through a nonzero UPID type."),
        (Exact(0x02), Private, "Private", "The event type is privately defined."),
        (Range(0x03, 0x0F), Reserved, "Reserved", "Reserved for future segmentation types."),
        (Exact(0x10), Assigned, "Program start", "Marks the start of a program."),
        (Exact(0x11), Assigned, "Program end", "Marks the end of a program."),
        (Exact(0x12), Assigned, "Program early termination", "A program ends before its planned end."),
        (Exact(0x13), Assigned, "Program breakaway", "The network temporarily leaves the program."),
        (Exact(0x14), Assigned, "Program resumption", "The network returns to the program."),
        (Exact(0x15), Assigned, "Program runover planned", "The program continues beyond its original end as planned."),
        (Exact(0x16), Assigned, "Program runover unplanned", "The program unexpectedly continues beyond its original end."),
        (Exact(0x17), Assigned, "Program overlap start", "A new program starts while another is still active."),
        (Exact(0x18), Assigned, "Program blackout override", "Overrides the program blackout."),
        (Exact(0x19), Assigned, "Program join", "Joins a program already in progress."),
        (Exact(0x1A), Assigned, "Program immediate resumption", "Signals an immediate return to a program."),
        (Range(0x1B, 0x1F), Reserved, "Reserved", "Reserved for future segmentation types."),
        (Exact(0x20), Assigned, "Chapter start", "Marks the start of a chapter."),
        (Exact(0x21), Assigned, "Chapter end", "Marks the end of a chapter."),
        (Exact(0x22), Assigned, "Break start", "Marks the start of a break."),
        (Exact(0x23), Assigned, "Break end", "Marks the end of a break."),
        (Exact(0x24), Deprecated, "Opening credit start", "Legacy start of opening credits."),
        (Exact(0x25), Deprecated, "Opening credit end", "Legacy end of opening credits."),
        (Exact(0x26), Deprecated, "Closing credit start", "Legacy start of closing credits."),
        (Exact(0x27), Deprecated, "Closing credit end", "Legacy end of closing credits."),
        (Range(0x28, 0x2F), Reserved, "Reserved", "Reserved for future segmentation types."),
        (Exact(SegmentationDescriptor::PROVIDER_ADVERTISEMENT_START as u64), Assigned, "Provider advertisement start", "Marks the start of a provider advertisement."),
        (Exact(0x31), Assigned, "Provider advertisement end", "Marks the end of a provider advertisement."),
        (Exact(SegmentationDescriptor::DISTRIBUTOR_ADVERTISEMENT_START as u64), Assigned, "Distributor advertisement start", "Marks the start of a distributor advertisement."),
        (Exact(0x33), Assigned, "Distributor advertisement end", "Marks the end of a distributor advertisement."),
        (Exact(SegmentationDescriptor::PROVIDER_PLACEMENT_OPPORTUNITY_START as u64), Assigned, "Provider placement opportunity start", "Marks the start of a provider placement opportunity."),
        (Exact(0x35), Assigned, "Provider placement opportunity end", "Marks the end of a provider placement opportunity."),
        (Exact(SegmentationDescriptor::DISTRIBUTOR_PLACEMENT_OPPORTUNITY_START as u64), Assigned, "Distributor placement opportunity start", "Marks the start of a distributor placement opportunity."),
        (Exact(0x37), Assigned, "Distributor placement opportunity end", "Marks the end of a distributor placement opportunity."),
        (Exact(SegmentationDescriptor::PROVIDER_OVERLAY_PLACEMENT_OPPORTUNITY_START as u64), Assigned, "Provider overlay placement opportunity start", "Marks the start of a provider overlay placement opportunity."),
        (Exact(0x39), Assigned, "Provider overlay placement opportunity end", "Marks the end of a provider overlay placement opportunity."),
        (Exact(SegmentationDescriptor::DISTRIBUTOR_OVERLAY_PLACEMENT_OPPORTUNITY_START as u64), Assigned, "Distributor overlay placement opportunity start", "Marks the start of a distributor overlay placement opportunity."),
        (Exact(0x3B), Assigned, "Distributor overlay placement opportunity end", "Marks the end of a distributor overlay placement opportunity."),
        (Exact(0x3C), Assigned, "Provider promo start", "Marks the start of a provider promo."),
        (Exact(0x3D), Assigned, "Provider promo end", "Marks the end of a provider promo."),
        (Exact(0x3E), Assigned, "Distributor promo start", "Marks the start of a distributor promo."),
        (Exact(0x3F), Assigned, "Distributor promo end", "Marks the end of a distributor promo."),
        (Exact(0x40), Assigned, "Unscheduled event start", "Marks the start of an unscheduled event."),
        (Exact(0x41), Assigned, "Unscheduled event end", "Marks the end of an unscheduled event."),
        (Exact(0x42), Assigned, "Alternate content opportunity start", "Marks the start of an alternate content opportunity."),
        (Exact(0x43), Assigned, "Alternate content opportunity end", "Marks the end of an alternate content opportunity."),
        (Exact(SegmentationDescriptor::PROVIDER_AD_BLOCK_START as u64), Assigned, "Provider ad block start", "Marks the start of a provider ad block."),
        (Exact(0x45), Assigned, "Provider ad block end", "Marks the end of a provider ad block."),
        (Exact(SegmentationDescriptor::DISTRIBUTOR_AD_BLOCK_START as u64), Assigned, "Distributor ad block start", "Marks the start of a distributor ad block."),
        (Exact(0x47), Assigned, "Distributor ad block end", "Marks the end of a distributor ad block."),
        (Range(0x48, 0x4F), Reserved, "Reserved", "Reserved for future segmentation types."),
        (Exact(0x50), Assigned, "Network start", "Marks the start of network content."),
        (Exact(0x51), Assigned, "Network end", "Marks the end of network content."),
        (Range(0x52, 0xFF), Reserved, "Reserved", "Reserved for future segmentation types."),
    ]
}

/// SCTE-35 `segmentation_descriptor()` (tag `0x02`, identifier `"CUEI"`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_segmentation_descriptor", spec = media_standards::SCTE_35_2023, syntax = "10.3.3", semantics = "10.3.3.1")]
#[wire_scope(
    cancel_byte,
    doc = "Segmentation cancellation, event ID compliance indication and reserved bits."
)]
#[wire_scope(
    flags_byte,
    doc = "Byte carrying segmentation flags and optional delivery restriction fields."
)]
#[wire_scope(duration_bits, doc = "40-bit segmentation_duration field.")]
#[wire_transient(
    segmentation_duration_flag,
    domain = Flag,
    doc = "Indicates whether the 40-bit segmentation_duration field is present."
)]
#[wire_transient(
    component_count,
    domain = Numeric,
    doc = "Number of component entries present when program_segmentation_flag is false."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Six reserved bits in cancel_byte or five reserved bits in flags_byte."
)]
#[wire_transient(
    upid_length,
    domain = Numeric,
    doc = "Byte length of the segmentation_upid field that follows."
)]
pub struct SegmentationDescriptor {
    /// Unique identifier for the segmentation event.
    #[wire(domain = Identifier, hex)]
    pub segmentation_event_id: u32,
    /// Indicates that a previously sent segmentation event with the same identifier is cancelled.
    #[wire(domain = Flag)]
    pub segmentation_event_cancel_indicator: bool,
    /// Zero asserts that segmentation_event_id meets the event ID constraints. One makes no assertion.
    /// This bit is present even when the event is cancelled.
    #[wire(domain = Flag, semantics = "10.3.3.1", constraint = "9.9.3")]
    pub segmentation_event_id_compliance_indicator: bool,
    /// Indicates that segmentation applies to the full program rather than individual components.
    #[wire(domain = Flag)]
    pub program_segmentation_flag: bool,
    /// Indicates that delivery restrictions are absent when true.
    #[wire(domain = Flag)]
    pub delivery_not_restricted_flag: bool,
    /// Optional flag indicating whether web delivery is allowed when delivery is restricted.
    #[wire(domain = Flag)]
    pub web_delivery_allowed_flag: Option<bool>,
    /// Optional flag indicating whether regional blackout does not apply when delivery is restricted.
    #[wire(domain = Flag)]
    pub no_regional_blackout_flag: Option<bool>,
    /// Zero asserts recording restrictions. One makes no assertion about recording.
    #[wire(domain = Flag)]
    pub archive_allowed_flag: Option<bool>,
    /// Optional 2-bit device restriction group code when delivery is restricted.
    #[wire(values = DeviceRestrictions)]
    pub device_restrictions: Option<u8>,
    /// Per-component segmentation entries present when program_segmentation_flag is false.
    #[wire(domain = Structure)]
    pub components: Vec<SegmentationComponent>,
    /// Optional 40-bit segmentation duration in 90 kHz clock ticks.
    #[wire(domain = Numeric, unit = "90kHz")]
    pub segmentation_duration: Option<u64>,
    /// Unique program identifier type code (segmentation_upid_type).
    #[wire(values = UpidType)]
    pub upid_type: u8,
    /// Program identifier bytes whose representation is selected by upid_type.
    #[wire(domain = Contextual)]
    pub upid: Bytes,
    /// Identifier classifying the segmentation event type (segmentation_type_id).
    #[wire(values = SegmentationType)]
    pub segmentation_type_id: u8,
    /// Segment number. Its use and whether zero is permitted depend on segmentation_type_id.
    #[wire(domain = Numeric)]
    pub segment_num: u8,
    /// Total expected number of segments for the event.
    #[wire(domain = Numeric)]
    pub segments_expected: u8,
    /// Optional sub-segment number present for eligible segmentation types.
    #[wire(domain = Numeric)]
    pub sub_segment_num: Option<u8>,
    /// Optional total expected sub-segments present for eligible segmentation types.
    #[wire(domain = Numeric)]
    pub sub_segments_expected: Option<u8>,
}

impl SegmentationDescriptor {
    const PROVIDER_ADVERTISEMENT_START: u8 = 0x30;
    const DISTRIBUTOR_ADVERTISEMENT_START: u8 = 0x32;
    const PROVIDER_PLACEMENT_OPPORTUNITY_START: u8 = 0x34;
    const DISTRIBUTOR_PLACEMENT_OPPORTUNITY_START: u8 = 0x36;
    const PROVIDER_OVERLAY_PLACEMENT_OPPORTUNITY_START: u8 = 0x38;
    const DISTRIBUTOR_OVERLAY_PLACEMENT_OPPORTUNITY_START: u8 = 0x3A;
    const PROVIDER_AD_BLOCK_START: u8 = 0x44;
    const DISTRIBUTOR_AD_BLOCK_START: u8 = 0x46;

    // The bitstream syntax in Table 20 gates the two sub-segment bytes.
    fn supports_sub_segments(segmentation_type_id: u8) -> bool {
        matches!(
            segmentation_type_id,
            Self::PROVIDER_ADVERTISEMENT_START
                | Self::DISTRIBUTOR_ADVERTISEMENT_START
                | Self::PROVIDER_PLACEMENT_OPPORTUNITY_START
                | Self::DISTRIBUTOR_PLACEMENT_OPPORTUNITY_START
                | Self::PROVIDER_OVERLAY_PLACEMENT_OPPORTUNITY_START
                | Self::DISTRIBUTOR_OVERLAY_PLACEMENT_OPPORTUNITY_START
                | Self::PROVIDER_AD_BLOCK_START
                | Self::DISTRIBUTOR_AD_BLOCK_START
        )
    }

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let cf = &SegmentationComponent::F;
        let segmentation_event_id = c.u32_be(f.segmentation_event_id)?;
        let (cancel, segmentation_event_id_compliance_indicator) = c
            .msb_fields::<1, _, _, Scte35Error, _>(f.cancel_byte, |b| {
                let cancel = b.bit(f.segmentation_event_cancel_indicator)?;
                let compliance = b.bit(f.segmentation_event_id_compliance_indicator)?;
                let _ = b.u8_bits(f.reserved, 6)?;
                Ok((cancel, compliance))
            })?;
        if cancel {
            return Ok(Self {
                segmentation_event_id,
                segmentation_event_cancel_indicator: true,
                segmentation_event_id_compliance_indicator,
                program_segmentation_flag: false,
                delivery_not_restricted_flag: false,
                web_delivery_allowed_flag: None,
                no_regional_blackout_flag: None,
                archive_allowed_flag: None,
                device_restrictions: None,
                components: Vec::new(),
                segmentation_duration: None,
                upid_type: 0,
                upid: Bytes::new(),
                segmentation_type_id: 0,
                segment_num: 0,
                segments_expected: 0,
                sub_segment_num: None,
                sub_segments_expected: None,
            });
        }
        let (
            program_segmentation_flag,
            has_dur,
            delivery_not_restricted_flag,
            web_delivery_allowed_flag,
            no_regional_blackout_flag,
            archive_allowed_flag,
            device_restrictions,
        ) = c.msb_fields::<1, _, _, Scte35Error, _>(f.flags_byte, |b| {
            let p = b.bit(f.program_segmentation_flag)?;
            let d = b.bit(f.segmentation_duration_flag)?;
            let n = b.bit(f.delivery_not_restricted_flag)?;
            if n {
                let _ = b.u8_bits(f.reserved, 5)?;
                Ok((p, d, n, None, None, None, None))
            } else {
                let web = b.bit(f.web_delivery_allowed_flag)?;
                let no_blk = b.bit(f.no_regional_blackout_flag)?;
                let archive = b.bit(f.archive_allowed_flag)?;
                let dev = b.u8_bits(f.device_restrictions, 2)?;
                Ok((p, d, n, Some(web), Some(no_blk), Some(archive), Some(dev)))
            }
        })?;
        let mut components = Vec::new();
        if !program_segmentation_flag {
            let count = usize::from(c.u8(f.component_count)?);
            let need = count.saturating_mul(6);
            if c.remaining() < need {
                return Err(Scte35Error::LengthMismatch {
                    declared: need,
                    available: c.remaining(),
                });
            }
            components.reserve(count);
            for idx in 0..count {
                let comp = c.scope_indexed(f.components, idx as u32, |sc| {
                    let component_tag = sc.u8(cf.component_tag)?;
                    let pts_offset =
                        sc.msb_fields::<5, _, _, Scte35Error, _>(cf.pts_offset_bits, |b| {
                            let _ = b.u8_bits(cf.reserved, 7)?;
                            Ok(b.bits(cf.pts_offset, 33)?)
                        })?;
                    Ok::<_, Scte35Error>(SegmentationComponent {
                        component_tag,
                        pts_offset,
                    })
                })?;
                components.push(comp);
            }
        }
        let segmentation_duration = if has_dur {
            Some(
                c.msb_fields::<5, _, _, Scte35Error, _>(f.duration_bits, |b| {
                    Ok(b.bits(f.segmentation_duration, 40)?)
                })?,
            )
        } else {
            None
        };
        let upid_type = c.u8(f.upid_type)?;
        let upid_len = usize::from(c.u8(f.upid_length)?);
        let upid = c.bytes(f.upid, upid_len)?;
        let segmentation_type_id = c.u8(f.segmentation_type_id)?;
        let segment_num = c.u8(f.segment_num)?;
        let segments_expected = c.u8(f.segments_expected)?;
        let (sub_segment_num, sub_segments_expected) =
            if Self::supports_sub_segments(segmentation_type_id) && c.remaining() >= 2 {
                (
                    Some(c.u8(f.sub_segment_num)?),
                    Some(c.u8(f.sub_segments_expected)?),
                )
            } else {
                (None, None)
            };
        Ok(Self {
            segmentation_event_id,
            segmentation_event_cancel_indicator: false,
            segmentation_event_id_compliance_indicator,
            program_segmentation_flag,
            delivery_not_restricted_flag,
            web_delivery_allowed_flag,
            no_regional_blackout_flag,
            archive_allowed_flag,
            device_restrictions,
            components,
            segmentation_duration,
            upid_type,
            upid,
            segmentation_type_id,
            segment_num,
            segments_expected,
            sub_segment_num,
            sub_segments_expected,
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        w.write_u32_be(self.segmentation_event_id);
        w.write_u8(
            (u8::from(self.segmentation_event_cancel_indicator) << 7)
                | (u8::from(self.segmentation_event_id_compliance_indicator) << 6)
                | 0x3F,
        );
        if self.segmentation_event_cancel_indicator {
            return Ok(());
        }
        if self.program_segmentation_flag && !self.components.is_empty() {
            return Err(Scte35Error::InvalidField {
                field: "components",
                reason: "components must be empty when program_segmentation_flag is true",
            });
        }
        let has_dur = self.segmentation_duration.is_some();
        let mut flags = (u8::from(self.program_segmentation_flag) << 7)
            | (u8::from(has_dur) << 6)
            | (u8::from(self.delivery_not_restricted_flag) << 5);
        if self.delivery_not_restricted_flag {
            flags |= 0x1F;
        } else {
            let web = self
                .web_delivery_allowed_flag
                .ok_or(Scte35Error::InvalidField {
                    field: "web_delivery_allowed_flag",
                    reason: "required when delivery_not_restricted_flag is false",
                })?;
            let no_blk = self
                .no_regional_blackout_flag
                .ok_or(Scte35Error::InvalidField {
                    field: "no_regional_blackout_flag",
                    reason: "required when delivery_not_restricted_flag is false",
                })?;
            let archive = self.archive_allowed_flag.ok_or(Scte35Error::InvalidField {
                field: "archive_allowed_flag",
                reason: "required when delivery_not_restricted_flag is false",
            })?;
            let dev = self.device_restrictions.ok_or(Scte35Error::InvalidField {
                field: "device_restrictions",
                reason: "required when delivery_not_restricted_flag is false",
            })?;
            if dev > 0x03 {
                return Err(Scte35Error::InvalidField {
                    field: "device_restrictions",
                    reason: "exceeds 2 bits",
                });
            }
            flags |=
                (u8::from(web) << 4) | (u8::from(no_blk) << 3) | (u8::from(archive) << 2) | dev;
        }
        w.write_u8(flags);
        if !self.program_segmentation_flag {
            let count =
                u8::try_from(self.components.len()).map_err(|_| Scte35Error::InvalidField {
                    field: "component_count",
                    reason: "exceeds 255 components",
                })?;
            w.write_u8(count);
            for comp in &self.components {
                if comp.pts_offset >= (1u64 << 33) {
                    return Err(Scte35Error::InvalidField {
                        field: "pts_offset",
                        reason: "exceeds 33 bits",
                    });
                }
                w.write_u8(comp.component_tag);
                w.write_u8(0xFE | (((comp.pts_offset >> 32) as u8) & 0x01));
                w.write_u32_be(comp.pts_offset as u32);
            }
        }
        if let Some(dur) = self.segmentation_duration {
            if dur >= (1u64 << 40) {
                return Err(Scte35Error::InvalidField {
                    field: "segmentation_duration",
                    reason: "exceeds 40 bits",
                });
            }
            w.write_u8(((dur >> 32) & 0xFF) as u8);
            w.write_u32_be(dur as u32);
        }
        let upid_len = u8::try_from(self.upid.len()).map_err(|_| Scte35Error::InvalidField {
            field: "upid_length",
            reason: "exceeds 255 bytes",
        })?;
        w.write_u8(self.upid_type);
        w.write_u8(upid_len);
        w.write_slice(&self.upid);
        w.write_u8(self.segmentation_type_id);
        w.write_u8(self.segment_num);
        w.write_u8(self.segments_expected);
        match (self.sub_segment_num, self.sub_segments_expected) {
            (Some(ssn), Some(sse)) => {
                if !Self::supports_sub_segments(self.segmentation_type_id) {
                    return Err(Scte35Error::InvalidField {
                        field: "sub_segment_num",
                        reason: "not permitted for this segmentation_type_id",
                    });
                }
                w.write_u8(ssn);
                w.write_u8(sse);
            }
            (None, None) => {}
            _ => {
                return Err(Scte35Error::InvalidField {
                    field: "sub_segment_num",
                    reason: "sub_segment_num and sub_segments_expected must both be set or unset",
                });
            }
        }
        Ok(())
    }
}

wire_codec::value_table! {
    DescriptorOwner, "scte35.descriptor_identifier", media_standards::SCTE_35_2023, "10.2.1",
    [
        (Exact(CUEI_IDENTIFIER as u64), Assigned, "CUEI", "SMPTE registration identifying the SCTE 35 descriptor tag space."),
    ]
}

wire_codec::value_table! {
    CueDescriptorTag, "scte35.cuei_descriptor_tag", media_standards::SCTE_35_2023, "Table 16",
    [
        (Exact(0x00), Assigned, "avail_descriptor", "Identifies an avail from the provider."),
        (Exact(0x01), Assigned, "DTMF_descriptor", "Signals an ordered sequence of DTMF tones."),
        (Exact(SpliceDescriptor::SEGMENTATION_TAG as u64), Assigned, "segmentation_descriptor", "Signals a segmentation event and its program identifier."),
        (Exact(0x03), Assigned, "time_descriptor", "Conveys a time reference for the splice."),
        (Exact(0x04), Assigned, "audio_descriptor", "Describes audio components of a program."),
        (Range(0x05, 0xEF), Reserved, "Reserved", "Reserved for future SCTE splice descriptors."),
        (Range(0xF0, 0xFF), Reserved, "DVB", "Reserved for DVB splice descriptors."),
    ]
}

/// SCTE-35 `splice_descriptor()`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_descriptor", spec = media_standards::SCTE_35_2023, syntax = "10.2", semantics = "10.2.1", variant_scopes)]
#[wire_transient(
    descriptor_tag,
    domain = Contextual,
    table = "Table 16",
    doc = "The following identifier selects the tag space. Table 16 applies only to CUEI."
)]
#[wire_transient(
    descriptor_length,
    domain = Numeric,
    doc = "Byte length of the descriptor payload including the 4-byte identifier."
)]
#[wire_transient(identifier, values = DescriptorOwner, doc = "32-bit registered descriptor format identifier.")]
#[wire_transient(
    descriptor_data,
    domain = Contextual,
    doc = "The outer body contains the identifier and fields selected by that owner and tag. A nested occurrence holds uninterpreted bytes for an unrecognized descriptor."
)]
pub enum SpliceDescriptor {
    /// Segmentation descriptor (`tag = 0x02`, identifier `"CUEI"`).
    Segmentation(SegmentationDescriptor),
    /// Unrecognized splice descriptor preserved with its tag, identifier, and raw body bytes.
    Unknown {
        tag: u8,
        #[wire(hex)]
        identifier: u32,
        data: Bytes,
    },
}

impl SpliceDescriptor {
    const SEGMENTATION_TAG: u8 = 0x02;

    /// Select the descriptor tag assignments for a registered owner.
    /// Unrecognized registrations do not inherit the SCTE tag space.
    pub const fn tag_table(identifier: u32) -> Option<&'static ValueTable> {
        match identifier {
            CUEI_IDENTIFIER => Some(CueDescriptorTag::TABLE),
            _ => None,
        }
    }

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let tag = c.u8(f.descriptor_tag)?;
        let len = usize::from(c.u8(f.descriptor_length)?);
        if len < 4 {
            return Err(Scte35Error::InvalidField {
                field: "descriptor_length",
                reason: "descriptor_length must be >= 4",
            });
        }
        c.sub_bytes(f.descriptor_data, len, |sub| {
            let ident = sub.u32_be(f.identifier)?;
            if tag == Self::SEGMENTATION_TAG && ident == CUEI_IDENTIFIER {
                let seg = sub.scope(f.segmentation, SegmentationDescriptor::decode_wire)?;
                if sub.has_remaining() {
                    return Err(Scte35Error::InvalidField {
                        field: "descriptor_length",
                        reason: "unexpected trailing bytes in segmentation_descriptor",
                    });
                }
                Ok(Self::Segmentation(seg))
            } else {
                let data = sub.remaining_bytes(f.descriptor_data);
                Ok(Self::Unknown {
                    tag,
                    identifier: ident,
                    data,
                })
            }
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        let mut body = BytesMut::new();
        let (tag, ident) = match self {
            Self::Segmentation(seg) => {
                let mut bw = ByteWriter::new(&mut body);
                seg.encode_to(&mut bw)?;
                (Self::SEGMENTATION_TAG, CUEI_IDENTIFIER)
            }
            Self::Unknown {
                tag,
                identifier,
                data,
            } => {
                body.extend_from_slice(data);
                (*tag, *identifier)
            }
        };
        let total = 4usize
            .checked_add(body.len())
            .and_then(|v| u8::try_from(v).ok())
            .ok_or(Scte35Error::InvalidField {
                field: "descriptor_length",
                reason: "descriptor exceeds 255 bytes",
            })?;
        w.write_u8(tag);
        w.write_u8(total);
        w.write_u32_be(ident);
        w.write_slice(&body);
        Ok(())
    }
}

wire_codec::value_table! {
    SapType, "scte35.sap_type", media_standards::SCTE_35_2023, "Table 6",
    [
        (Exact(0), Assigned, "SAP type 1", "Closed GOP without leading pictures."),
        (Exact(1), Assigned, "SAP type 2", "Closed GOP with leading pictures."),
        (Exact(2), Assigned, "SAP type 3", "Open GOP."),
        (Exact(SAP_UNSPECIFIED as u64), Unspecified, "Unspecified", "No stream access point type is signalled."),
    ]
}

wire_codec::value_table! {
    EncryptionAlgorithm, "scte35.encryption_algorithm", media_standards::SCTE_35_2023, "Table 29",
    [
        (Exact(NO_ENCRYPTION as u64), Assigned, "No encryption", "The algorithm code denotes clear data."),
        (Exact(1), Assigned, "DES ECB", "DES in electronic codebook mode."),
        (Exact(2), Assigned, "DES CBC", "DES in cipher block chaining mode."),
        (Exact(3), Assigned, "Triple DES EDE3 ECB", "Triple DES with three keys in electronic codebook mode."),
        (Range(4, 31), Reserved, "Reserved", "Reserved for future encryption algorithms."),
        (Range(32, 63), Private, "User private", "The system defines its own encryption algorithm."),
    ]
}

/// Complete ANSI/SCTE 35 `splice_info_section()`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_info_section", spec = media_standards::SCTE_35_2023, syntax = "9.6", semantics = "9.6.1")]
#[wire_scope(
    section_header,
    doc = "Two-byte section header carrying syntax flags, SAP type, and section_length."
)]
#[wire_scope(
    pts_header,
    doc = "Five-byte encryption header and 33-bit pts_adjustment field."
)]
#[wire_scope(
    tier_and_cmd_len,
    doc = "Three-byte field packing 12-bit tier and 12-bit splice_command_length."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Trailing reserved or padding bytes within a bounded splice command."
)]
#[wire_transient(
    section_length,
    domain = Numeric,
    doc = "12-bit byte count of the section following section_length, including CRC_32."
)]
#[wire_transient(
    splice_command_length,
    domain = Numeric,
    doc = "12-bit byte length of the splice command payload, or 0x0FFF when unbounded."
)]
#[wire_transient(
    descriptor_loop_length,
    domain = Numeric,
    doc = "16-bit byte length of the trailing splice descriptor loop."
)]
#[wire_transient(
    crc_32,
    domain = Bytes,
    hex,
    doc = "32-bit MPEG-2 CRC-32 checksum over the complete section before CRC_32."
)]
pub struct SpliceInfoSection {
    /// Section table identifier, fixed at `0xFC` for splice_info_section.
    #[wire(domain = Fixed, hex)]
    pub table_id: u8,
    /// MPEG-2 section_syntax_indicator bit (false for SCTE-35 private sections).
    #[wire(domain = Fixed)]
    pub section_syntax_indicator: bool,
    /// Private indicator, fixed to zero.
    #[wire(domain = Fixed)]
    pub private_indicator: bool,
    /// Two-bit Stream Access Point type indicator.
    #[wire(values = SapType)]
    pub sap_type: u8,
    /// SCTE-35 protocol version number (0 for current sections).
    #[wire(domain = Fixed)]
    pub protocol_version: u8,
    /// Indicates whether the command payload and descriptors are encrypted.
    #[wire(domain = Flag)]
    pub encrypted_packet: bool,
    /// Encryption algorithm code. Undefined when encrypted_packet is clear.
    #[wire(contextual_values = EncryptionAlgorithm)]
    pub encryption_algorithm: u8,
    /// 33-bit 90 kHz PTS offset added to splice times in this section.
    #[wire(domain = Numeric, unit = "90kHz")]
    pub pts_adjustment: u64,
    /// Control word index. Undefined when encrypted_packet is clear.
    #[wire(domain = Numeric)]
    pub cw_index: u8,
    /// Provider-assigned authorization tier. Receivers ignore the legacy value 0xFFF.
    #[wire(domain = Identifier, hex)]
    pub tier: u16,
    /// Eight-bit discriminator identifying the splice command structure.
    #[wire(values = CommandType, hex)]
    pub splice_command_type: u8,
    /// Decoded splice command payload selected by splice_command_type.
    #[wire(domain = Structure)]
    pub command: SpliceCommand,
    /// Zero or more splice descriptors attached to this section.
    #[wire(domain = Structure)]
    pub descriptors: Vec<SpliceDescriptor>,
}

impl SpliceInfoSection {
    /// Construct a standard clear `SpliceInfoSection` (`table_id = 0xFC`, `tier = 0xFFF`).
    pub fn new(pts_adjustment: u64, command: SpliceCommand) -> Self {
        Self {
            table_id: SCTE35_TABLE_ID,
            section_syntax_indicator: false,
            private_indicator: false,
            sap_type: SAP_UNSPECIFIED,
            protocol_version: 0,
            encrypted_packet: false,
            encryption_algorithm: NO_ENCRYPTION,
            pts_adjustment,
            cw_index: 0,
            tier: LEGACY_TIER,
            splice_command_type: command.command_type(),
            command,
            descriptors: Vec::new(),
        }
    }

    pub fn with_descriptors(mut self, descriptors: Vec<SpliceDescriptor>) -> Self {
        self.descriptors = descriptors;
        self
    }

    pub fn encode_to_bytes(&self) -> Scte35Result<Bytes> {
        let mut buf = BytesMut::new();
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }

    pub fn encode_hex_0x(&self) -> Scte35Result<String> {
        Ok(encode_hex_0x(&self.encode_to_bytes()?))
    }

    pub fn decode_hex_0x(raw: &str) -> Scte35Result<Self> {
        let bytes = decode_hex_0x(raw)?;
        Self::decode_exact(bytes)
    }

    /// Return `Some(true)` for `SpliceInsert` OUT, `Some(false)` for IN, `None` otherwise.
    pub fn splice_out_of_network(&self) -> Option<bool> {
        match &self.command {
            SpliceCommand::SpliceInsert(ins) if !ins.splice_event_cancel_indicator() => {
                Some(ins.out_of_network_indicator)
            }
            _ => None,
        }
    }

    /// Return `BreakDuration` in seconds when carried on a `SpliceInsert`.
    pub fn break_duration_secs(&self) -> Option<f64> {
        match &self.command {
            SpliceCommand::SpliceInsert(ins) => {
                ins.break_duration.map(|bd| (bd.duration as f64) / 90_000.0)
            }
            _ => None,
        }
    }
}

impl WireInspect for SpliceInfoSection {
    type Error = Scte35Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let mut hdr = [0u8; 3];
        let hdr_peeked = c.peek_up_to(&mut hdr);
        if hdr_peeked < 3 {
            return Err(Scte35Error::LengthMismatch {
                declared: 3,
                available: hdr_peeked,
            });
        }
        let table_id = c.try_map_u8(f.table_id, |id| {
            if id == SCTE35_TABLE_ID {
                Ok(id)
            } else {
                Err(Scte35Error::InvalidTableId(id))
            }
        })?;
        let peeked_section_len = usize::from(u16::from_be_bytes([hdr[1], hdr[2]]) & 0x0FFF);
        if c.remaining() < 2 + peeked_section_len {
            return Err(Scte35Error::LengthMismatch {
                declared: peeked_section_len + 3,
                available: c.remaining() + 1,
            });
        }
        let (section_syntax_indicator, private_indicator, sap_type, section_length) =
            c.msb_fields::<2, _, _, Scte35Error, _>(f.section_header, |b| {
                let ssi = b.bit(f.section_syntax_indicator)?;
                let pi = b.bit(f.private_indicator)?;
                let sap = b.u8_bits(f.sap_type, 2)?;
                let len = b.u16_bits(f.section_length, 12)? as usize;
                Ok((ssi, pi, sap, len))
            })?;
        if section_length < 15 || c.remaining() < section_length {
            return Err(Scte35Error::LengthMismatch {
                declared: section_length,
                available: c.remaining(),
            });
        }

        let body_and_crc_len = section_length;
        let crc_body_len = body_and_crc_len - 4;
        let mut body_buf = vec![0u8; crc_body_len];
        let body_peeked = c.peek_up_to(&mut body_buf);
        let expected_crc = if body_peeked == crc_body_len {
            crc32_mpeg2_chunks(&[&hdr, &body_buf])
        } else {
            return Err(Scte35Error::LengthMismatch {
                declared: section_length,
                available: body_peeked + 4,
            });
        };

        let protocol_version = c.u8(f.protocol_version)?;
        let (encrypted_packet, encryption_algorithm, pts_adjustment) = c
            .msb_fields::<5, _, _, Scte35Error, _>(f.pts_header, |b| {
                let enc = b.bit(f.encrypted_packet)?;
                let alg = b.u8_bits(f.encryption_algorithm.when(enc), 6)?;
                let adj = b.bits(f.pts_adjustment, 33)?;
                Ok((enc, alg, adj))
            })?;
        if encrypted_packet {
            return Err(Scte35Error::EncryptedPacket);
        }
        let cw_index = c.u8(f.cw_index)?;
        let (tier, splice_command_length) =
            c.msb_fields::<3, _, _, Scte35Error, _>(f.tier_and_cmd_len, |b| {
                let tier = b.u16_bits(f.tier, 12)?;
                let cmd_len = b.u16_bits(f.splice_command_length, 12)?;
                Ok((tier, cmd_len))
            })?;
        let splice_command_type = c.u8(f.splice_command_type)?;

        // Bytes left inside `section_length` after the 11-byte fixed section body header
        // (`protocol_version` 1 + `pts_header` 5 + `cw_index` 1 + `tier_and_cmd_len` 3 + `cmd_type` 1).
        let after_cmd_type = body_and_crc_len - 11;
        // Minimum trailing bytes: 2 (`descriptor_loop_length`) + 4 (`CRC_32`).
        if after_cmd_type < 6 {
            return Err(Scte35Error::LengthMismatch {
                declared: section_length,
                available: after_cmd_type,
            });
        }
        let max_cmd_len = after_cmd_type - 6;
        let (command, actual_cmd_len) = if splice_command_length == 0x0FFF {
            if !matches!(
                splice_command_type,
                SpliceCommand::NULL
                    | SpliceCommand::INSERT
                    | SpliceCommand::TIME_SIGNAL
                    | SpliceCommand::BANDWIDTH_RESERVATION
            ) {
                return Err(Scte35Error::InvalidField {
                    field: "splice_command_length",
                    reason: "unbounded 0x0FFF length is unsupported for this command type",
                });
            }
            let before = c.remaining();
            let cmd = c.scope(f.command, |sc| {
                SpliceCommand::decode_with_type(sc, splice_command_type)
            })?;
            let consumed = before.saturating_sub(c.remaining());
            if consumed > max_cmd_len {
                return Err(Scte35Error::LengthMismatch {
                    declared: consumed,
                    available: max_cmd_len,
                });
            }
            (cmd, consumed)
        } else {
            let cmd_len = usize::from(splice_command_length);
            if cmd_len > max_cmd_len {
                return Err(Scte35Error::LengthMismatch {
                    declared: cmd_len,
                    available: max_cmd_len,
                });
            }
            let cmd = c.sub_bytes(f.command, cmd_len, |sub| {
                let cmd = SpliceCommand::decode_with_type(sub, splice_command_type)?;
                if sub.has_remaining() {
                    let rem = sub.remaining();
                    let _ = sub.bytes(f.reserved, rem)?;
                }
                Ok::<_, Scte35Error>(cmd)
            })?;
            (cmd, cmd_len)
        };

        let desc_loop_len = usize::from(c.u16_be(f.descriptor_loop_length)?);
        let remaining_after_desc_len = body_and_crc_len - 11 - actual_cmd_len - 2;
        if desc_loop_len + 4 != remaining_after_desc_len {
            return Err(Scte35Error::LengthMismatch {
                declared: desc_loop_len + 4,
                available: remaining_after_desc_len,
            });
        }

        let descriptors = c.sub_bytes(f.descriptors, desc_loop_len, |sub| {
            let mut out = Vec::new();
            let mut idx = 0u32;
            while sub.has_remaining() {
                if out.len() >= MAX_SCTE35_DESCRIPTORS {
                    return Err(Scte35Error::BudgetExceeded {
                        limit: MAX_SCTE35_DESCRIPTORS,
                    });
                }
                let d = sub.scope_indexed(f.descriptors, idx, SpliceDescriptor::decode_wire)?;
                out.push(d);
                idx += 1;
            }
            Ok(out)
        })?;

        let _crc = c.try_map_u32_be(f.crc_32, |actual| {
            if actual == expected_crc {
                Ok(actual)
            } else {
                Err(Scte35Error::CrcMismatch {
                    expected: expected_crc,
                    actual,
                })
            }
        })?;

        Ok(Self {
            table_id,
            section_syntax_indicator,
            private_indicator,
            sap_type,
            protocol_version,
            encrypted_packet,
            encryption_algorithm,
            pts_adjustment,
            cw_index,
            tier,
            splice_command_type,
            command,
            descriptors,
        })
    }
}

impl WireDecode for SpliceInfoSection {
    type Error = Scte35Error;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Scte35Result<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SpliceInfoSection {
    type Error = Scte35Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Scte35Result<()> {
        if self.table_id != SCTE35_TABLE_ID {
            return Err(Scte35Error::InvalidTableId(self.table_id));
        }
        if self.pts_adjustment >= (1u64 << 33) {
            return Err(Scte35Error::InvalidField {
                field: "pts_adjustment",
                reason: "exceeds 33 bits",
            });
        }
        if self.tier > LEGACY_TIER {
            return Err(Scte35Error::InvalidField {
                field: "tier",
                reason: "exceeds 12 bits",
            });
        }
        let cmd_bytes = self.command.encode_to_bytes()?;
        let cmd_len = u16::try_from(cmd_bytes.len())
            .ok()
            .filter(|&n| n < 0x0FFF)
            .ok_or(Scte35Error::InvalidField {
                field: "splice_command_length",
                reason: "exceeds 12-bit maximum",
            })?;
        let mut desc_buf = BytesMut::new();
        {
            let mut dw = ByteWriter::new(&mut desc_buf);
            for d in &self.descriptors {
                d.encode_to(&mut dw)?;
            }
        }
        let desc_len = u16::try_from(desc_buf.len()).map_err(|_| Scte35Error::InvalidField {
            field: "descriptor_loop_length",
            reason: "exceeds u16",
        })?;
        let section_length = 11usize
            .checked_add(cmd_bytes.len())
            .and_then(|v| v.checked_add(2))
            .and_then(|v| v.checked_add(desc_buf.len()))
            .and_then(|v| v.checked_add(4))
            .filter(|&v| v <= 0x0FFF)
            .ok_or(Scte35Error::InvalidField {
                field: "section_length",
                reason: "exceeds 12-bit maximum",
            })?;

        let mut sec = BytesMut::with_capacity(3 + section_length);
        {
            let mut w = ByteWriter::new(&mut sec);
            w.write_u8(self.table_id);
            let hdr = (u16::from(self.section_syntax_indicator) << 15)
                | (u16::from(self.private_indicator) << 14)
                | (u16::from(self.sap_type & 0x03) << 12)
                | (section_length as u16);
            w.write_u16_be(hdr);
            w.write_u8(self.protocol_version);
            let pts_b0 = (u8::from(self.encrypted_packet) << 7)
                | ((self.encryption_algorithm & 0x3F) << 1)
                | (((self.pts_adjustment >> 32) as u8) & 0x01);
            w.write_u8(pts_b0);
            w.write_u32_be(self.pts_adjustment as u32);
            w.write_u8(self.cw_index);
            let tier_cmd = (u32::from(self.tier) << 12) | u32::from(cmd_len);
            w.write_u24_be(tier_cmd)?;
            w.write_u8(self.command.command_type());
            w.write_slice(&cmd_bytes);
            w.write_u16_be(desc_len);
            w.write_slice(&desc_buf);
        }
        let crc = crc32_mpeg2(&sec);
        sec.extend_from_slice(&crc.to_be_bytes());
        writer.write_slice(&sec);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, ValueDomain, ValueStatus};

    use super::*;

    #[test]
    fn code_tables_cover_their_wire_widths_and_keep_reserved_gaps() {
        use ValueStatus::*;
        for (table, limit) in [
            (SapType::TABLE, 4),
            (DeviceRestrictions::TABLE, 4),
            (EncryptionAlgorithm::TABLE, 64),
            (CommandType::TABLE, 256),
            (UpidType::TABLE, 256),
            (SegmentationType::TABLE, 256),
            (SpliceDescriptor::tag_table(0x4355_4549).unwrap(), 256),
        ] {
            for raw in 0..limit {
                assert!(
                    table.lookup(raw).is_some(),
                    "{} missing {raw:#x}",
                    table.name
                );
            }
            assert!(table.lookup(limit).is_none());
        }
        for (table, code, status) in [
            (SapType::TABLE, 3, Unspecified),
            (EncryptionAlgorithm::TABLE, 31, Reserved),
            (EncryptionAlgorithm::TABLE, 32, Private),
            (CommandType::TABLE, 0xfe, Reserved),
            (CommandType::TABLE, 0xff, Assigned),
            (UpidType::TABLE, 5, Deprecated),
            (UpidType::TABLE, 6, Assigned),
            (UpidType::TABLE, 0x11, Assigned),
            (UpidType::TABLE, 0x12, Reserved),
            (SegmentationType::TABLE, 2, Private),
            (SegmentationType::TABLE, 0x27, Deprecated),
            (SegmentationType::TABLE, 0x28, Reserved),
            (SegmentationType::TABLE, 0x51, Assigned),
            (SegmentationType::TABLE, 0x52, Reserved),
        ] {
            assert_eq!(table.lookup(code).unwrap().status, status);
        }
    }

    #[test]
    fn a_clear_section_preserves_the_algorithm_bits_without_assigning_an_algorithm() {
        use wire_codec::SyntaxValue;

        // splice_null, encrypted_packet = 0, algorithm bits = 2, valid MPEG-2 CRC.
        let raw = decode_hex_0x("0xfc301100040000000000fff000000000659433e7").unwrap();
        let section = SpliceInfoSection::decode_exact(raw.clone()).unwrap();
        let report = SpliceInfoSection::inspect_bytes(raw.clone());
        assert_eq!(report.parsed.unwrap(), section);
        assert!(!section.encrypted_packet);
        assert_eq!(section.encryption_algorithm, 2);
        assert_eq!(section.encode_to_bytes().unwrap(), raw);
        let algorithm = report
            .tree
            .find_by_path("pts_header.encryption_algorithm")
            .unwrap();
        assert_eq!(algorithm.value, SyntaxValue::UInt(2));
        assert_eq!(
            algorithm.desc.key,
            "scte35-formats/scte35_splice_info_section@1.encryption_algorithm"
        );
        assert_eq!(algorithm.span.start.to_wire_bits(), 33);
        assert_eq!(algorithm.span.wire_bits(), 6);
        assert_eq!(
            report.tree.node_at_bit(algorithm.span.start),
            BitHit::Node(algorithm.id)
        );
        assert!(algorithm.value_info().is_none());
        assert_eq!(
            algorithm.desc.semantics.domain,
            Some(ValueDomain::Contextual)
        );
    }

    #[test]
    fn command_codes_survive_unimplemented_payloads_and_rejected_sections() {
        // A splice_schedule with zero events remains opaque in this parser.
        let section = SpliceInfoSection::new(
            0,
            SpliceCommand::Unknown {
                command_type: 0x04,
                bytes: Bytes::from_static(&[0]),
            },
        )
        .with_descriptors(vec![SpliceDescriptor::Unknown {
            tag: 2,
            identifier: 0x4142_4344,
            data: Bytes::from_static(&[0xab]),
        }]);
        let raw = section.encode_to_bytes().unwrap();
        let report = SpliceInfoSection::inspect_bytes(raw.clone());
        assert_eq!(report.parsed.unwrap(), section);
        assert_eq!(
            report
                .tree
                .find_by_path("splice_command_type")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "splice_schedule"
        );
        assert_eq!(
            report
                .tree
                .find_by_path("section_header.sap_type")
                .unwrap()
                .value_info()
                .unwrap()
                .status,
            ValueStatus::Unspecified
        );
        assert!(
            report
                .tree
                .find_by_path("unknown_payload")
                .unwrap()
                .is_opaque()
        );
        let body = report
            .tree
            .find_by_path("descriptor_data.descriptor_data")
            .unwrap();
        assert_eq!(body.desc.semantics.domain, Some(ValueDomain::Contextual));
        assert_eq!(&raw[body.span.byte_range()], &[0xab]);
        let tag = report.tree.find_by_path("descriptor_tag").unwrap();
        assert_eq!(tag.desc.semantics.domain, Some(ValueDomain::Contextual));
        assert!(tag.value_info().is_none());
        assert!(
            report
                .tree
                .find_by_path("identifier")
                .unwrap()
                .value_info()
                .is_none()
        );
        assert!(SpliceDescriptor::tag_table(0x4142_4344).is_none());
        assert_eq!(
            SpliceDescriptor::tag_table(0x4355_4549)
                .unwrap()
                .lookup(2)
                .unwrap()
                .label,
            "segmentation_descriptor"
        );

        let mut encrypted = raw.to_vec();
        encrypted[4] = 0x84; // encrypted_packet = 1, encryption_algorithm = 2.
        assert!(matches!(
            SpliceInfoSection::decode_exact(&encrypted[..]),
            Err(Scte35Error::EncryptedPacket)
        ));
        let report = SpliceInfoSection::inspect_slice(&encrypted);
        assert!(matches!(report.parsed, Err(Scte35Error::EncryptedPacket)));
        let algorithm = report
            .tree
            .find_by_path("pts_header.encryption_algorithm")
            .unwrap();
        assert_eq!(algorithm.value_info().unwrap().label, "DES CBC");
        assert_eq!(
            algorithm.desc.key,
            SpliceInfoSection::F.encryption_algorithm.descriptor().key
        );
        assert!(report.tree.find_by_path("splice_command_type").is_none());
    }

    #[test]
    fn event_id_compliance_bits_keep_their_wire_positions_and_values() {
        use wire_codec::{FieldRole, SyntaxValue};

        // Independently packed sections with tier 0xABC, splice_insert and a
        // CUEI segmentation_descriptor. The final four bytes are MPEG-2 CRCs.
        for (insert_bit, segment_bit, hex) in [
            (
                Some(false),
                true,
                "0xfc302c00000000000000abc00a05123456787fd7000101020011020f43554549abcdef127fbf00001001017a463ebd",
            ),
            (
                Some(true),
                false,
                "0xfc302c00000000000000abc00a05123456787fdf000101020011020f43554549abcdef123fbf0000100101523011aa",
            ),
            (
                None,
                false,
                "0xfc302100000000000000abc0050512345678ff000b020943554549abcdef12bfc8dd2797",
            ),
            (
                None,
                true,
                "0xfc302100000000000000abc0050512345678ff000b020943554549abcdef12fffc5b57e0",
            ),
        ] {
            let raw = decode_hex_0x(hex).unwrap();
            let section = SpliceInfoSection::decode_exact(raw.clone()).unwrap();
            let report = SpliceInfoSection::inspect_bytes(raw.clone());
            assert_eq!(report.parsed.unwrap(), section);
            assert_eq!(section.tier, 0xabc);
            let SpliceCommand::SpliceInsert(insert) = &section.command else {
                panic!()
            };
            let [SpliceDescriptor::Segmentation(segment)] = section.descriptors.as_slice() else {
                panic!()
            };
            let cancelled = insert_bit.is_none();
            assert_eq!(insert.splice_event_cancel_indicator(), cancelled);
            assert_eq!(insert.event_id_compliance_flag, insert_bit);
            assert_eq!(segment.segmentation_event_cancel_indicator, cancelled);
            assert_eq!(
                segment.segmentation_event_id_compliance_indicator,
                segment_bit
            );
            assert_eq!(section.splice_out_of_network(), insert_bit.map(|_| true));
            let check = |path: &str, start, width, value| {
                let node = report
                    .tree
                    .find_by_path(path)
                    .unwrap_or_else(|| panic!("missing {path}"));
                assert_eq!(node.value, value, "{path}");
                assert_eq!(node.span.start.to_wire_bits(), start, "{path}");
                assert_eq!(node.span.wire_bits(), width, "{path}");
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
                node.desc.role
            };
            assert_eq!(
                check("tier_and_cmd_len.tier", 80, 12, SyntaxValue::UInt(0xabc)),
                FieldRole::Stored
            );
            check(
                "splice_insert.cancel_byte.splice_event_cancel_indicator",
                144,
                1,
                SyntaxValue::Bool(cancelled),
            );
            check(
                "splice_insert.cancel_byte.reserved",
                145,
                7,
                SyntaxValue::UInt(127),
            );
            if let Some(bit) = insert_bit {
                assert_eq!(
                    check(
                        "splice_insert.flags_byte.event_id_compliance_flag",
                        156,
                        1,
                        SyntaxValue::Bool(bit)
                    ),
                    FieldRole::Stored
                );
                check(
                    "splice_insert.flags_byte.reserved",
                    157,
                    3,
                    SyntaxValue::UInt(7),
                );
                check(
                    "segmentation.flags_byte.reserved",
                    299,
                    5,
                    SyntaxValue::UInt(31),
                );
            } else {
                assert!(
                    report
                        .tree
                        .find_by_path("splice_insert.flags_byte")
                        .is_none()
                );
                assert!(
                    report
                        .tree
                        .find_by_path("segmentation.flags_byte")
                        .is_none()
                );
            }
            let start = if cancelled { 249 } else { 289 };
            assert_eq!(
                check(
                    "segmentation.cancel_byte.segmentation_event_id_compliance_indicator",
                    start,
                    1,
                    SyntaxValue::Bool(segment_bit)
                ),
                FieldRole::Stored
            );
            check(
                "segmentation.cancel_byte.reserved",
                start + 1,
                6,
                SyntaxValue::UInt(63),
            );
            assert_eq!(section.encode_to_bytes().unwrap(), raw);
        }
    }

    #[test]
    fn missing_event_control_bytes_do_not_borrow_the_following_fields() {
        // Valid outer lengths and CRC. The command or descriptor ends before its control byte.
        for (hex, missing) in [
            (
                "0xfc301600000000000000abc00505123456787f0000f6b2d9f9",
                "event_id_compliance_flag",
            ),
            (
                "0xfc302000000000000000abc0050512345678ff000a020843554549abcdef12a17613de",
                "segmentation_event_id_compliance_indicator",
            ),
        ] {
            let bytes = decode_hex_0x(hex).unwrap();
            let mut plain = ByteReader::from_bytes(bytes.clone());
            let error = SpliceInfoSection::decode(&mut plain).unwrap_err();
            let (report, remaining) = SpliceInfoSection::inspect_prefix(bytes);
            assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
            assert_eq!(plain.into_inner(), remaining);
            assert!(report.tree.find_by_path(missing).is_none());
            assert!(!report.tree.diagnostics.is_empty());
        }
    }

    #[test]
    fn tier_overflow_fails_before_writing() {
        let mut section = SpliceInfoSection::new(0, SpliceCommand::SpliceNull);
        for tier in [0, 0xfff] {
            section.tier = tier;
            let raw = section.encode_to_bytes().unwrap();
            assert_eq!(SpliceInfoSection::decode_exact(raw).unwrap(), section);
        }
        let mut prefixed = BytesMut::from(&b"prefix"[..]);
        section.tier = 0x1000;
        assert!(matches!(
            section.encode(&mut ByteWriter::new(&mut prefixed)),
            Err(Scte35Error::InvalidField { field: "tier", .. })
        ));
        assert_eq!(prefixed.as_ref(), b"prefix");
    }

    #[test]
    fn splice_insert_roundtrip_inspect_and_crc_check() {
        let section = SpliceInfoSection::new(
            90_000,
            SpliceCommand::SpliceInsert(SpliceInsert {
                splice_event_id: 0x1020_3040,
                event_id_compliance_flag: Some(true),
                out_of_network_indicator: true,
                program_splice_flag: true,
                splice_immediate_flag: false,
                splice_time: Some(SpliceTime {
                    pts_time: Some(0x1_0000_1234),
                }),
                components: Vec::new(),
                break_duration: Some(BreakDuration {
                    auto_return: true,
                    duration: 30 * 90_000,
                }),
                unique_program_id: 1,
                avail_num: 1,
                avails_expected: 2,
            }),
        );
        let raw = section.encode_to_bytes().unwrap();
        let hex = encode_hex_0x(&raw);
        let decoded = SpliceInfoSection::decode_hex_0x(&hex).unwrap();
        assert_eq!(decoded, section);
        assert_eq!(decoded.splice_out_of_network(), Some(true));
        assert_eq!(decoded.break_duration_secs(), Some(30.0));

        let rep = SpliceInfoSection::inspect_bytes(raw.clone());
        assert!(rep.parsed.is_ok());
        let tid = rep.tree.find_by_path("table_id").unwrap();
        assert_eq!(
            rep.tree.node_at_bit(BitPos::from_total_bits(0, 0)),
            BitHit::Node(tid.id)
        );
        assert!(
            rep.tree
                .find_by_path("section_header.section_length")
                .is_some()
        );
        assert!(rep.tree.find_by_path("pts_header.pts_adjustment").is_some());
        assert!(
            rep.tree
                .find_by_path("command.splice_insert.splice_event_id")
                .is_some()
        );

        assert!(
            rep.tree
                .find_by_path("command.splice_insert.flags_byte.duration_flag")
                .is_some()
        );

        // Corrupt CRC must fail cleanly.
        let mut bad = raw.to_vec();
        *bad.last_mut().unwrap() ^= 0xFF;
        let err = SpliceInfoSection::decode_exact(Bytes::from(bad)).unwrap_err();
        assert!(matches!(err, Scte35Error::CrcMismatch { .. }));

        // Truncated input fails cleanly.
        assert!(SpliceInfoSection::decode_exact(raw.slice(..6)).is_err());
    }

    #[test]
    fn time_signal_with_segmentation_descriptor_roundtrips() {
        let section = SpliceInfoSection::new(
            0,
            SpliceCommand::TimeSignal(SpliceTime {
                pts_time: Some(450_000),
            }),
        )
        .with_descriptors(vec![SpliceDescriptor::Segmentation(
            SegmentationDescriptor {
                segmentation_event_id: 77,
                segmentation_event_cancel_indicator: false,
                segmentation_event_id_compliance_indicator: true,
                program_segmentation_flag: true,
                delivery_not_restricted_flag: true,
                web_delivery_allowed_flag: None,
                no_regional_blackout_flag: None,
                archive_allowed_flag: None,
                device_restrictions: None,
                components: Vec::new(),
                segmentation_duration: Some(15 * 90_000),
                upid_type: 0x09,
                upid: Bytes::from_static(b"SIGNAL"),
                segmentation_type_id: 0x34,
                segment_num: 1,
                segments_expected: 1,
                sub_segment_num: None,
                sub_segments_expected: None,
            },
        )]);
        let raw = section.encode_to_bytes().unwrap();
        let rep = SpliceInfoSection::inspect_bytes(raw);
        let parsed = rep.parsed.unwrap();
        assert_eq!(parsed, section);
        assert!(
            rep.tree
                .find_by_path("descriptors.descriptors[0].segmentation.segmentation_event_id")
                .is_some()
                || rep
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.name() == "segmentation_event_id")
        );
    }

    #[test]
    fn scte35_component_loops_restrictions_unbounded_0fff_and_bounds_checks() {
        // 1. Component-level SpliceInsert + SegmentationDescriptor with restrictions & sub-segments.
        let sec = SpliceInfoSection::new(
            123,
            SpliceCommand::SpliceInsert(SpliceInsert {
                splice_event_id: 0xAA,
                event_id_compliance_flag: Some(true),
                out_of_network_indicator: false,
                program_splice_flag: false,
                splice_immediate_flag: false,
                splice_time: None,
                components: vec![
                    SpliceInsertComponent {
                        component_tag: 1,
                        splice_time: Some(SpliceTime {
                            pts_time: Some(90_000),
                        }),
                    },
                    SpliceInsertComponent {
                        component_tag: 2,
                        splice_time: Some(SpliceTime { pts_time: None }),
                    },
                ],
                break_duration: None,
                unique_program_id: 9,
                avail_num: 1,
                avails_expected: 2,
            }),
        )
        .with_descriptors(vec![SpliceDescriptor::Segmentation(
            SegmentationDescriptor {
                segmentation_event_id: 55,
                segmentation_event_cancel_indicator: false,
                segmentation_event_id_compliance_indicator: true,
                program_segmentation_flag: false,
                delivery_not_restricted_flag: false,
                web_delivery_allowed_flag: Some(false),
                no_regional_blackout_flag: Some(true),
                archive_allowed_flag: Some(false),
                device_restrictions: Some(2),
                components: vec![SegmentationComponent {
                    component_tag: 3,
                    pts_offset: 0x1_0000_0005,
                }],
                segmentation_duration: Some(900_000),
                upid_type: 0x09,
                upid: Bytes::from_static(b"AD"),
                segmentation_type_id: 0x34,
                segment_num: 1,
                segments_expected: 3,
                sub_segment_num: Some(2),
                sub_segments_expected: Some(4),
            },
        )]);
        let raw = sec.encode_to_bytes().unwrap();
        let rep = SpliceInfoSection::inspect_bytes(raw.clone());
        assert_eq!(rep.parsed.unwrap(), sec);
        for (path, expected) in [
            ("splice_command_type", "splice_insert"),
            ("identifier", "CUEI"),
            ("device_restrictions", "Restrict group 2"),
            ("upid_type", "ADI"),
            (
                "segmentation_type_id",
                "Provider placement opportunity start",
            ),
        ] {
            let node = rep.tree.find_by_path(path).unwrap();
            assert_eq!(node.value_info().unwrap().label, expected);
            assert_eq!(rep.tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        }
        assert_eq!(
            rep.tree.find_by_path("upid").unwrap().desc.semantics.domain,
            Some(ValueDomain::Contextual)
        );

        // 2. Legacy splice_command_length == 0x0FFF works for TimeSignal with valid descriptors.
        let ts_sec = SpliceInfoSection::new(
            0,
            SpliceCommand::TimeSignal(SpliceTime {
                pts_time: Some(180_000),
            }),
        );
        let mut unbounded = ts_sec.encode_to_bytes().unwrap().to_vec();
        // Overwrite 12-bit splice_command_length at bytes 12..14 to 0x0FFF and recompute CRC.
        unbounded[11] |= 0x0F;
        unbounded[12] = 0xFF;
        let len_no_crc = unbounded.len() - 4;
        let crc = crc32_mpeg2(&unbounded[..len_no_crc]);
        unbounded[len_no_crc..].copy_from_slice(&crc.to_be_bytes());
        let decoded = SpliceInfoSection::decode_exact(Bytes::from(unbounded.clone())).unwrap();
        assert_eq!(decoded.command, ts_sec.command);

        // 0x0FFF with PrivateCommand (0xFF) must be rejected.
        let priv_sec = SpliceInfoSection::new(
            0,
            SpliceCommand::PrivateCommand {
                identifier: 0x1122_3344,
                private_bytes: Bytes::from_static(b"xyz"),
            },
        );
        let mut bad_priv = priv_sec.encode_to_bytes().unwrap().to_vec();
        bad_priv[11] |= 0x0F;
        bad_priv[12] = 0xFF;
        let n = bad_priv.len() - 4;
        let crc = crc32_mpeg2(&bad_priv[..n]);
        bad_priv[n..].copy_from_slice(&crc.to_be_bytes());
        assert!(matches!(
            SpliceInfoSection::decode_exact(Bytes::from(bad_priv)),
            Err(Scte35Error::InvalidField {
                field: "splice_command_length",
                ..
            })
        ));

        // 3. encrypted_packet == true is rejected cleanly.
        let mut enc_sec = ts_sec.clone();
        enc_sec.encrypted_packet = true;
        let enc_raw = enc_sec.encode_to_bytes().unwrap();
        assert!(matches!(
            SpliceInfoSection::decode_exact(enc_raw),
            Err(Scte35Error::EncryptedPacket)
        ));

        // 4. Short header declaring huge section_length fails without allocating.
        let short = Bytes::from_static(&[0xFC, 0x0F, 0xFF, 0x00]);
        assert!(matches!(
            SpliceInfoSection::decode_exact(short),
            Err(Scte35Error::LengthMismatch { .. })
        ));

        // 5. Trailing byte inside desc_loop mismatch rejected.
        let mut bad_desc = raw.to_vec();
        bad_desc[2] += 1;
        bad_desc.insert(bad_desc.len() - 4, 0x00);
        let n = bad_desc.len() - 4;
        let crc = crc32_mpeg2(&bad_desc[..n]);
        bad_desc[n..].copy_from_slice(&crc.to_be_bytes());
        assert!(matches!(
            SpliceInfoSection::decode_exact(Bytes::from(bad_desc)),
            Err(Scte35Error::LengthMismatch { .. })
        ));
    }
}
