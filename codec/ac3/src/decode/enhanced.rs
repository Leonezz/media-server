//! Enhanced syncframe entry points. Only the window tails persist across
//! records, shared with AC-3. Plans and all reuse flags belong to one frame.
use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, FieldSpec, InspectOptions, InspectReport, StructSchema,
    WireDecodeWith, WireInspectWith, WireSchema,
};

use super::{BlockInfo, Channel, DecodedPcm, Decoder, Pending, ordered, plan::FramePlan};
use crate::{Ac3Error, Eac3Feature, Eac3Frame, Eac3StreamType, IndependentSubstream};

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
    // The exact record ends in CRC2. Use it as a repeatable noise seed.
    let mut tail = [0; 2];
    c.peek_tail(&mut tail);
    let seed = u16::from_be_bytes(tail);
    let f = Syntax::F;
    let (frame, samples) = Eac3Frame::read_with(c, f.fill, |b, kind, id, bsi, size| {
        if let FrameScope::Standalone = scope {
            match (kind, id) {
                (Eac3StreamType::Dependent, _) => {
                    return Err(Ac3Error::UnsupportedEac3(Eac3Feature::DependentSubstream));
                }
                (_, 0) => {}
                _ => return Err(Ac3Error::UnsupportedEac3(Eac3Feature::AdditionalService)),
            }
        }
        let plan = b.scope(f.audfrm, |b| FramePlan::read(b, bsi, kind, size))?;
        ctx.read_blocks(b, (size - 2) * 8, bsi.decoder_config(), seed, Some(plan))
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
