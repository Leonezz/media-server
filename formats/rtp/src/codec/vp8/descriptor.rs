//! RFC 7741 §4.2 VP8 RTP Payload Descriptor parser and encoder.
//!
//! ```text
//!      0 1 2 3 4 5 6 7
//!     +-+-+-+-+-+-+-+-+
//!     |X|R|N|S|R| PID | (REQUIRED)
//!     +-+-+-+-+-+-+-+-+
//! X:  |I|L|T|K| RSV   | (OPTIONAL)
//!     +-+-+-+-+-+-+-+-+
//! I:  |M| PictureID   | (OPTIONAL: 7-bit if M=0, 15-bit if M=1)
//!     +-+-+-+-+-+-+-+-+
//!     |   PictureID   |
//!     +-+-+-+-+-+-+-+-+
//! L:  |   TL0PICIDX   | (OPTIONAL: 8-bit)
//!     +-+-+-+-+-+-+-+-+
//! T/K:|TID|Y| KEYIDX  | (OPTIONAL: 2-bit TID, 1-bit Y, 5-bit KEYIDX)
//!     +-+-+-+-+-+-+-+-+
//! ```

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::errors::RtpError;

/// Validated 3-bit VP8 partition index (`PID` in `0..=7`, RFC 7741 §4.2).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Vp8PartitionIndex(u8);

impl Vp8PartitionIndex {
    pub const P0: Self = Self(0);

