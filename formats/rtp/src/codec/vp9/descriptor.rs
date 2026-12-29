//! RFC 9628 §4.2 VP9 RTP Payload Descriptor (Non-Flexible & Flexible Modes + §4.2.1 Scalability Structure).

use std::num::{NonZeroU8, NonZeroU16};

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    codec::vp8::descriptor::{PictureId7, PictureId15, Vp8PictureId},
    errors::RtpError,
};

/// RFC 9628 §4.2 `PictureID` (`7-bit` when `M = 0`, `15-bit` when `M = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9PictureId {
    SevenBit(PictureId7),
    FifteenBit(PictureId15),
}

impl Vp9PictureId {
    pub fn try_seven_bit(id: u8) -> Result<Self, RtpError> {
        if id > 0x7F {
            return Err(RtpError::payload_field("vp9.picture_id_7", id, 0, 127));
        }
        Ok(Self::SevenBit(PictureId7::from_masked(id)))
    }

    pub fn try_fifteen_bit(id: u16) -> Result<Self, RtpError> {
        if id > 0x7FFF {
            return Err(RtpError::payload_field("vp9.picture_id_15", id, 0, 32767));
        }
        Ok(Self::FifteenBit(PictureId15::from_masked(id)))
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

impl From<PictureId7> for Vp9PictureId {
    #[inline]
    fn from(id: PictureId7) -> Self {
        Self::SevenBit(id)
    }
}

impl From<PictureId15> for Vp9PictureId {
    #[inline]
    fn from(id: PictureId15) -> Self {
        Self::FifteenBit(id)
    }
}

impl From<Vp8PictureId> for Vp9PictureId {
    #[inline]
    fn from(id: Vp8PictureId) -> Self {
        match id {
            Vp8PictureId::SevenBit(v) => Self::SevenBit(v),
            Vp8PictureId::FifteenBit(v) => Self::FifteenBit(v),
        }
    }
}

impl From<Vp9PictureId> for Vp8PictureId {
    #[inline]
    fn from(id: Vp9PictureId) -> Self {
        match id {
            Vp9PictureId::SevenBit(v) => Self::SevenBit(v),
            Vp9PictureId::FifteenBit(v) => Self::FifteenBit(v),
        }
    }
}

impl From<Vp9PictureId> for u16 {
    #[inline]
    fn from(id: Vp9PictureId) -> Self {
        id.value()
    }
}

/// Nonzero P_DIFF. Picture groups use a full octet, while flexible
/// references share the octet with a continuation flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Vp9PDiff(NonZeroU8);

impl wire_codec::InspectLabel for Vp9PDiff {}

impl Vp9PDiff {
    pub const ONE: Self = Self(NonZeroU8::new(1).unwrap());

    pub fn try_new(val: u8) -> Result<Self, RtpError> {
        NonZeroU8::new(val)
            .map(Self)
            .ok_or_else(|| RtpError::payload_field("vp9.p_diff", val, 1, 255))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0.get()
    }
}

impl TryFrom<u8> for Vp9PDiff {
    type Error = RtpError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<NonZeroU8> for Vp9PDiff {
    type Error = RtpError;

    #[inline]
    fn try_from(value: NonZeroU8) -> Result<Self, Self::Error> {
        Self::try_new(value.get())
    }
}

impl From<Vp9PDiff> for u8 {
    #[inline]
    fn from(pd: Vp9PDiff) -> Self {
        pd.get()
    }
}

impl From<Vp9PDiff> for NonZeroU8 {
    #[inline]
    fn from(pd: Vp9PDiff) -> Self {
        pd.0
    }
}

/// Stack-allocated bounded list of `0..=3` RFC 9628 `P_DIFF` deltas (zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9PDiffList {
    items: [Vp9PDiff; 3],
    len: u8,
}

impl Default for Vp9PDiffList {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Vp9PDiffList {
    pub const EMPTY: Self = Self {
        items: [Vp9PDiff::ONE; 3],
        len: 0,
    };

    pub fn try_from_u8_slice(raw: &[u8]) -> Result<Self, RtpError> {
        if raw.len() > 3 {
            return Err(RtpError::payload_field("vp9.p_diff_count", raw.len(), 0, 3));
        }
        let mut out = Self::EMPTY;
        for &v in raw {
            out.push(Vp9PDiff::try_new(v)?)?;
        }
        Ok(out)
    }

    pub fn push(&mut self, pd: Vp9PDiff) -> Result<(), RtpError> {
        if self.len >= 3 {
            return Err(RtpError::payload_field(
                "vp9.p_diff_count",
                self.len() + 1,
                0,
                3,
            ));
        }
        self.items[self.len as usize] = pd;
        self.len += 1;
        Ok(())
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[Vp9PDiff] {
        &self.items[..self.len as usize]
    }
}

impl TryFrom<&[u8]> for Vp9PDiffList {
    type Error = RtpError;

    #[inline]
    fn try_from(raw: &[u8]) -> Result<Self, Self::Error> {
        Self::try_from_u8_slice(raw)
    }
}

impl<const N: usize> TryFrom<[u8; N]> for Vp9PDiffList {
    type Error = RtpError;

    #[inline]
    fn try_from(raw: [u8; N]) -> Result<Self, Self::Error> {
        Self::try_from_u8_slice(&raw)
    }
}

impl TryFrom<&[Vp9PDiff]> for Vp9PDiffList {
    type Error = RtpError;

    fn try_from(raw: &[Vp9PDiff]) -> Result<Self, Self::Error> {
        if raw.len() > 3 {
            return Err(RtpError::payload_field("vp9.p_diff_count", raw.len(), 0, 3));
        }
        let mut out = Self::EMPTY;
        for &pd in raw {
            out.push(pd)?;
        }
        Ok(out)
    }
}

/// Temporal (`TID`) and Spatial (`SID`) layer header byte (`L = 1`, RFC 9628 §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9LayerHeader {
    tid: u8,
    pub switching_up_point: bool,
    sid: u8,
    pub inter_layer_predicted: bool,
}

impl Vp9LayerHeader {
    pub fn try_new(
        tid: u8,
        switching_up_point: bool,
        sid: u8,
        inter_layer_predicted: bool,
    ) -> Result<Self, RtpError> {
        if tid > 7 {
            return Err(RtpError::payload_field("vp9.temporal_id", tid, 0, 7));
        }
        if sid > 7 {
            return Err(RtpError::payload_field("vp9.spatial_id", sid, 0, 7));
        }
        Ok(Self {
            tid,
            switching_up_point,
            sid,
            inter_layer_predicted,
        })
    }

    #[inline]
    pub const fn tid(self) -> u8 {
        self.tid
    }

    #[inline]
    pub const fn sid(self) -> u8 {
        self.sid
    }

    #[inline]
    pub const fn from_byte(b: u8) -> Self {
        Self {
            tid: (b >> 5) & 0x07,
            switching_up_point: (b & 0x10) != 0,
            sid: (b >> 1) & 0x07,
            inter_layer_predicted: (b & 0x01) != 0,
        }
    }

    #[inline]
    pub const fn to_byte(self) -> u8 {
        ((self.tid & 0x07) << 5)
            | ((self.switching_up_point as u8) << 4)
            | ((self.sid & 0x07) << 1)
            | (self.inter_layer_predicted as u8)
    }
}

impl From<u8> for Vp9LayerHeader {
    #[inline]
    fn from(byte: u8) -> Self {
        Self::from_byte(byte)
    }
}

impl From<Vp9LayerHeader> for u8 {
    #[inline]
    fn from(header: Vp9LayerHeader) -> Self {
        header.to_byte()
    }
}

/// Concrete RFC 9628 §4.2 Non-Flexible (`F = 0`) vs Flexible (`F = 1`) mode fields (`Copy`, zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9ReferenceMode {
    /// `F = 0`: Non-flexible mode; when `layer` (`L = 1`) is present, a 1-byte `tl0_pic_idx` follows.
    NonFlexible {
        inter_picture_predicted: bool,
        layer: Option<(Vp9LayerHeader, u8)>,
    },
    /// `F = 1`: Flexible mode; `tl0_pic_idx` is absent, and when `P = 1` (`p_diffs` non-empty),
    /// `1..=3` explicit 7-bit reference `P_DIFF` deltas (`1..=127`) are carried.
    Flexible {
        layer: Option<Vp9LayerHeader>,
        p_diffs: Vp9PDiffList,
    },
}

impl Default for Vp9ReferenceMode {
    fn default() -> Self {
        Self::NonFlexible {
            inter_picture_predicted: false,
            layer: None,
        }
    }
}

/// Non-zero spatial layer resolution inside RFC 9628 §4.2.1 Scalability Structure (`Y = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9SpatialResolution {
    pub width: NonZeroU16,
    pub height: NonZeroU16,
}

impl Vp9SpatialResolution {
    pub fn try_new(width: u16, height: u16) -> Result<Self, RtpError> {
        let w = NonZeroU16::new(width)
            .ok_or_else(|| RtpError::payload_field("vp9.width", width, 1, u16::MAX as usize))?;
        let h = NonZeroU16::new(height)
            .ok_or_else(|| RtpError::payload_field("vp9.height", height, 1, u16::MAX as usize))?;
        Ok(Self {
            width: w,
            height: h,
        })
    }
}

impl From<(NonZeroU16, NonZeroU16)> for Vp9SpatialResolution {
    #[inline]
    fn from((width, height): (NonZeroU16, NonZeroU16)) -> Self {
        Self { width, height }
    }
}

impl TryFrom<(u16, u16)> for Vp9SpatialResolution {
    type Error = RtpError;

