//! Enhanced syncframe entry points. Only the window tails persist across
//! records, shared with AC-3. Plans and all reuse flags belong to one frame.
use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, FieldSpec, InspectOptions, InspectReport, StructSchema,
    WireDecodeWith, WireInspectWith, WireSchema,
};

use super::{BlockInfo, Blocks, Channel, DecodedPcm, Decoder, Pending, ordered, plan::FramePlan};
use crate::{
    Ac3Error, Eac3Feature, Eac3Frame, Eac3Packet, Eac3StreamType, EnhancedBitStreamInfo,
    IndependentSubstream,
};

/// Channel-based output of one independent or converted sync frame.
/// Object metadata stays available on the frame. No object rendering or
/// downmix is applied. Dependent substreams require separate reconstruction.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedEac3Frame {
    pub frame: Eac3Frame,
    pub samples: Vec<f32>,
    pub channels: Vec<Channel>,
    pub blocks: Vec<BlockInfo>,
}

/// Speaker order for the independent part of an EC3SpecificBox entry.
pub fn eac3_channel_layout(stream: &IndependentSubstream) -> Vec<Channel> {
    ordered(stream.acmod(), stream.lfeon, None)
}

impl DecodedEac3Frame {
    fn from_pcm(pcm: DecodedPcm<Eac3Frame>, blocks: Vec<BlockInfo>) -> Self {
        Self {
            frame: pcm.header,
            samples: pcm.samples,
            channels: pcm.channels,
            blocks,
        }
    }
}

impl Decoder {
    /// Decode exactly one Enhanced AC-3 sync frame. An MP4 sample may contain several.
    pub fn decode_eac3(&mut self, input: &[u8]) -> Result<DecodedEac3Frame, Ac3Error> {
        self.decode_record(input, DecodedEac3Frame::from_pcm)
    }

    pub fn inspect_eac3(&mut self, input: Bytes) -> InspectReport<DecodedEac3Frame, Ac3Error> {
        self.inspect_eac3_with_options(input, InspectOptions::default())
    }

    pub fn inspect_eac3_with_options(
        &mut self,
        input: Bytes,
        options: InspectOptions,
    ) -> InspectReport<DecodedEac3Frame, Ac3Error> {
        self.inspect_record(input, options, DecodedEac3Frame::from_pcm)
    }
}

#[derive(WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.0", id = "enhanced_frame")]
#[wire_scope(
    audfrm,
    syntax = "Annex E.1.2.3",
    semantics = "Annex E.1.3.2",
    doc = "Frame-wide coding controls and block strategies preceding the first Enhanced AC-3 audio block."
)]
#[wire_scope(
    fill,
    syntax = "Annex E.1.2.5",
    semantics = "4.4.4",
    doc = "Fill bits between the last coded audio block and the auxiliary data or its absence flag."
)]
struct Syntax;

impl WireDecodeWith<Pending<'_>> for DecodedPcm<Eac3Frame> {
    type Error = Ac3Error;
    fn decode_with<B: Buf + Clone>(
        r: &mut ByteReader<B>,
        ctx: Pending<'_>,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(r, ctx)
    }
}

impl WireInspectWith<Pending<'_>> for DecodedPcm<Eac3Frame> {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Eac3Frame::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: Pending<'_>) -> Result<Self, Self::Error> {
        decode_frame(c, ctx, FrameScope::Standalone)
    }
}

pub(super) enum FrameScope {
    Standalone,
    Programme,
}