    pub fn try_new(pid: u8) -> Result<Self, RtpError> {
        if pid > 7 {
            return Err(RtpError::payload_field("vp8.partition_id", pid, 0, 7));
        }
        Ok(Self(pid))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Vp8PartitionIndex {
    type Error = RtpError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Vp8PartitionIndex> for u8 {
    #[inline]
    fn from(pid: Vp8PartitionIndex) -> Self {
        pid.0
    }
}

/// Validated 7-bit RTP PictureID (`0..=127`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PictureId7(u8);

impl PictureId7 {
    pub fn try_new(id: u8) -> Result<Self, RtpError> {
        if id > 0x7F {
            return Err(RtpError::payload_field("vp8.picture_id_7", id, 0, 127));
        }
        Ok(Self(id))
    }

    #[inline]
    pub const fn from_masked(id: u8) -> Self {
        Self(id & 0x7F)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for PictureId7 {
    type Error = RtpError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<PictureId7> for u8 {
    #[inline]
    fn from(id: PictureId7) -> Self {
        id.0
    }
}

impl From<PictureId7> for u16 {
    #[inline]
    fn from(id: PictureId7) -> Self {
        u16::from(id.0)
    }
}

/// Validated 15-bit RTP PictureID (`0..=32_767`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PictureId15(u16);

impl PictureId15 {
    pub fn try_new(id: u16) -> Result<Self, RtpError> {
        if id > 0x7FFF {
            return Err(RtpError::payload_field("vp8.picture_id_15", id, 0, 32767));
        }
        Ok(Self(id))
    }

    #[inline]
    pub const fn from_masked(id: u16) -> Self {
        Self(id & 0x7FFF)
    }

    #[inline]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for PictureId15 {
    type Error = RtpError;

    #[inline]
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<PictureId7> for PictureId15 {
    #[inline]
    fn from(id: PictureId7) -> Self {
        Self(u16::from(id.0))
    }
}

impl From<PictureId15> for u16 {
    #[inline]
    fn from(id: PictureId15) -> Self {
        id.0
    }
}

/// RFC 7741 §4.2 `PictureID` extension (`7-bit` when `M = 0`, `15-bit` when `M = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp8PictureId {
    /// `M = 0`: 7-bit PictureID (`0..=127`).
    SevenBit(PictureId7),
    /// `M = 1`: 15-bit PictureID (`0..=32_767`).
    FifteenBit(PictureId15),
}

impl Vp8PictureId {
    pub fn try_seven_bit(id: u8) -> Result<Self, RtpError> {
        Ok(Self::SevenBit(PictureId7::try_new(id)?))
    }

    pub fn try_fifteen_bit(id: u16) -> Result<Self, RtpError> {
        Ok(Self::FifteenBit(PictureId15::try_new(id)?))
    }

    #[inline]
    pub const fn from_15bit_masked(id: u16) -> Self {
        Self::FifteenBit(PictureId15::from_masked(id))
    }

    #[inline]
    pub const fn value(self) -> u16 {
        match self {
            Self::SevenBit(v) => v.get() as u16,
            Self::FifteenBit(v) => v.get(),
        }
    }

    #[inline]
    pub const fn encoded_len(self) -> usize {
        match self {
            Self::SevenBit(_) => 1,
            Self::FifteenBit(_) => 2,
        }
    }
}

impl From<PictureId7> for Vp8PictureId {
    #[inline]
    fn from(id: PictureId7) -> Self {
        Self::SevenBit(id)
    }
}

impl From<PictureId15> for Vp8PictureId {
    #[inline]
    fn from(id: PictureId15) -> Self {
        Self::FifteenBit(id)
    }
}

impl From<Vp8PictureId> for u16 {
    #[inline]
    fn from(id: Vp8PictureId) -> Self {
        id.value()
    }
}

/// Validated 2-bit temporal layer index (`TID` in `0..=3`) and layer-sync flag (`Y`, RFC 7741 §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp8TemporalLayerIndex {
    tid: u8,
    pub layer_sync: bool,
}

impl Vp8TemporalLayerIndex {
    pub fn try_new(tid: u8, layer_sync: bool) -> Result<Self, RtpError> {
        if tid > 3 {
            return Err(RtpError::payload_field("vp8.temporal_id", tid, 0, 3));
        }
        Ok(Self { tid, layer_sync })
    }

    #[inline]
    pub const fn tid(self) -> u8 {
        self.tid
    }
}

/// Validated 5-bit keyframe index (`KEYIDX` in `0..=31`, RFC 7741 §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp8KeyIndex(u8);

impl Vp8KeyIndex {
    pub fn try_new(idx: u8) -> Result<Self, RtpError> {
        if idx > 0x1F {
            return Err(RtpError::payload_field("vp8.key_index", idx, 0, 31));
        }
        Ok(Self(idx))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Vp8KeyIndex {
    type Error = RtpError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Vp8KeyIndex> for u8 {
    #[inline]
    fn from(idx: Vp8KeyIndex) -> Self {
        idx.0
    }
}

/// Concrete `T/K` extension byte contents (`T=1`, `K=1`, or both; `T=0 && K=0` is represented by `None`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp8TemporalKeyField {
    TemporalOnly(Vp8TemporalLayerIndex),
    KeyIdxOnly(Vp8KeyIndex),
    TemporalAndKeyIdx(Vp8TemporalLayerIndex, Vp8KeyIndex),
}

impl Vp8TemporalKeyField {
    #[inline]
    pub const fn flags(self) -> (bool, bool) {
        match self {
            Self::TemporalOnly(_) => (true, false),
            Self::KeyIdxOnly(_) => (false, true),
            Self::TemporalAndKeyIdx(_, _) => (true, true),
        }
    }

    #[inline]
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::TemporalOnly(t) => (t.tid << 6) | ((t.layer_sync as u8) << 5),
            Self::KeyIdxOnly(k) => k.0,
            Self::TemporalAndKeyIdx(t, k) => (t.tid << 6) | ((t.layer_sync as u8) << 5) | k.0,
        }
    }
}

impl From<Vp8TemporalLayerIndex> for Vp8TemporalKeyField {
    #[inline]
    fn from(t: Vp8TemporalLayerIndex) -> Self {
        Self::TemporalOnly(t)
    }
}

impl From<Vp8KeyIndex> for Vp8TemporalKeyField {
    #[inline]
    fn from(k: Vp8KeyIndex) -> Self {
        Self::KeyIdxOnly(k)
    }
}

impl From<(Vp8TemporalLayerIndex, Vp8KeyIndex)> for Vp8TemporalKeyField {
    #[inline]
    fn from((t, k): (Vp8TemporalLayerIndex, Vp8KeyIndex)) -> Self {
        Self::TemporalAndKeyIdx(t, k)
    }
}

impl From<Vp8TemporalKeyField> for u8 {
    #[inline]
    fn from(field: Vp8TemporalKeyField) -> Self {
        field.to_byte()
    }
}

/// VP8 RTP Payload Descriptor (`1..=6` octets).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vp8_payload_descriptor", spec = media_standards::RFC7741, syntax = "4.2")]
#[wire_transient(
    header_byte,
    domain = Structure,
    doc = "Required first descriptor octet packing X, reserved, N, S, reserved, and 3-bit PID fields."
)]
#[wire_transient(
    x,
    domain = Flag,
    doc = "Signals an extension octet containing the I, L, T and K presence flags."
)]
#[wire_transient(
    r1,
    domain = Reserved,
    doc = "First reserved bit in the descriptor. Senders write zero and receivers ignore it."
)]
#[wire_transient(
    r2,
    domain = Reserved,
    doc = "Second reserved bit in the descriptor. Senders write zero and receivers ignore it."
)]
#[wire_transient(
    ext_byte,
    domain = Bitmask,
    doc = "Optional extension control octet (present when X=1) packing I, L, T, K flags and 4 reserved bits."
)]
#[wire_transient(
    i,
    domain = Flag,
    doc = "Signals a PictureID, with its M bit selecting a 7-bit or 15-bit identifier."
)]
#[wire_transient(
    l,
    domain = Flag,
    doc = "Signals the eight-bit index of the associated temporal base-layer picture."
)]
#[wire_transient(
    t,
    domain = Flag,
    doc = "Makes TID and the layer-sync bit meaningful in the shared extension octet. K alone also carries the octet."
)]
#[wire_transient(
    k,
    domain = Flag,
    doc = "Makes the five-bit keyframe index meaningful in the shared extension octet. T alone also carries the octet."
)]
#[wire_transient(
    rsv,
    domain = Reserved,
    doc = "Four reserved extension bits that senders set to zero and receivers ignore."
)]
pub struct Vp8PayloadDescriptor {
    /// `N`: Non-reference frame (`true` => frame may be discarded without affecting other frames).
    #[wire(domain = Flag, rename = "n")]
    pub non_reference: bool,
    /// `S`: Start of VP8 partition (`true` when the first payload octet is the start of partition `PID`).
    #[wire(domain = Flag, rename = "s")]
    pub start_of_partition: bool,
    /// `PID`: Partition index (`0..=7`).
    #[wire(domain = Numeric, rename = "pid")]
    pub partition_index: Vp8PartitionIndex,
    /// `I`: Optional 7-bit or 15-bit PictureID.
    #[wire(domain = Identifier)]
    pub picture_id: Option<Vp8PictureId>,
    /// `L`: Optional 8-bit temporal level zero index (`TL0PICIDX`).
    #[wire(domain = Numeric)]
    pub tl0_pic_idx: Option<u8>,
    /// Shared octet. T enables the 2-bit temporal layer ID and layer-sync flag, K enables the low 5-bit keyframe index.
    #[wire(domain = Contextual)]
    pub temporal_key: Option<Vp8TemporalKeyField>,
}

