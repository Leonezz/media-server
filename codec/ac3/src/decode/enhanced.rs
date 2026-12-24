//! Enhanced syncframe entry points. Only the window tails persist across
//! records, shared with AC-3. Plans and all reuse flags belong to one frame.
use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, FieldSpec, InspectOptions, InspectReport, StructSchema,
    WireDecodeWith, WireInspectWith, WireSchema,
};

use super::{BlockInfo, Channel, Decoder, Pending, ordered, plan::FramePlan};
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
    ordered(stream.acmod(), stream.lfeon)
}

impl Decoder {
    /// Decode exactly one Enhanced AC-3 sync frame. An MP4 sample may contain several.
    pub fn decode_eac3(&mut self, input: &[u8]) -> Result<DecodedEac3Frame, Ac3Error> {
        self.decode_record(input)
    }

    pub fn inspect_eac3(&mut self, input: Bytes) -> InspectReport<DecodedEac3Frame, Ac3Error> {
        self.inspect_eac3_with_options(input, InspectOptions::default())
    }

    pub fn inspect_eac3_with_options(
        &mut self,
        input: Bytes,
        options: InspectOptions,
    ) -> InspectReport<DecodedEac3Frame, Ac3Error> {
        self.inspect_record(input, options)
    }
}

#[derive(WireSchema)]
#[wire_scope(audfrm)]
#[wire_scope(fill)]
struct Syntax;

impl WireDecodeWith<Pending<'_>> for DecodedEac3Frame {
    type Error = Ac3Error;
    fn decode_with<B: Buf + Clone>(
        r: &mut ByteReader<B>,
        ctx: Pending<'_>,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(r, ctx)
    }
}

impl WireInspectWith<Pending<'_>> for DecodedEac3Frame {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Eac3Frame::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: Pending<'_>) -> Result<Self, Self::Error> {
        // The exact record ends in CRC2. Use it as a repeatable noise seed.
        let mut tail = [0; 2];
        c.peek_tail(&mut tail);
        let seed = u16::from_be_bytes(tail);
        let f = Syntax::F;
        let (frame, (samples, blocks)) =
            Eac3Frame::read_with(c, f.fill, |b, kind, id, bsi, size| {
                match (kind, id) {
                    (Eac3StreamType::Dependent, _) => {
                        return Err(Ac3Error::UnsupportedEac3(Eac3Feature::DependentSubstream));
                    }
                    (_, 0) => {}
                    _ => return Err(Ac3Error::UnsupportedEac3(Eac3Feature::AdditionalService)),
                }
                let plan = b.scope(f.audfrm, |b| FramePlan::read(b, bsi, kind, size))?;
                ctx.0
                    .read_blocks(b, (size - 2) * 8, bsi.decoder_config(), seed, Some(plan))
            })?;
        frame.validate_crc()?;
        let channels = ordered(frame.bsi().acmod(), frame.bsi().lfeon);
        Ok(Self {
            frame,
            samples,
            channels,
            blocks,
        })
    }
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