    #[inline]
    fn try_from((width, height): (u16, u16)) -> Result<Self, Self::Error> {
        Self::try_new(width, height)
    }
}

/// Single picture-group entry inside an RFC 9628 §4.2.1 Scalability Structure (`G = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9PictureGroupEntry {
    tid: u8,
    pub switching_up_point: bool,
    pub p_diffs: Vp9PDiffList,
}

impl Vp9PictureGroupEntry {
    pub fn try_new(
        tid: u8,
        switching_up_point: bool,
        p_diffs: Vp9PDiffList,
    ) -> Result<Self, RtpError> {
        if tid > 7 {
            return Err(RtpError::payload_field("vp9.picture_group_tid", tid, 0, 7));
        }
        Ok(Self {
            tid,
            switching_up_point,
            p_diffs,
        })
    }

    #[inline]
    pub const fn tid(&self) -> u8 {
        self.tid
    }
}

/// Scalability Structure (`SS`, present when `V = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::RFC9628, syntax = "4.2.1")]
#[wire_transient(
    ss_header,
    domain = Bitmask,
    doc = "Scalability structure header byte packing 3-bit N_S (spatial layers minus one), Y (resolutions), and G (picture group) flags."
)]
#[wire_transient(
    ss_width,
    domain = Numeric,
    doc = "16-bit non-zero spatial layer width in pixels (repeated N_S + 1 times when Y=1)."
)]
#[wire_transient(
    ss_height,
    domain = Numeric,
    doc = "16-bit non-zero spatial layer height in pixels (repeated N_S + 1 times when Y=1)."
)]
#[wire_transient(
    ss_n_g,
    domain = Numeric,
    doc = "Number of picture entries (N_G, 0..=255) in the picture group description when G=1."
)]
#[wire_transient(
    ss_pg_header,
    domain = Bitmask,
    doc = "Indexed picture-group frame header (0..N_G) packing 3-bit TID, U switching-up flag, and 2-bit P_DIFF count R."
)]
#[wire_transient(
    ss_p_diff,
    domain = Numeric,
    doc = "Nonzero, eight-bit backward PictureID distance for this picture-group reference."
)]
pub struct Vp9ScalabilityStructure {
    /// `N_S` (`0..=7`), signaling `N_S + 1` spatial layers.
    #[wire(skip)]
    spatial_layers_minus_1: u8,
    /// Optional `(width, height)` for each of the `N_S + 1` spatial layers (`Y = 1`).
    #[wire(skip)]
    pub resolutions: Option<Vec<Vp9SpatialResolution>>,
    /// Optional picture group description (`G = 1`, `0..=255` entries).
    #[wire(skip)]
    pub picture_group: Option<Vec<Vp9PictureGroupEntry>>,
}