/// Both packet and standalone decoding share BSI, block syntax and the
/// syncframe-local CRC seed. Only a packet establishes a parent programme.
pub(super) fn decode_frame(
    c: &mut impl ByteCursor,
    mut ctx: Pending<'_>,
    scope: FrameScope,
) -> Result<DecodedPcm<Eac3Frame>, Ac3Error> {
    let seed = frame_seed(c);
    let (frame, samples) = Eac3Frame::read_with(c, |b, kind, id, bsi, size| {
        if let FrameScope::Standalone = scope {
            match (kind, id) {
                (Eac3StreamType::Dependent, _) => {
                    return Err(Ac3Error::UnsupportedEac3(Eac3Feature::DependentSubstream));
                }
                (_, 0) => {}
                _ => return Err(Ac3Error::UnsupportedEac3(Eac3Feature::AdditionalService)),
            }
        }
        let plan = frame_plan(b, bsi, kind, size)?;
        let samples = ctx.read_blocks(b, (size - 2) * 8, bsi.decoder_config(), seed, Some(plan))?;
        Ok((Syntax::F.fill, samples))
    })?;
    frame.validate_crc()?;
    let bsi = frame.bsi();
    let channels = ordered(bsi.acmod(), bsi.lfeon, bsi.chanmap);
    Ok(DecodedPcm {
        header: frame,
        samples,
        channels,
    })
}

/// Expand all independent and dependent audio blocks without selecting a
/// programme, producing PCM or retaining any inter-frame synthesis history.
/// Cancellation is checked at each bounded syncframe.
pub struct Eac3BlockScan<'a> {
    pub cancelled: &'a mut dyn FnMut() -> bool,
}

impl WireDecodeWith<Eac3BlockScan<'_>> for Eac3Packet {
    type Error = Ac3Error;

    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        scan: Eac3BlockScan<'_>,
    ) -> Result<Self, Ac3Error> {
        Self::decode_wire_with(c, scan)
    }
}

impl WireInspectWith<Eac3BlockScan<'_>> for Eac3Packet {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Eac3Packet::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        scan: Eac3BlockScan<'_>,
    ) -> Result<Self, Ac3Error> {
        let mut unsupported = None;
        let packet = Self::read_with(c, |sub, _| {
            if (scan.cancelled)() {
                return Err(Ac3Error::Cancelled);
            }
            let seed = frame_seed(sub);
            let (frame, ()) = Eac3Frame::read_with(sub, |b, kind, _, bsi, size| {
                let result = frame_plan(b, bsi, kind, size).and_then(|plan| {
                    let mut state = Blocks::new(bsi.decoder_config(), seed, Some(plan));
                    for index in 0..bsi.blocks() {
                        state.read(b, index)?;
                    }
                    Ok(())
                });
                match result {
                    Ok(()) => Ok((Syntax::F.fill, ())),
                    // Preserve the exact failing field and continue at the
                    // next frame. No block state crosses this boundary.
                    Err(error @ Ac3Error::UnsupportedEac3(_)) => {
                        unsupported.get_or_insert(error);
                        Ok((Eac3Frame::F.audio_blocks_and_fill, ()))
                    }
                    Err(error) => Err(error),
                }
            })?;
            frame.validate_crc()?;
            Ok(frame)
        })?;
        match unsupported {
            Some(error) => Err(error),
            None => Ok(packet),
        }
    }
}

fn frame_seed(c: &impl ByteCursor) -> u16 {
    // The exact record ends in CRC2. Use it as a repeatable noise seed.
    let mut tail = [0; 2];
    c.peek_tail(&mut tail);
    u16::from_be_bytes(tail)
}

fn frame_plan(
    b: &mut impl BitCursor,
    bsi: &EnhancedBitStreamInfo,
    kind: Eac3StreamType,
    size: usize,
) -> Result<FramePlan, Ac3Error> {
    b.scope(Syntax::F.audfrm, |b| FramePlan::read(b, bsi, kind, size))
}

pub(super) fn unsupported_if_set(
    b: &mut impl BitCursor,
    field: FieldSpec,
    tool: Eac3Feature,
) -> Result<(), Ac3Error> {
    if b.bit(field)? {
        return Err(b.field_error(field, Ac3Error::UnsupportedEac3(tool)));
    }
    Ok(())
}
