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
    limit: None,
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
    contextual: |_, _, _| None,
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