impl Vp9ScalabilityStructure {
    pub fn try_new(
        spatial_layers_minus_1: u8,
        resolutions: Option<Vec<Vp9SpatialResolution>>,
        picture_group: Option<Vec<Vp9PictureGroupEntry>>,
    ) -> Result<Self, RtpError> {
        let s = Self {
            spatial_layers_minus_1,
            resolutions,
            picture_group,
        };
        s.validate()?;
        Ok(s)
    }

    #[inline]
    pub const fn spatial_layers_minus_1(&self) -> u8 {
        self.spatial_layers_minus_1
    }

    pub fn validate(&self) -> Result<(), RtpError> {
        if self.spatial_layers_minus_1 > 7 {
            return Err(RtpError::payload_field(
                "vp9.spatial_layers_minus_1",
                self.spatial_layers_minus_1,
                0,
                7,
            ));
        }
        if let Some(res) = &self.resolutions {
            let expected = (self.spatial_layers_minus_1 as usize) + 1;
            if res.len() != expected {
                return Err(RtpError::payload_field(
                    "vp9.resolution_count",
                    res.len(),
                    expected,
                    expected,
                ));
            }
        }
        if let Some(pg) = &self.picture_group
            && pg.len() > 255
        {
            return Err(RtpError::payload_field(
                "vp9.picture_group_count",
                pg.len(),
                0,
                255,
            ));
        }
        Ok(())
    }

