//! Group and picture timing, picture structure and coding tools.
use super::codes::{FCode, PictureStructure, PictureType};
use crate::{VideoError, VideoResult, error::invalid, start::literal};
use wire_codec::{BitCursor, FieldSpec, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="Table 6-11",semantics="6.3.8")]
#[wire_transient(marker_bit, doc = "Fixed separator between minutes and seconds.")]
pub struct TimeCode {
    /// Whether selected frame numbers are skipped in the time code.
    pub drop_frame_flag: bool,
    /// Hour of the time code, from 0 to 23.
    pub time_code_hours: u8,
    /// Minute within the hour, from 0 to 59.
    pub time_code_minutes: u8,
    /// Second within the minute, from 0 to 59.
    pub time_code_seconds: u8,
    /// Picture number within the second, from 0 to 59.
    pub time_code_pictures: u8,
}

fn bounded(
    b: &mut impl BitCursor,
    field: FieldSpec,
    width: u32,
    end: u8,
    name: &'static str,
) -> VideoResult<u8> {
    b.try_map_bits(field, width, |n| {
        if n < u64::from(end) {
            Ok(n as u8)
        } else {
            Err(invalid(name, n))
        }
    })
}

impl TimeCode {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let drop_frame_flag = b.bit(f.drop_frame_flag)?;
        let time_code_hours = bounded(b, f.time_code_hours, 5, 24, "time_code_hours")?;
        let time_code_minutes = bounded(b, f.time_code_minutes, 6, 60, "time_code_minutes")?;
        literal(b, f.marker_bit, 1, 1, "marker_bit")?;
        Ok(Self {
            drop_frame_flag,
            time_code_hours,
            time_code_minutes,
            time_code_seconds: bounded(b, f.time_code_seconds, 6, 60, "time_code_seconds")?,
            time_code_pictures: bounded(b, f.time_code_pictures, 6, 60, "time_code_pictures")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2.6",semantics="6.3.8")]
pub struct GroupHeader {
    /// Time code of the first picture with temporal reference zero.
    pub time_code: TimeCode,
    /// Leading B pictures can be reconstructed within this group.
    pub closed_gop: bool,
    /// An edit may have removed references for leading B pictures.
    pub broken_link: bool,
}

impl GroupHeader {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            time_code: b.scope(f.time_code, TimeCode::read)?,
            closed_gop: b.bit(f.closed_gop)?,
            broken_link: b.bit(f.broken_link)?,
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.3",semantics="6.3.9")]
#[wire_transient(
    full_pel_forward_vector,
    doc = "MPEG-1 compatibility flag fixed to zero for P and B pictures."
)]
#[wire_transient(forward_f_code, doc = "Fixed to 111 for P and B pictures.")]
#[wire_transient(
    full_pel_backward_vector,
    doc = "MPEG-1 compatibility flag fixed to zero for B pictures."
)]
#[wire_transient(backward_f_code, doc = "Fixed to 111 for B pictures.")]
#[wire_transient(
    extra_bit_picture,
    doc = "Another eight information bits follow when set."
)]
#[wire_scope(extra, doc = "One extra information octet.")]
pub struct PictureHeader {
    /// Ten-bit display-order reference, shared by paired fields.
    pub temporal_reference: u16,
    /// Intra, forward-predicted or bidirectionally predicted picture.
    #[wire(values = PictureType)]
    pub picture_coding_type: PictureType,
    /// Delay from picture start to removal from the VBV, in 90 kHz ticks or all ones.
    pub vbv_delay: u16,
    /// Extension octets in transmission order, excluding continuation bits.
    pub extra_information_picture: Vec<u8>,
}

impl std::fmt::Debug for PictureHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PictureHeader")
            .field("temporal_reference", &self.temporal_reference)
            .field("picture_coding_type", &self.picture_coding_type)
            .field("vbv_delay", &self.vbv_delay)
            .field("extra_bytes", &self.extra_information_picture.len())
            .finish()
    }
}

