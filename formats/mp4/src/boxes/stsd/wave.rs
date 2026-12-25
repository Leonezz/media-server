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
#[wire(name = "wave")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_scope(frma)]
#[wire_scope(esds)]
#[wire_transient(mp4a_reserved)]
#[wire_transient(unknown_box)]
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