    pub fn encoded_len(&self) -> usize {
        let mut len = 1;
        if let Some(res) = &self.resolutions {
            len += res.len() * 4;
        }
        if let Some(pg) = &self.picture_group {
            len += 1 + pg.iter().map(|e| 1 + e.p_diffs.len()).sum::<usize>();
        }
        len
    }

    fn decode_ss_cursor<C: ByteCursor>(cursor: &mut C) -> Result<Self, RtpError> {
        let f = &Self::F;
        let hdr = cursor.u8(f.ss_header)?;
        let n_s = (hdr >> 5) & 0x07;
        let has_y = (hdr & 0x10) != 0;
        let has_g = (hdr & 0x08) != 0;

        let resolutions = if has_y {
            let count = (n_s as usize) + 1;
            let mut v = Vec::with_capacity(count);
            for _i in 0..count {
                let w = cursor.u16_be(f.ss_width)?;
                let h = cursor.u16_be(f.ss_height)?;
                v.push(Vp9SpatialResolution::try_new(w, h)?);
            }
            Some(v)
        } else {
            None
        };

        let picture_group = if has_g {
            let n_g = cursor.u8(f.ss_n_g)? as usize;
            let mut pg = Vec::with_capacity(n_g);
            for i in 0..n_g {
                let b = cursor.u8_indexed(f.ss_pg_header, i as u32)?;
                let tid = (b >> 5) & 0x07;
                let u = (b & 0x10) != 0;
                let r = ((b >> 2) & 0x03) as usize;
                let mut p_diffs = Vp9PDiffList::EMPTY;
                for _ in 0..r {
                    p_diffs.push(cursor.try_map_u8(f.ss_p_diff, Vp9PDiff::try_new)?)?;
                }
                pg.push(Vp9PictureGroupEntry {
                    tid,
                    switching_up_point: u,
                    p_diffs,
                });
            }
            Some(pg)
        } else {
            None
        };

        Ok(Self {
            spatial_layers_minus_1: n_s,
            resolutions,
            picture_group,
        })
    }

    fn encode_ss(&self, writer: &mut ByteWriter<'_>) -> Result<(), RtpError> {
        self.validate()?;
        let hdr = ((self.spatial_layers_minus_1 & 0x07) << 5)
            | ((self.resolutions.is_some() as u8) << 4)
            | ((self.picture_group.is_some() as u8) << 3);
        writer.write_u8(hdr);
        if let Some(res) = &self.resolutions {
            for r in res {
                writer.write_u16_be(r.width.get());
                writer.write_u16_be(r.height.get());
            }
        }
        if let Some(pg) = &self.picture_group {
            writer.write_u8(pg.len() as u8);
            for entry in pg {
                let b = ((entry.tid & 0x07) << 5)
                    | ((entry.switching_up_point as u8) << 4)
                    | (((entry.p_diffs.len() as u8) & 0x03) << 2);
                writer.write_u8(b);
                for pd in entry.p_diffs.as_slice() {
                    writer.write_u8(pd.get());
                }
            }
        }
        Ok(())
    }
}