impl PictureHeader {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        const MAX_EXTRA: usize = 4096;
        let f = Self::F;
        let temporal_reference = b.bits(f.temporal_reference, 10)? as u16;
        let picture_coding_type =
            b.try_map_bits(f.picture_coding_type, PictureType::BITS, |v| {
                PictureType::try_from(v as u8)
            })?;
        let vbv_delay = b.bits(f.vbv_delay, 16)? as u16;
        if matches!(
            picture_coding_type,
            PictureType::Predictive | PictureType::Bidirectional
        ) {
            literal(
                b,
                f.full_pel_forward_vector,
                1,
                0,
                "full_pel_forward_vector",
            )?;
            literal(b, f.forward_f_code, 3, 7, "forward_f_code")?;
        }
        if picture_coding_type == PictureType::Bidirectional {
            literal(
                b,
                f.full_pel_backward_vector,
                1,
                0,
                "full_pel_backward_vector",
            )?;
            literal(b, f.backward_f_code, 3, 7, "backward_f_code")?;
        }
        let mut extra_information_picture = Vec::new();
        while b.bit(f.extra_bit_picture)? {
            let i = extra_information_picture.len();
            if i == MAX_EXTRA {
                return Err(VideoError::Limit {
                    resource: "picture information bytes",
                    limit: MAX_EXTRA,
                });
            }
            let byte = b.scope_indexed(f.extra, i as u32, |b| {
                b.bits(f.extra_information_picture, 8)
            })?;
            extra_information_picture.push(byte as u8);
        }
        Ok(Self {
            temporal_reference,
            picture_coding_type,
            vbv_delay,
            extra_information_picture,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.3.1",semantics="6.3.10")]
pub struct CompositeDisplay {
    /// Vertical axis phase of the composite signal.
    pub v_axis: bool,
    /// Field position in the colour framing sequence.
    pub field_sequence: u8,
    /// Subcarrier phase flag.
    pub sub_carrier: bool,
    /// Colour burst amplitude code.
    pub burst_amplitude: u8,
    /// Phase code for the composite subcarrier.
    pub sub_carrier_phase: u8,
}

impl CompositeDisplay {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            v_axis: b.bit(f.v_axis)?,
            field_sequence: b.bits(f.field_sequence, 3)? as u8,
            sub_carrier: b.bit(f.sub_carrier)?,
            burst_amplitude: b.bits(f.burst_amplitude, 7)? as u8,
            sub_carrier_phase: b.bits(f.sub_carrier_phase, 8)? as u8,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.3.1",semantics="6.3.10")]
#[wire_transient(
    composite_display_flag,
    doc = "Presence of composite display parameters."
)]
#[wire_scope(direction, doc = "Motion direction, forward then backward.")]
#[wire_scope(axis, doc = "Component, horizontal then vertical.")]
pub struct PictureCoding {
    /// Motion-vector range exponent by prediction direction and axis.
    #[wire(values = FCode)]
    pub f_code: [[FCode; 2]; 2],
    /// Additional intra DC precision above eight bits.
    pub intra_dc_precision: u8,
    /// Frame, top-field or bottom-field picture.
    #[wire(values = PictureStructure)]
    pub picture_structure: PictureStructure,
    /// Field display order, or repeat count for a progressive sequence.
    pub top_field_first: bool,
    /// Restricts frame pictures to frame prediction and frame DCT.
    pub frame_pred_frame_dct: bool,
    /// Intra macroblocks carry motion vectors for concealment.
    pub concealment_motion_vectors: bool,
    /// Selects the non-linear quantiser scale table when set.
    pub q_scale_type: bool,
    /// Selects the alternate intra DCT coefficient VLC table.
    pub intra_vlc_format: bool,
    /// Selects alternate scan order for transform coefficients.
    pub alternate_scan: bool,
    /// Signals repeated display of the first field or frame.
    pub repeat_first_field: bool,
    /// Vertical chroma sample arrangement in 4:2:0 pictures.
    pub chroma_420_type: bool,
    /// The two fields of this frame represent the same instant.
    pub progressive_frame: bool,
    /// Additional composite video display parameters, if present.
    pub composite_display: Option<CompositeDisplay>,
}

impl PictureCoding {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let mut f_code = [[FCode::Unused; 2]; 2];
        for (direction, codes) in f_code.iter_mut().enumerate() {
            b.scope_indexed(f.direction, direction as u32, |b| {
                for (axis, code) in codes.iter_mut().enumerate() {
                    *code = b.scope_indexed(f.axis, axis as u32, |b| {
                        b.try_map_bits(f.f_code, FCode::BITS, |v| FCode::try_from(v as u8))
                    })?;
                }
                Ok::<_, VideoError>(())
            })?;
        }
        Ok(Self {
            f_code,
            intra_dc_precision: b.bits(f.intra_dc_precision, 2)? as u8,
            picture_structure: b.try_map_bits(
                f.picture_structure,
                PictureStructure::BITS,
                |v| PictureStructure::try_from(v as u8),
            )?,
            top_field_first: b.bit(f.top_field_first)?,
            frame_pred_frame_dct: b.bit(f.frame_pred_frame_dct)?,
            concealment_motion_vectors: b.bit(f.concealment_motion_vectors)?,
            q_scale_type: b.bit(f.q_scale_type)?,
            intra_vlc_format: b.bit(f.intra_vlc_format)?,
            alternate_scan: b.bit(f.alternate_scan)?,
            repeat_first_field: b.bit(f.repeat_first_field)?,
            chroma_420_type: b.bit(f.chroma_420_type)?,
            progressive_frame: b.bit(f.progressive_frame)?,
            composite_display: if b.bit(f.composite_display_flag)? {
                Some(b.scope(f.composite_display, CompositeDisplay::read)?)
            } else {
                None
            },
        })
    }
}
