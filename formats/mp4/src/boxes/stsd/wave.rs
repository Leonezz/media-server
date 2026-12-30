//! QuickTime v1 audio descriptions can carry the MPEG-4 descriptor
//! inside a single wave atom. The canonical ISO writer emits esds directly.
use wire_codec::{ByteCursor, WireInspect, WireSchema};

use crate::{
    boxes::cenc::OriginalFormatBox,
    descriptors::EsdsBox,
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{decode_child_boxes, finish_exact_sub},
};

#[derive(WireSchema)]
#[wire(spec = media_standards::QTFF)]
#[wire(name = "wave")]
#[wire_scope(
    child_box,
    doc = "One audio format extension atom, including an optional empty type-zero end marker."
)]
#[wire_scope(
    box_header,
    doc = "Size and type of an atom in the sound description extension."
)]
#[wire_scope(box_payload, doc = "Data bytes bounded by the child atom size.")]
#[wire_scope(
    frma,
    doc = "Original audio compression format identified by its four-character code."
)]
#[wire_scope(
    esds,
    doc = "MPEG-4 elementary stream descriptor carrying the decoder configuration."
)]
#[wire_transient(mp4a_reserved, domain = Reserved, direct_only, spec = media_standards::FFMPEG_MOVENC_8, doc = "Reserved 32-bit word written as zero in the QuickTime mp4a child atom.")]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Payload of an additional sound format extension atom."
)]
struct Wave {}

pub(super) fn read_mp4a(c: &mut impl ByteCursor) -> Mp4FormatResult<EsdsBox> {
    let f = &Wave::F;
    let mut esds = None;
    let mut declared = false;
    let mut ended = false;
    decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
        if ended {
            return Err(invalid(
                "unexpected child after sound description terminator",
            ));
        }
        match hdr.box_type {
            FourCC::FRMA => {
                let frma = sub.scope(f.frma, OriginalFormatBox::decode_wire)?;
                if declared || frma.data_format != FourCC::MP4A {
                    return Err(invalid("duplicate or inconsistent audio format"));
                }
                declared = true;
            }
            FourCC::MP4A => {
                sub.u32_be(f.mp4a_reserved)?;
            }
            FourCC::ESDS => {
                if esds.is_some() {
                    return Err(invalid("duplicate esds box"));
                }
                esds = Some(sub.scope(f.esds, EsdsBox::decode_wire)?);
            }
            t if t.0 == [0; 4] => {
                ended = true;
            }
            _ => sub.advance(f.unknown_box, sub.remaining())?,
        }
        finish_exact_sub(sub)
    })?;
    esds.ok_or(Mp4FormatError::MissingRequiredBox {
        parent: FourCC::WAVE,
        child: FourCC::ESDS,
    })
}

fn invalid(reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::WAVE,
        field: "sound_description",
        reason: reason.into(),
    }
}