/// VP9 RTP Payload Descriptor.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vp9_payload_descriptor", spec = media_standards::RFC9628, syntax = "4.2")]
#[wire_transient(
    header_byte,
    domain = Bitmask,
    doc = "Required first descriptor octet packing the I, P, L, F, B, E, V, and Z flags."
)]
#[wire_transient(
    i,
    domain = Flag,
    doc = "Signals a PictureID, with its M bit selecting a 7-bit or 15-bit identifier."
)]
#[wire_transient(
    p,
    domain = Flag,
    doc = "Indicates inter-picture prediction. In flexible mode this signals one to three reference deltas."
)]
#[wire_transient(
    l,
    domain = Flag,
    doc = "Signals the layer indices octet and, in non-flexible mode, the temporal base-layer index."
)]
#[wire_transient(
    f_bit,
    domain = Flag,
    doc = "Selects flexible prediction mode. Predicted pictures then carry explicit reference deltas in the descriptor."
)]
#[wire_transient(
    v_bit,
    domain = Flag,
    doc = "Signals a scalability structure describing spatial layers and optional picture dependencies."
)]
#[wire_transient(
    layer_header,
    domain = Bitmask,
    doc = "Layer indices octet (present when L=1) packing 3-bit TID, U switching-up flag, 3-bit SID, and D inter-layer flag."
)]
#[wire_transient(
    p_diff,
    domain = Bitmask,
    doc = "Flexible-mode reference octet (present when F=1 and P=1) packing a 7-bit non-zero PictureID delta and 1-bit continuation flag."
)]
#[wire_transient(
    tl0_pic_idx,
    domain = Numeric,
    doc = "Non-flexible-mode 8-bit temporal layer zero picture index (present when F=0 and L=1)."
)]
pub struct Vp9PayloadDescriptor {
    /// `I`: Optional 7-bit or 15-bit PictureID.
    #[wire(domain = Identifier)]
    pub picture_id: Option<Vp9PictureId>,
    /// `P`, `L`, `F` mode & reference metadata.
    #[wire(skip)]
    pub reference_mode: Vp9ReferenceMode,
    /// `B`: Start of a layer frame (`true` on the first RTP packet of a spatial-layer frame).
    #[wire(domain = Flag, rename = "b_bit")]
    pub start_of_frame: bool,
    /// `E`: End of a layer frame (`true` on the final RTP packet of a spatial-layer frame).
    #[wire(domain = Flag, rename = "e_bit")]
    pub end_of_frame: bool,
    /// `V`: Optional Scalability Structure (`SS`).
    #[wire(domain = Structure)]
    pub scalability_structure: Option<Vp9ScalabilityStructure>,
    /// `Z`: Not used for inter-layer prediction (`true` when higher spatial layers do not depend on this frame).
    #[wire(domain = Flag, rename = "z_bit")]
    pub non_reference_for_upper_spatial: bool,
}

impl Vp9PayloadDescriptor {
    pub fn validate(&self) -> Result<(), RtpError> {
        if let Vp9ReferenceMode::Flexible { p_diffs, .. } = &self.reference_mode
            && let Some(pd) = p_diffs.as_slice().iter().find(|pd| pd.get() > 0x7f)
        {
            return Err(RtpError::payload_field("vp9.p_diff", pd.get(), 1, 127));
        }
        if let Some(ss) = &self.scalability_structure {
            ss.validate()?;
        }
        Ok(())
    }

    pub fn encoded_len(&self) -> usize {
        let mut len = 1;
        if let Some(pid) = self.picture_id {
            len += pid.encoded_len();
        }
        match &self.reference_mode {
            Vp9ReferenceMode::NonFlexible { layer, .. } => {
                if layer.is_some() {
                    len += 2; // L byte + TL0PICIDX
                }
            }
            Vp9ReferenceMode::Flexible { layer, p_diffs } => {
                if layer.is_some() {
                    len += 1;
                }
                len += p_diffs.len();
            }
        }
        if let Some(ss) = &self.scalability_structure {
            len += ss.encoded_len();
        }
        len
    }
}

impl WireInspect for Vp9PayloadDescriptor {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if !cursor.has_remaining() {
            return Err(RtpError::EmptyPayload);
        }
        let (
            has_i,
            has_p,
            has_l,
            is_flexible,
            start_of_frame,
            end_of_frame,
            has_v,
            non_reference_for_upper_spatial,
        ) = cursor.msb_fields::<1, _, _, RtpError, _>(f.header_byte, |b| {
            Ok((
                b.bit(f.i)?,
                b.bit(f.p)?,
                b.bit(f.l)?,
                b.bit(f.f_bit)?,
                b.bit(f.start_of_frame)?,
                b.bit(f.end_of_frame)?,
                b.bit(f.v_bit)?,
                b.bit(f.non_reference_for_upper_spatial)?,
            ))
        })?;