impl Vp8PayloadDescriptor {
    #[inline]
    pub const fn has_extensions(&self) -> bool {
        self.picture_id.is_some() || self.tl0_pic_idx.is_some() || self.temporal_key.is_some()
    }

    #[inline]
    pub const fn is_start_of_frame(&self) -> bool {
        self.start_of_partition && self.partition_index.get() == 0
    }

    pub const fn encoded_len(&self) -> usize {
        if !self.has_extensions() {
            return 1;
        }
        let mut len = 2; // byte 0 + X byte
        if let Some(pid) = self.picture_id {
            len += pid.encoded_len();
        }
        if self.tl0_pic_idx.is_some() {
            len += 1;
        }
        if self.temporal_key.is_some() {
            len += 1;
        }
        len
    }
}

impl WireInspect for Vp8PayloadDescriptor {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if !cursor.has_remaining() {
            return Err(RtpError::EmptyPayload);
        }
        let (has_x, non_reference, start_of_partition, partition_index) = cursor
            .msb_fields::<1, _, _, RtpError, _>(f.header_byte, |b| {
                let x = b.bit(f.x)?;
                let _r1 = b.bit(f.r1)?;
                let n = b.bit(f.non_reference)?;
                let s = b.bit(f.start_of_partition)?;
                let _r2 = b.bit(f.r2)?;
                let pid = Vp8PartitionIndex(b.bits(f.partition_index, 3)? as u8);
                Ok((x, n, s, pid))
            })?;

