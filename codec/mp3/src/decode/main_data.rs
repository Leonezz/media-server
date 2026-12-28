use wire_codec::{BitCursor, ByteCursor, FieldSpec, StructSchema, WireInspectWith, WireSchema};

use super::{
    ChannelEvidence, DecodeError,
    bands::{self, Layout, StereoPositions},
    huffman,
};
use crate::{Mp3Frame, MpegVersion};

// At most 4 channels across both granules, each with a 12-bit part2_3_length.
const MAX_BYTES: usize = (4usize * 4095).div_ceil(8);

pub(super) struct Budget<'a> {
    pub(super) pos: usize,
    pub(super) end: usize,
    limit: usize,
    pub(super) probe: &'a [u8],
}

impl Budget<'_> {
    pub(super) fn read(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: usize,
    ) -> Result<u64, DecodeError> {
        if width > self.end - self.pos {
            return Err(DecodeError::ChannelOverrun {
                bit: self.pos,
                width,
                end: self.end,
            });
        }
        let value = b.bits(field, width as u32)?;
        self.pos += width;
        Ok(value)
    }
}

/// Reassembled logical Layer III main_data buffer spanning scalefactors and Huffman-coded spectral data across granules and channels.
#[derive(WireSchema)]
#[wire(
    name = "mp3_main_data",
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.2.7",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.1.7", role = syntax),
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.3.2", role = semantics)
)]
#[wire_scope(
    main_data,
    local,
    doc = "Reassembled main_data in most-significant-bit order, beginning at the byte selected by main_data_begin."
)]
#[wire_scope(
    granule,
    doc = "Indexed granule main_data block (0..=1 in MPEG-1; 0 only in MPEG-2 LSF and MPEG-2.5)."
)]
#[wire_scope(
    channel,
    doc = "Indexed channel main_data block bounded by side_info part2_3_length bits, containing scalefactors, Huffman symbols, and stuffing."
)]
#[wire_transient(
    following_bits,
    binary,
    local,
    doc = "Byte-alignment remainder (0..=7 bits) in the final byte of the reassembled main_data buffer after the last channel's part2_3_length budget ends.",
    note = "Not part of this frame's part2_3 data; arises because main_data is gathered in whole bytes from the reservoir."
)]
pub(super) struct MainData {
    #[wire(skip)]
    pub(super) channels: Vec<ChannelEvidence>,
    #[wire(skip)]
    pub(super) spectral: Vec<[f64; 576]>,
}

impl MainData {
    fn channel(
        &mut self,
        b: &mut impl BitCursor,
        budget: &mut Budget<'_>,
        frame: &Mp3Frame,
        layout: &Layout,
        gr: usize,
        ch: usize,
    ) -> Result<StereoPositions, DecodeError> {
        let info = frame.side_info.granules[gr][ch].ok_or(DecodeError::InvalidFrame)?;
        let mpeg1 = frame.header.version == MpegVersion::Mpeg1;
        if info.big_values > 288
            || info.part2_3_length > 4095
            || info.scalefac_compress > if mpeg1 { 15 } else { 511 }
        {
            return Err(DecodeError::InvalidFrame);
        }
        budget.end += usize::from(info.part2_3_length);
        if budget.end > budget.limit {
            return Err(DecodeError::InvalidFrame);
        }
        let mut e = ChannelEvidence {
            granule: gr as u8,
            channel: ch as u8,
            info,
            side_info_bits: frame
                .channel_side_bits(gr, ch)
                .ok_or(DecodeError::InvalidFrame)?,
            part2_bits: 0,
            huffman_bits: 0,
            stuffing_bits: 0,
            nonzero_lines: 0,
            main_data_bits: budget.pos..budget.end,
            bands: Vec::new(),
        };
        let previous = self.channels.get(ch);
        let positions = layout.read_scales(b, budget, frame, &mut e, previous)?;
        e.part2_bits = (budget.pos - e.main_data_bits.start) as u16;
        let mut values = [0; 576];
        e.stuffing_bits = huffman::decode(
            b,
            budget,
            usize::from(info.big_values),
            layout.regions(info.window),
            info.count1table_select,
            &mut values,
        )? as u16;
        e.huffman_bits = info.part2_3_length - e.part2_bits - e.stuffing_bits;
        e.nonzero_lines = values.iter().filter(|&&v| v != 0).count() as u16;
        self.spectral.push(bands::requantize(&values, &e));
        self.channels.push(e);
        Ok(positions)
    }
}

impl WireInspectWith<&Mp3Frame> for MainData {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, frame: &Mp3Frame) -> Result<Self, Self::Error> {
        let bytes = c.remaining();
        if bytes > MAX_BYTES {
            return Err(DecodeError::InvalidFrame);
        }
        // Non-consuming lookahead determines variable code lengths. The
        // declared fields below own every bit, including count1 stuffing.
        let mut probe = [0; MAX_BYTES + 4];
        c.peek_up_to(&mut probe[..bytes]);
        c.msb_bits(Self::F.main_data, bytes, |b| {
            let layout = Layout::new(frame.config().sample_rate());
            let count = usize::from(frame.config().channels());
            let granules = frame.config().samples_per_frame() as usize / 576;
            let mut data = Self {
                channels: Vec::with_capacity(count * granules),
                spectral: Vec::with_capacity(count * granules),
            };
            let mut budget = Budget {
                pos: 0,
                end: 0,
                probe: &probe,
                limit: bytes * 8,
            };
            for gr in 0..granules {
                b.scope_indexed(Self::F.granule, gr as u32, |b| {
                    let start = data.channels.len();
                    for ch in 0..count {
                        let positions = b.scope_indexed(Self::F.channel, ch as u32, |b| {
                            data.channel(b, &mut budget, frame, &layout, gr, ch)
                        })?;
                        if ch == 1 {
                            bands::stereo(
                                frame,
                                &mut data.channels[start..],
                                &mut data.spectral[start..],
                                &positions,
                            )?;
                        }
                    }
                    for (e, s) in data.channels[start..]
                        .iter_mut()
                        .zip(&mut data.spectral[start..])
                    {
                        layout.reorder(&mut e.bands, s);
                    }
                    Ok::<_, DecodeError>(())
                })?;
            }
            let tail = bytes * 8 - budget.pos;
            if tail > 7 {
                return Err(DecodeError::InvalidFrame);
            }
            if tail != 0 {
                b.bits(Self::F.following_bits, tail as u32)?;
            }
            Ok(data)
        })
    }
}