        let picture_id = if has_i {
            let p0 = cursor.u8(f.picture_id)?;
            if (p0 & 0x80) != 0 {
                let p1 = cursor.u8(f.picture_id)?;
                Some(Vp9PictureId::from_15bit_masked(
                    (u16::from(p0 & 0x7F) << 8) | u16::from(p1),
                ))
            } else {
                Some(Vp9PictureId::SevenBit(PictureId7::from_masked(p0)))
            }
        } else {
            None
        };

        let reference_mode = if is_flexible {
            let layer = if has_l {
                Some(Vp9LayerHeader::from_byte(cursor.u8(f.layer_header)?))
            } else {
                None
            };
            let mut p_diffs = Vp9PDiffList::EMPTY;
            if has_p {
                loop {
                    if p_diffs.len() >= 3 {
                        return Err(RtpError::payload_field(
                            "vp9.p_diff_count",
                            p_diffs.len() + 1,
                            0,
                            3,
                        ));
                    }
                    let pd_byte = cursor.u8(f.p_diff)?;
                    let pd = Vp9PDiff::try_new(pd_byte >> 1)?;
                    p_diffs.push(pd)?;
                    if (pd_byte & 0x01) == 0 {
                        break;
                    }
                }
            }
            Vp9ReferenceMode::Flexible { layer, p_diffs }
        } else {
            let layer = if has_l {
                let lh = Vp9LayerHeader::from_byte(cursor.u8(f.layer_header)?);
                let tl0 = cursor.u8(f.tl0_pic_idx)?;
                Some((lh, tl0))
            } else {
                None
            };
            Vp9ReferenceMode::NonFlexible {
                inter_picture_predicted: has_p,
                layer,
            }
        };

        let scalability_structure = if has_v {
            Some(cursor.scope(
                f.scalability_structure,
                Vp9ScalabilityStructure::decode_ss_cursor,
            )?)
        } else {
            None
        };

        Ok(Self {
            picture_id,
            reference_mode,
            start_of_frame,
            end_of_frame,
            scalability_structure,
            non_reference_for_upper_spatial,
        })
    }
}

impl WireDecode for Vp9PayloadDescriptor {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Vp9PayloadDescriptor {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        let (has_p, has_l, is_flexible) = match &self.reference_mode {
            Vp9ReferenceMode::NonFlexible {
                inter_picture_predicted,
                layer,
            } => (*inter_picture_predicted, layer.is_some(), false),
            Vp9ReferenceMode::Flexible { layer, p_diffs } => {
                (!p_diffs.is_empty(), layer.is_some(), true)
            }
        };

        let b0 = ((self.picture_id.is_some() as u8) << 7)
            | ((has_p as u8) << 6)
            | ((has_l as u8) << 5)
            | ((is_flexible as u8) << 4)
            | ((self.start_of_frame as u8) << 3)
            | ((self.end_of_frame as u8) << 2)
            | ((self.scalability_structure.is_some() as u8) << 1)
            | (self.non_reference_for_upper_spatial as u8);
        writer.write_u8(b0);

        if let Some(pid) = self.picture_id {
            match pid {
                Vp9PictureId::SevenBit(id) => writer.write_u8(id.get()),
                Vp9PictureId::FifteenBit(id) => {
                    let raw = id.get();
                    writer.write_u8(0x80 | ((raw >> 8) as u8 & 0x7F));
                    writer.write_u8((raw & 0xFF) as u8);
                }
            }
        }

        match &self.reference_mode {
            Vp9ReferenceMode::NonFlexible { layer, .. } => {
                if let Some((lh, tl0)) = layer {
                    writer.write_u8(lh.to_byte());
                    writer.write_u8(*tl0);
                }
            }
            Vp9ReferenceMode::Flexible { layer, p_diffs } => {
                if let Some(lh) = layer {
                    writer.write_u8(lh.to_byte());
                }
                let slice = p_diffs.as_slice();
                for (idx, pd) in slice.iter().enumerate() {
                    let more = idx + 1 < slice.len();
                    writer.write_u8((pd.get() << 1) | (more as u8));
                }
            }
        }

        if let Some(ss) = &self.scalability_structure {
            ss.encode_ss(writer)?;
        }

        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
