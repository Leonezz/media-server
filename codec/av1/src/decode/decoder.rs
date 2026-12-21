//! A sequence has one frame assembly and one entropy history. The syntax
//! reader commits after the last tile group. The pixel decoder uses that
//! same transition but defers the commit until reconstruction, filtering
//! and any requested display have succeeded.

use std::sync::Arc;

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecodeWith, WireInspectWith,
};

use super::{
    Frame, filters,
    inspect::{Capture, Inspection, Samples},
    reconstruct,
    tiles::{FrameContext, History, Tile, TileError},
};
use crate::{
    errors::Av1CodecError,
    frame::Av1FrameType,
    headers::{
        FrameHeader, FrameSyntax, HeaderContext, frame_header_content, read_tile_group,
        validate_header_copy,
    },
    obu::{Av1Obu, Av1ObuExtensionHeader, Av1ObuHeader, Av1ObuType},
    seq::{Av1BitDepth, Av1ColorConfig, Av1Profile, Av1SequenceHeader},
};

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("AV1 framing: {0}")]
    Wire(#[from] WireCodecError),
    #[error("AV1 syntax: {0}")]
    Header(#[from] Av1CodecError),
    #[error("AV1 tile data: {0}")]
    Tile(#[from] TileError),
    #[error("AV1 reconstruction supports Main profile, 4:2:0 at 8 or 10 bits")]
    Unsupported,
    #[error("AV1 picture assembly: {0}")]
    Assembly(&'static str),
}

type Result<T> = std::result::Result<T, DecodeError>;

pub struct Decoder {
    syntax: SyntaxReader,
    references: [Option<Arc<Frame>>; 8],
}

/// Retain only the reference data required to read subsequent headers
/// and arithmetic symbols. Does not allocate or reconstruct pixel planes.
pub struct SyntaxReader {
    sequence: Av1SequenceHeader,
    slots: [Option<Arc<Stored>>; 8],
    previous_frame_id: Option<u16>,
    pending: Option<Box<Assembly>>,
}

struct Stored {
    header: Arc<FrameHeader>,
    history: History,
}

struct Assembly {
    original: Bytes,
    header: Arc<FrameHeader>,
    layer: Option<Av1ObuExtensionHeader>,
    context: FrameContext,
    tiles: Vec<Tile>,
    groups: usize,
}

enum Step {
    Existing(u8),
    Frame(Box<Assembly>),
}

pub struct SyntaxRequest<'a, 'b> {
    pub reader: &'a mut SyntaxReader,
    pub cancelled: &'b mut dyn FnMut() -> bool,
}

/// A separate frame header or a non-final tile group advances the reader
/// without completing a picture. Redisplay consumes no new tile symbols.
pub struct ParsedObu {
    pub picture: Option<PictureSyntax>,
}

pub struct PictureSyntax {
    pub header: Arc<FrameHeader>,
    pub tiles: Vec<Tile>,
    pub redisplay: Option<u8>,
    pub refresh: u8,
    pub invalidated: u8,
}

pub struct ObuRequest<'a, 'b> {
    pub decoder: &'a mut Decoder,
    pub capture: Capture,
    pub render: bool,
    pub cancelled: &'b mut dyn FnMut() -> bool,
}

/// A complete, externally delimited picture OBU. A separate frame header
/// or a non-final tile group has no completed picture yet.
pub struct DecodedObu {
    pub picture: Option<Unit>,
}

pub struct Unit {
    pub color: Av1ColorConfig,
    pub header: Arc<FrameHeader>,
    pub reference: Arc<Frame>,
    pub display: Option<Arc<Frame>>,
    pub redisplay: Option<u8>,
    pub refresh: u8,
    pub invalidated: u8,
    pub used: u8,
    pub inspection: Option<Inspection>,
}

impl Decoder {
    pub fn supports(sequence: &Av1SequenceHeader) -> bool {
        let color = sequence.color_config;
        sequence.seq_profile == Av1Profile::Main
            && !color.mono_chrome
            && color.subsampling_x
            && color.subsampling_y
            && color.bit_depth != Av1BitDepth::Bit12
    }

    pub fn new(sequence: Av1SequenceHeader) -> Result<Self> {
        if !Self::supports(&sequence) {
            return Err(DecodeError::Unsupported);
        }
        Ok(Self {
            syntax: SyntaxReader::new(sequence),
            references: std::array::from_fn(|_| None),
        })
    }

    pub fn sequence(&self) -> &Av1SequenceHeader {
        &self.syntax.sequence
    }
}

fn update_slots<T: Clone>(slots: &mut [Option<T>; 8], refresh: u8, invalidated: u8, value: T) {
    for (i, slot) in slots.iter_mut().enumerate() {
        if refresh & (1 << i) != 0 {
            *slot = Some(value.clone());
        } else if invalidated & (1 << i) != 0 {
            *slot = None;
        }
    }
}

impl SyntaxReader {
    pub fn new(sequence: Av1SequenceHeader) -> Self {
        Self {
            sequence,
            slots: std::array::from_fn(|_| None),
            previous_frame_id: None,
            pending: None,
        }
    }

    fn header_context(&self, obu: Av1ObuHeader) -> HeaderContext<'_> {
        HeaderContext {
            sequence: &self.sequence,
            previous_frame_id: self.previous_frame_id,
            obu_type: obu.obu_type,
            extension: obu.extension,
            references: self
                .slots
                .each_ref()
                .map(|s| s.as_ref().map(|r| r.header.as_ref())),
        }
    }

    fn parse<C: ByteCursor>(
        &mut self,
        obu: Av1ObuHeader,
        c: &mut C,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Step> {
        let in_frame = obu.obu_type == Av1ObuType::Frame;
        let payload_size = c.remaining();
        let mut frame = match obu.obu_type {
            Av1ObuType::TileGroup | Av1ObuType::RedundantFrameHeader => {
                let pending = self
                    .pending
                    .take()
                    .ok_or(DecodeError::Assembly("continuation without a frame header"))?;
                if pending.layer != obu.extension {
                    return Err(DecodeError::Assembly(
                        "continuation and frame header layers differ",
                    ));
                }
                if obu.obu_type == Av1ObuType::RedundantFrameHeader {
                    // §6.8.1. Read the copy with the same syntax and references
                    // for Inspect. Identity is checked against the original
                    // OBU bytes below, including any bits not stored in fields.
                    let ctx = HeaderContext {
                        obu_type: Av1ObuType::FrameHeader,
                        ..self.header_context(obu)
                    };
                    FrameSyntax::decode_wire_with(c, ctx)?;
                    return Ok(Step::Frame(pending));
                }
                pending
            }
            Av1ObuType::Frame | Av1ObuType::FrameHeader => {
                if self.pending.is_some() {
                    return Err(DecodeError::Assembly(
                        "frame starts before the previous frame is complete",
                    ));
                }
                let ctx = self.header_context(obu);
                let header = match FrameSyntax::decode_wire_with(c, ctx)? {
                    FrameSyntax::ShowExisting { slot, .. } => return Ok(Step::Existing(slot)),
                    FrameSyntax::Coded(header) => Arc::<FrameHeader>::from(header),
                };
                Frame::check_dimensions(header.upscaled_width, header.height)?;
                let histories = std::array::from_fn(|i| {
                    self.slots[i]
                        .as_ref()
                        .filter(|_| header.invalidated_slots & (1 << i) == 0)
                        .map(|s| &s.history)
                });
                let context = FrameContext::new(&self.sequence, &header, histories)?;
                let pending = Box::new(Assembly {
                    original: Bytes::new(),
                    header,
                    layer: obu.extension,
                    context,
                    tiles: Vec::new(),
                    groups: 0,
                });
                if !in_frame {
                    return Ok(Step::Frame(pending));
                }
                pending
            }
            _ => {
                return Err(DecodeError::Assembly("expected an AV1 picture OBU"));
            }
        };
        let payload_offset = payload_size - c.remaining();
        let next = read_tile_group(
            c,
            &frame.header,
            frame.tiles.len(),
            in_frame,
            |mut bounds, bytes, trace| {
                // The tile range starts at the OBU payload, including the frame
                // header for a combined OBU. Wire coordinates stay with the cursor.
                bounds.range.start += payload_offset;
                bounds.range.end += payload_offset;
                let tile =
                    frame
                        .context
                        .read_tile(&bounds, frame.groups, &bytes, trace, cancelled)?;
                frame.tiles.push(tile);
                Ok::<(), DecodeError>(())
            },
        )?;
        debug_assert_eq!(next, frame.tiles.len());
        frame.groups += 1;
        Ok(Step::Frame(frame))
    }

    /// Keep the reference update transactional even when the caller needs
    /// a fallible pixel reconstruction before the frame can be published.
    fn read<C: ByteCursor, T>(
        &mut self,
        c: &mut C,
        cancelled: &mut dyn FnMut() -> bool,
        finish: impl FnOnce(&Av1SequenceHeader, PictureSyntax, &mut dyn FnMut() -> bool) -> Result<T>,
    ) -> Result<Option<T>> {
        let result = (|| {
            if cancelled() {
                return Err(TileError::Cancelled.into());
            }
            let (obu, mut step) =
                Av1Obu::decode_with_payload(c, |obu, p| self.parse(obu, p, cancelled))?;
            // The state transition owns exactly one indexed OBU. Check the
            // outer extent before committing its reference refresh.
            if c.has_remaining() {
                return Err(WireCodecError::TrailingBytes(c.remaining()).into());
            }
            if let Step::Frame(frame) = &mut step {
                match obu.header.obu_type {
                    Av1ObuType::FrameHeader => {
                        // Only the bounded header must survive until the last
                        // tile. Avoid pinning the source record or its padding.
                        frame.original =
                            Bytes::copy_from_slice(frame_header_content(&obu.payload)?);
                    }
                    Av1ObuType::RedundantFrameHeader => {
                        validate_header_copy(&frame.original, &obu.payload)?
                    }
                    _ => {}
                }
            }
            if cancelled() {
                return Err(TileError::Cancelled.into());
            }
            let (picture, stored) = match step {
                Step::Existing(slot) => {
                    let r = self.slots[usize::from(slot)]
                        .as_ref()
                        .ok_or(DecodeError::Assembly("empty display slot"))?;
                    let key = r.header.kind == Av1FrameType::Key;
                    let stored = if key {
                        // A hidden key frame may be shown exactly once.
                        let mut header = (*r.header).clone();
                        header.showable_frame = false;
                        Arc::new(Stored {
                            header: Arc::new(header),
                            history: r.history.clone(),
                        })
                    } else {
                        r.clone()
                    };
                    (
                        PictureSyntax {
                            header: r.header.clone(),
                            tiles: Vec::new(),
                            redisplay: Some(slot),
                            refresh: if key { 0xff } else { 0 },
                            invalidated: 0,
                        },
                        stored,
                    )
                }
                Step::Frame(frame) => {
                    if frame.tiles.len() != frame.header.tile_info.count() {
                        self.pending = Some(frame);
                        return Ok(None);
                    }
                    let Assembly {
                        header,
                        context,
                        tiles,
                        ..
                    } = *frame;
                    let stored = Arc::new(Stored {
                        header: header.clone(),
                        history: context.finish(),
                    });
                    (
                        PictureSyntax {
                            refresh: header.refresh_frame_flags,
                            invalidated: header.invalidated_slots,
                            header,
                            tiles,
                            redisplay: None,
                        },
                        stored,
                    )
                }
            };
            let (refresh, invalidated) = (picture.refresh, picture.invalidated);
            // §7.21 reloads current_frame_id only for a redisplayed key.
            let load_id = picture.redisplay.is_none() || picture.header.kind == Av1FrameType::Key;
            let value = finish(&self.sequence, picture, cancelled)?;
            if cancelled() {
                return Err(TileError::Cancelled.into());
            }
            if load_id {
                self.previous_frame_id = stored.header.current_frame_id;
            }
            update_slots(&mut self.slots, refresh, invalidated, stored);
            Ok(Some(value))
        })();
        if result.is_err() {
            self.pending = None;
        }
        result
    }
}

impl WireDecodeWith<SyntaxRequest<'_, '_>> for ParsedObu {
    type Error = DecodeError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: SyntaxRequest<'_, '_>,
    ) -> Result<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<SyntaxRequest<'_, '_>> for ParsedObu {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Av1Obu::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: SyntaxRequest<'_, '_>) -> Result<Self> {
        let picture = ctx
            .reader
            .read(c, ctx.cancelled, |_, picture, _| Ok(picture))?;
        Ok(Self { picture })
    }
}

fn reconstruct_picture(
    seq: &Av1SequenceHeader,
    slots: &[Option<Arc<Frame>>; 8],
    picture: PictureSyntax,
    capture: Capture,
    render: bool,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Unit> {
    let PictureSyntax {
        header,
        tiles,
        redisplay,
        refresh,
        invalidated,
    } = picture;
    let (reference, used, inspection) = if let Some(slot) = redisplay {
        let reference = slots[usize::from(slot)]
            .clone()
            .ok_or(DecodeError::Assembly("missing display pixels"))?;
        (reference, 0, None)
    } else {
        let references = std::array::from_fn(|i| {
            slots[i]
                .as_ref()
                .filter(|_| invalidated & (1 << i) == 0)
                .cloned()
        });
        let reconstructed =
            reconstruct::picture(seq, &header, &tiles, &references, capture, cancelled)?;
        let before = reconstructed
            .recording
            .as_ref()
            .map(|_| reconstructed.frame.clone());
        let (reference, stages) = filters::apply(
            seq,
            &header,
            &tiles,
            reconstructed.frame,
            before.is_some(),
            cancelled,
        )?;
        let inspection = (capture != Capture::Off).then(|| {
            let samples = before
                .zip(reconstructed.recording)
                .map(|(before, reconstruction)| Samples {
                    before,
                    stages,
                    references,
                    reconstruction,
                });
            Inspection::new(
                seq.tools.use_128x128_superblock,
                header.width,
                header.height,
                tiles,
                samples,
            )
        });
        (reference, reconstructed.used, inspection)
    };
    let display = if render && (redisplay.is_some() || header.show_frame) {
        Some(filters::display(seq, &header, &reference, cancelled)?)
    } else {
        None
    };
    Ok(Unit {
        color: seq.color_config,
        header,
        reference,
        display,
        redisplay,
        refresh,
        invalidated,
        used,
        inspection,
    })
}

impl WireDecodeWith<ObuRequest<'_, '_>> for DecodedObu {
    type Error = DecodeError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: ObuRequest<'_, '_>,
    ) -> Result<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<ObuRequest<'_, '_>> for DecodedObu {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Av1Obu::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: ObuRequest<'_, '_>) -> Result<Self> {
        let ObuRequest {
            decoder,
            capture,
            render,
            cancelled,
        } = ctx;
        let picture = decoder.syntax.read(c, cancelled, |seq, picture, stop| {
            reconstruct_picture(seq, &decoder.references, picture, capture, render, stop)
        })?;
        if let Some(unit) = &picture {
            update_slots(
                &mut decoder.references,
                unit.refresh,
                unit.invalidated,
                unit.reference.clone(),
            );
        }
        Ok(Self { picture })
    }
}
