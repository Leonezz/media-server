//! QuickTime sound descriptions can carry one codec configuration inside
//! a wave atom. The canonical writer emits the configuration directly.
use std::cell::OnceCell;

use wire_codec::{ByteCursor, WireInspect, WireSchema};

use super::{AlacSpecificBox, QuickTimeChannelLayout, apple};
use crate::{
    boxes::cenc::OriginalFormatBox,
    descriptors::EsdsBox,
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{decode_child_boxes_checked, finish_exact_sub},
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
    let mut seen_esds = false;
    read_children(
        c,
        FourCC::MP4A,
        |kind| {
            if kind == FourCC::ESDS && std::mem::replace(&mut seen_esds, true) {
                return Err(invalid("duplicate esds box"));
            }
            Ok(())
        },
        |kind, sub| {
            match kind {
                FourCC::MP4A => {
                    sub.u32_be(f.mp4a_reserved)?;
                }
                FourCC::ESDS => {
                    esds = Some(sub.scope(f.esds, EsdsBox::decode_wire)?);
                }
                _ => sub.advance(f.unknown_box, sub.remaining())?,
            }
            Ok(())
        },
    )?;
    esds.ok_or(Mp4FormatError::MissingRequiredBox {
        parent: FourCC::WAVE,
        child: FourCC::ESDS,
    })
}

pub(super) fn read_alac(
    c: &mut impl ByteCursor,
    chan: &OnceCell<QuickTimeChannelLayout>,
) -> Mp4FormatResult<AlacSpecificBox> {
    let f = &Wave::F;
    let mut alac = None;
    let mut seen_alac = false;
    read_children(
        c,
        FourCC::ALAC,
        |kind| match kind {
            FourCC::ALAC if std::mem::replace(&mut seen_alac, true) => {
                Err(invalid("duplicate alac box"))
            }
            FourCC::CHAN if chan.get().is_some() => Err(apple::duplicate_layout()),
            FourCC::WAVE => Err(invalid("nested wave atom")),
            _ => Ok(()),
        },
        |kind, sub| {
            match kind {
                FourCC::ALAC => {
                    alac = Some(sub.scope(f.alac, AlacSpecificBox::decode_wire)?);
                }
                FourCC::CHAN => {
                    chan.set(sub.scope(f.chan, QuickTimeChannelLayout::decode_wire)?)
                        .map_err(|_| apple::duplicate_layout())?;
                }
                _ => sub.advance(f.unknown_box, sub.remaining())?,
            }
            Ok(())
        },
    )?;
    alac.ok_or(Mp4FormatError::MissingRequiredBox {
        parent: FourCC::WAVE,
        child: FourCC::ALAC,
    })
}

fn read_children<C: ByteCursor>(
    c: &mut C,
    format: FourCC,
    mut check: impl FnMut(FourCC) -> Mp4FormatResult<()>,
    mut read: impl FnMut(FourCC, &mut C::Sub) -> Mp4FormatResult<()>,
) -> Mp4FormatResult<()> {
    let f = &Wave::F;
    let mut declared = false;
    let mut ended = false;
    decode_child_boxes_checked(
        c,
        f.child_box,
        f.box_header,
        f.box_payload,
        0,
        |kind| {
            if ended {
                return Err(invalid(
                    "unexpected child after sound description terminator",
                ));
            }
            match kind {
                FourCC::FRMA if std::mem::replace(&mut declared, true) => {
                    return Err(invalid("duplicate or inconsistent audio format"));
                }
                t if t.0 == [0; 4] => ended = true,
                t => check(t)?,
            }
            Ok(())
        },
        |hdr, sub, _| {
            match hdr.box_type {
                FourCC::FRMA => {
                    let frma = sub.scope(f.frma, OriginalFormatBox::decode_wire)?;
                    if frma.data_format != format {
                        return Err(invalid("duplicate or inconsistent audio format"));
                    }
                }
                t if t.0 == [0; 4] => {}
                t => read(t, sub)?,
            }
            finish_exact_sub(sub)
        },
    )
}

fn invalid(reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::WAVE,
        field: "sound_description",
        reason: reason.into(),
    }
}
