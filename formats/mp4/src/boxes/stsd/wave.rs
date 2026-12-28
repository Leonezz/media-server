//! QuickTime sound descriptions can carry one codec configuration inside
//! a wave atom. The canonical writer emits the configuration directly.
use wire_codec::{ByteCursor, WireInspect, WireSchema};

use super::{AlacSpecificBox, QuickTimeChannelLayout, apple};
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
#[wire_scope(alac, direct_only, spec=media_standards::ALAC_COOKIE, doc="Apple Lossless specific information.")]
#[wire_scope(chan, doc = "Core Audio channel layout in the wave extension.")]
#[wire_transient(mp4a_reserved, direct_only, spec = media_standards::FFMPEG_MOVENC_8, doc = "Reserved 32-bit word written as zero in the QuickTime mp4a child atom.")]
#[wire_transient(
    unknown_box,
    doc = "Payload of an additional sound format extension atom."
)]
struct Wave {}

pub(super) fn read_mp4a(c: &mut impl ByteCursor) -> Mp4FormatResult<EsdsBox> {
    let f = &Wave::F;
    let mut esds = None;
    read_children(c, FourCC::MP4A, |kind, sub| {
        match kind {
            FourCC::MP4A => {
                sub.u32_be(f.mp4a_reserved)?;
            }
            FourCC::ESDS => {
                if esds.is_some() {
                    return Err(invalid("duplicate esds box"));
                }
                esds = Some(sub.scope(f.esds, EsdsBox::decode_wire)?);
            }
            _ => sub.advance(f.unknown_box, sub.remaining())?,
        }
        Ok(())
    })?;
    esds.ok_or(Mp4FormatError::MissingRequiredBox {
        parent: FourCC::WAVE,
        child: FourCC::ESDS,
    })
}

pub(super) fn read_alac(
    c: &mut impl ByteCursor,
    chan: &mut Option<QuickTimeChannelLayout>,
) -> Mp4FormatResult<AlacSpecificBox> {
    let f = &Wave::F;
    let mut alac = None;
    read_children(c, FourCC::ALAC, |kind, sub| {
        match kind {
            FourCC::ALAC => {
                if alac.is_some() {
                    return Err(invalid("duplicate alac box"));
                }
                alac = Some(sub.scope(f.alac, AlacSpecificBox::decode_wire)?);
            }
            FourCC::CHAN => {
                if chan.is_some() {
                    return Err(apple::duplicate_layout());
                }
                *chan = Some(sub.scope(f.chan, QuickTimeChannelLayout::decode_wire)?);
            }
            FourCC::WAVE => return Err(invalid("nested wave atom")),
            _ => sub.advance(f.unknown_box, sub.remaining())?,
        }
        Ok(())
    })?;
    alac.ok_or(Mp4FormatError::MissingRequiredBox {
        parent: FourCC::WAVE,
        child: FourCC::ALAC,
    })
}

fn read_children<C: ByteCursor>(
    c: &mut C,
    format: FourCC,
    mut read: impl FnMut(FourCC, &mut C::Sub) -> Mp4FormatResult<()>,
) -> Mp4FormatResult<()> {
    let f = &Wave::F;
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
                if declared || frma.data_format != format {
                    return Err(invalid("duplicate or inconsistent audio format"));
                }
                declared = true;
            }
            t if t.0 == [0; 4] => ended = true,
            t => read(t, sub)?,
        }
        finish_exact_sub(sub)
    })
}

fn invalid(reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::WAVE,
        field: "sound_description",
        reason: reason.into(),
    }
}