        if !has_x {
            return Ok(Self {
                non_reference,
                start_of_partition,
                partition_index,
                picture_id: None,
                tl0_pic_idx: None,
                temporal_key: None,
            });
        }

        let (has_i, has_l, has_t, has_k) =
            cursor.msb_fields::<1, _, _, RtpError, _>(f.ext_byte, |b| {
                let i = b.bit(f.i)?;
                let l = b.bit(f.l)?;
                let t = b.bit(f.t)?;
                let k = b.bit(f.k)?;
                let _rsv = b.bits(f.rsv, 4)?;
                Ok((i, l, t, k))
            })?;

        let picture_id = if has_i {
            let p0 = cursor.u8(f.picture_id)?;
            if (p0 & 0x80) != 0 {
                let p1 = cursor.u8(f.picture_id)?;
                let id15 = (u16::from(p0 & 0x7F) << 8) | u16::from(p1);
                Some(Vp8PictureId::FifteenBit(PictureId15::from_masked(id15)))
            } else {
                Some(Vp8PictureId::SevenBit(PictureId7::from_masked(p0)))
            }
        } else {
            None
        };

        let tl0_pic_idx = if has_l {
            Some(cursor.u8(f.tl0_pic_idx)?)
        } else {
            None
        };

        let temporal_key = if has_t || has_k {
            let tk = cursor.u8(f.temporal_key)?;
            let t_info = Vp8TemporalLayerIndex {
                tid: (tk >> 6) & 0x03,
                layer_sync: (tk & 0x20) != 0,
            };
            let k_info = Vp8KeyIndex(tk & 0x1F);
            match (has_t, has_k) {
                (true, false) => Some(Vp8TemporalKeyField::TemporalOnly(t_info)),
                (false, true) => Some(Vp8TemporalKeyField::KeyIdxOnly(k_info)),
                (true, true) => Some(Vp8TemporalKeyField::TemporalAndKeyIdx(t_info, k_info)),
                (false, false) => unreachable!(),
            }
        } else {
            None
        };

        Ok(Self {
            non_reference,
            start_of_partition,
            partition_index,
            picture_id,
            tl0_pic_idx,
            temporal_key,
        })
    }
}

impl WireDecode for Vp8PayloadDescriptor {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Vp8PayloadDescriptor {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let has_x = self.has_extensions();
        let b0 = ((has_x as u8) << 7)
            | ((self.non_reference as u8) << 5)
            | ((self.start_of_partition as u8) << 4)
            | (self.partition_index.get() & 0x07);
        writer.write_u8(b0);

        if !has_x {
            return Ok(());
        }

        let (has_t, has_k) = self.temporal_key.map_or((false, false), |tk| tk.flags());
        let x = ((self.picture_id.is_some() as u8) << 7)
            | ((self.tl0_pic_idx.is_some() as u8) << 6)
            | ((has_t as u8) << 5)
            | ((has_k as u8) << 4);
        writer.write_u8(x);

        if let Some(pid) = self.picture_id {
            match pid {
                Vp8PictureId::SevenBit(id) => writer.write_u8(id.get()),
                Vp8PictureId::FifteenBit(id) => {
                    let raw = id.get();
                    writer.write_u8(0x80 | ((raw >> 8) as u8 & 0x7F));
                    writer.write_u8((raw & 0xFF) as u8);
                }
            }
        }

        if let Some(tl0) = self.tl0_pic_idx {
            writer.write_u8(tl0);
        }

        if let Some(tk) = self.temporal_key {
            writer.write_u8(tk.to_byte());
        }

        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
