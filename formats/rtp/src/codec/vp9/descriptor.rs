//! RFC 9628 §4.2 VP9 RTP Payload Descriptor (Non-Flexible & Flexible Modes + §4.2.1 Scalability Structure).

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::errors::RtpError;

/// RFC 9628 §4.2 `PictureID` (`7-bit` when `M = 0`, `15-bit` when `M = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9PictureId {
    SevenBit(u8),
    FifteenBit(u16),
}

impl Vp9PictureId {
    pub fn try_seven_bit(id: u8) -> Result<Self, RtpError> {
        if id > 0x7F {
            return Err(RtpError::Vp9SequenceFailed(format!(
                "7-bit VP9 PictureID {id} exceeds 127"
            )));
        }
        Ok(Self::SevenBit(id))
    }

    pub fn try_fifteen_bit(id: u16) -> Result<Self, RtpError> {
        if id > 0x7FFF {
            return Err(RtpError::Vp9SequenceFailed(format!(
                "15-bit VP9 PictureID {id} exceeds 32767"
            )));
        }
        Ok(Self::FifteenBit(id))
    }

    #[inline]
    pub const fn value(self) -> u16 {
        match self {
            Self::SevenBit(v) => v as u16,
            Self::FifteenBit(v) => v,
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
        if tid > 7 || sid > 7 {
            return Err(RtpError::Vp9SequenceFailed(format!(
                "VP9 layer indices out of 3-bit range: tid={tid}, sid={sid}"
            )));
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

/// Concrete RFC 9628 §4.2 Non-Flexible (`F = 0`) vs Flexible (`F = 1`) mode fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
        /// Empty (`P = 0`) for intra pictures, or `1..=3` entries (`P = 1`) for inter-predicted pictures.
        p_diffs: Vec<u8>,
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

/// Single picture-group entry inside an RFC 9628 §4.2.1 Scalability Structure (`G = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Vp9PictureGroupEntry {
    pub tid: u8,
    pub switching_up_point: bool,
    /// `0..=3` reference `P_DIFF` bytes (`R` in `0..=3`).
    pub p_diffs: Vec<u8>,
}

/// RFC 9628 §4.2.1 Scalability Structure (`SS`, present when `V = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Vp9ScalabilityStructure {
    /// `N_S` (`0..=7`), signaling `N_S + 1` spatial layers.
    pub spatial_layers_minus_1: u8,
    /// Optional `(width, height)` for each of the `N_S + 1` spatial layers (`Y = 1`).
    pub resolutions: Option<Vec<(u16, u16)>>,
    /// Optional picture group description (`G = 1`, `0..=255` entries).
    pub picture_group: Option<Vec<Vp9PictureGroupEntry>>,
}

impl Vp9ScalabilityStructure {
    pub fn validate(&self) -> Result<(), RtpError> {
        if self.spatial_layers_minus_1 > 7 {
            return Err(RtpError::Vp9SequenceFailed(format!(
                "VP9 SS N_S {} exceeds 3-bit limit 7",
                self.spatial_layers_minus_1
            )));
        }
        if let Some(res) = &self.resolutions {
            let expected = (self.spatial_layers_minus_1 as usize) + 1;
            if res.len() != expected {
                return Err(RtpError::Vp9SequenceFailed(format!(
                    "VP9 SS has {} resolutions, expected N_S + 1 = {expected}",
                    res.len()
                )));
            }
        }
        if let Some(pg) = &self.picture_group {
            if pg.len() > 255 {
                return Err(RtpError::Vp9SequenceFailed(
                    "VP9 SS picture_group length exceeds 255".to_owned(),
                ));
            }
            for entry in pg {
                if entry.tid > 7 || entry.p_diffs.len() > 3 {
                    return Err(RtpError::Vp9SequenceFailed(
                        "VP9 SS picture_group entry tid > 7 or R > 3".to_owned(),
                    ));
                }
            }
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

    fn decode_ss<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, RtpError> {
        let hdr = reader.read_u8()?;
        let n_s = (hdr >> 5) & 0x07;
        let has_y = (hdr & 0x10) != 0;
        let has_g = (hdr & 0x08) != 0;

        let resolutions = if has_y {
            let count = (n_s as usize) + 1;
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                let w = reader.read_u16_be()?;
                let h = reader.read_u16_be()?;
                v.push((w, h));
            }
            Some(v)
        } else {
            None
        };

        let picture_group = if has_g {
            let n_g = reader.read_u8()? as usize;
            let mut pg = Vec::with_capacity(n_g);
            for _ in 0..n_g {
                let b = reader.read_u8()?;
                let tid = (b >> 5) & 0x07;
                let u = (b & 0x10) != 0;
                let r = ((b >> 2) & 0x03) as usize;
                let mut p_diffs = Vec::with_capacity(r);
                for _ in 0..r {
                    p_diffs.push(reader.read_u8()?);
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
            for &(w, h) in res {
                writer.write_u16_be(w);
                writer.write_u16_be(h);
            }
        }
        if let Some(pg) = &self.picture_group {
            writer.write_u8(pg.len() as u8);
            for entry in pg {
                let b = ((entry.tid & 0x07) << 5)
                    | ((entry.switching_up_point as u8) << 4)
                    | (((entry.p_diffs.len() as u8) & 0x03) << 2);
                writer.write_u8(b);
                for &pd in &entry.p_diffs {
                    writer.write_u8(pd);
                }
            }
        }
        Ok(())
    }
}

/// Normative RFC 9628 §4.2 VP9 RTP Payload Descriptor.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct Vp9PayloadDescriptor {
    /// `I`: Optional 7-bit or 15-bit PictureID.
    pub picture_id: Option<Vp9PictureId>,
    /// `P`, `L`, `F` mode & reference metadata.
    pub reference_mode: Vp9ReferenceMode,
    /// `B`: Start of a layer frame (`true` on the first RTP packet of a spatial-layer frame).
    pub start_of_frame: bool,
    /// `E`: End of a layer frame (`true` on the final RTP packet of a spatial-layer frame).
    pub end_of_frame: bool,
    /// `V`: Optional Scalability Structure (`SS`).
    pub scalability_structure: Option<Vp9ScalabilityStructure>,
    /// `Z`: Not used for inter-layer prediction (`true` when higher spatial layers do not depend on this frame).
    pub non_reference_for_upper_spatial: bool,
}

impl Vp9PayloadDescriptor {
    pub fn validate(&self) -> Result<(), RtpError> {
        if let Vp9ReferenceMode::Flexible { p_diffs, .. } = &self.reference_mode {
            if p_diffs.len() > 3 {
                return Err(RtpError::Vp9SequenceFailed(format!(
                    "RFC 9628 allows at most 3 P_DIFF fields in flexible mode, got {}",
                    p_diffs.len()
                )));
            }
            for &pd in p_diffs {
                if pd == 0 || pd > 0x7F {
                    return Err(RtpError::Vp9SequenceFailed(format!(
                        "RFC 9628 P_DIFF must be in 1..=127, got {pd}"
                    )));
                }
            }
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

impl WireDecode for Vp9PayloadDescriptor {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        if !reader.has_remaining() {
            return Err(RtpError::EmptyPayload);
        }
        let b0 = reader.read_u8()?;
        let has_i = (b0 & 0x80) != 0;
        let has_p = (b0 & 0x40) != 0;
        let has_l = (b0 & 0x20) != 0;
        let is_flexible = (b0 & 0x10) != 0;
        let start_of_frame = (b0 & 0x08) != 0;
        let end_of_frame = (b0 & 0x04) != 0;
        let has_v = (b0 & 0x02) != 0;
        let non_reference_for_upper_spatial = (b0 & 0x01) != 0;

        let picture_id = if has_i {
            let p0 = reader.read_u8()?;
            if (p0 & 0x80) != 0 {
                let p1 = reader.read_u8()?;
                Some(Vp9PictureId::FifteenBit(
                    (u16::from(p0 & 0x7F) << 8) | u16::from(p1),
                ))
            } else {
                Some(Vp9PictureId::SevenBit(p0 & 0x7F))
            }
        } else {
            None
        };

        let reference_mode = if is_flexible {
            let layer = if has_l {
                Some(Vp9LayerHeader::from_byte(reader.read_u8()?))
            } else {
                None
            };
            let mut p_diffs = Vec::new();
            if has_p {
                loop {
                    if p_diffs.len() >= 3 {
                        return Err(RtpError::Vp9SequenceFailed(
                            "RFC 9628 VP9 descriptor has more than 3 P_DIFF octets (N=1 on 3rd octet)"
                                .to_owned(),
                        ));
                    }
                    let pd_byte = reader.read_u8()?;
                    let pd = pd_byte >> 1;
                    if pd == 0 {
                        return Err(RtpError::Vp9SequenceFailed(
                            "RFC 9628 P_DIFF cannot be 0".to_owned(),
                        ));
                    }
                    p_diffs.push(pd);
                    if (pd_byte & 0x01) == 0 {
                        break;
                    }
                }
            }
            Vp9ReferenceMode::Flexible { layer, p_diffs }
        } else {
            let layer = if has_l {
                let lh = Vp9LayerHeader::from_byte(reader.read_u8()?);
                let tl0 = reader.read_u8()?;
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
            Some(Vp9ScalabilityStructure::decode_ss(reader)?)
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
                Vp9PictureId::SevenBit(id) => writer.write_u8(id & 0x7F),
                Vp9PictureId::FifteenBit(id) => {
                    writer.write_u8(0x80 | ((id >> 8) as u8 & 0x7F));
                    writer.write_u8((id & 0xFF) as u8);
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
                for (idx, &pd) in p_diffs.iter().enumerate() {
                    let more = idx + 1 < p_diffs.len();
                    writer.write_u8((pd << 1) | (more as u8));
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
