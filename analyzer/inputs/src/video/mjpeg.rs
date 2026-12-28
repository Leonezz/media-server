//! One complete JPEG interchange image per sample. The container owns
//! the boundary even when EOI is absent or followed by another picture.
use codec_jpeg::JpegImage;
use wire_codec::{WireDecode, WireInspect};

use super::*;
use crate::{
    codecs,
    ingest::presentation::{IntraVideo, Producers},
    targets as t, units as u,
};

pub(super) const MJPEG: Binding = Binding {
    codec: codecs::MJPEG,
    common: None,
    install: install::<Producers<IntraVideo>>,
    create: create::<Reader>,
    limit: Some(|_| None),
    configuration: None,
    syntax: &[Syntax::new(
        t::JPEG_IMAGE,
        "JPEG",
        RecordRole::Video,
        |raw, _| inspect(raw),
    )],
    unit: |kind| {
        (kind == u::JPEG_IMAGE).then_some(UnitProfile {
            badge: "JPEG",
            role: UnitRole::Video,
        })
    },
    roots: &["sample_data", "jpeg_image"],
    sample: |raw, _, _| inspect(raw),
    contextual: |root, node, _| {
        (root.desc == JpegImage::SCHEMA.root.descriptor()
            && node.desc == JpegImage::F.codestream.descriptor())
        .then_some(u::JPEG_IMAGE)
    },
    mount: None,
};

fn inspect(raw: Bytes) -> Trace {
    trace(JpegImage::inspect_bytes(raw))
}

#[derive(Debug, Default)]
struct Reader;

impl AccessUnits for Reader {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        packet.append(u::JPEG_IMAGE, t::JPEG_IMAGE, "JPEG");
        match JpegImage::decode_exact(packet.bytes) {
            Ok(image) => {
                let (width, height) = image.dimensions();
                Outcome {
                    dimensions: Some((width.into(), height.into())),
                    ..Outcome::new(FrameKind::VideoKey, false)
                }
            }
            Err(_) => Outcome::new(FrameKind::VideoDelta, true),
        }
    }
}

/// The file adapter owns the exact sample extent. A differently framed or
/// split record cannot be submitted as a single JPEG image.
pub fn indexed_jpeg_unit(
    session: &crate::AnalysisSession,
    id: crate::FrameId,
) -> Option<&crate::SubUnit> {
    let frame = session.frame(id)?;
    let units = session.sub_units_of(id);
    let [unit] = units.as_slice() else {
        return None;
    };
    (frame.codec == codecs::MJPEG
        && unit.frame_id == id
        && unit.kind == u::JPEG_IMAGE
        && unit.inspect_target == t::JPEG_IMAGE
        && unit.byte_range == frame.payload_range)
        .then_some(*unit)
}

/// Only inspect the indexed extent. Never search adjacent records for
/// missing tables or EOI when determining colour or preview eligibility.
pub fn indexed_jpeg_image(
    session: &crate::AnalysisSession,
    id: crate::FrameId,
) -> Option<JpegImage> {
    let unit = indexed_jpeg_unit(session, id)?;
    let bytes = session.source.slice_bytes(unit.byte_range.clone()).ok()?;
    JpegImage::decode_exact(bytes).ok()
}
