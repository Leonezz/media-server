//! A bounded series of synchronous Enhanced AC-3 substreams (Annex E.1.3.1.2).
//! A packet can cover fewer blocks than an ISO sample. Annex F.2 requires
//! six blocks per service in a complete ISO sample.
use std::ops::Range;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
    WireSchema,
};

use super::{Eac3Config, Eac3Frame, Eac3StreamType};
use crate::Ac3Error;

const MAX_GROUP_FRAMES: usize = 8 * (1 + 8);

/// A bounded aggregate may have consecutive access units. Take whole
/// synchronous groups up to six blocks without splitting a group.
/// The ordinary packet decoder instead requires the supplied extent to be one unit.
#[derive(Clone, Copy, Debug)]
pub struct Eac3Aggregate;

/// One to six audio blocks per substream. Frame order and per-frame
/// integrity information are preserved even without PCM reconstruction.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.0", semantics = "Annex E.1.3.1.2")]
#[wire(name = "eac3_packet")]
#[wire_scope(substreams, reference(spec = media_standards::ETSI_TS_102_366_V141, role = informative, clause = "Annex F.2"), doc = "Consecutive syncframes of independent services and any associated dependent substreams.")]
#[wire_scope(
    frame,
    doc = "One syncframe in transmission order within the bounded sequence."
)]
#[wire_scope(
    syncframe,
    semantics = "Annex E.1.3.1.3",
    doc = "Complete syncframe delimited by the length in its bitstream information."
)]
pub struct Eac3Packet {
    #[wire(skip)]
    frames: Vec<Eac3Frame>,
    #[wire(skip)]
    independent: u8,
    #[wire(skip)]
    blocks: u8,
}

impl Eac3Packet {
    /// ETSI TS 102 366 F.2, per service, including multi-syncframe samples.
    pub const ISO_BLOCKS: u8 = 6;
    pub const ISO_SAMPLE_TICKS: u32 = Self::ISO_BLOCKS as u32 * 256;

    /// Six one-block groups, each with at most eight independent programmes
    /// and eight dependent frames per programme. frmsiz is an 11-bit word count.
    pub const MAX_BYTES: usize = Self::ISO_BLOCKS as usize * MAX_GROUP_FRAMES * 4096;

    /// Size of the first presentation group in the remaining bytes of a
    /// finite elementary recording. Only a new independent substream zero
    /// advances the clock. This is not a streaming packet delimiter.
    ///
    /// None means the first header is incomplete. A declared length beyond
    /// the supplied suffix indicates a truncated final syncframe.
    pub fn elementary_len(input: &[u8]) -> Result<Option<usize>, Ac3Error> {
        let Some((mut end, primary)) = Eac3Frame::prefix(input)? else {
            return Ok(None);
        };
        if !primary {
            return Err(Ac3Error::Packet {
                frame: 0,
                field: "primary_first",
                actual: 0,
                expected: 1,
            });
        }
        let mut frames = 1;
        // Only join recognized siblings. An invalid or incomplete next
        // header belongs to the next read, so a valid prefix survives it.
        while end < input.len() {
            let Ok(Some((len, false))) = Eac3Frame::prefix(&input[end..]) else {
                break;
            };
            if frames == MAX_GROUP_FRAMES {
                return Err(Ac3Error::Packet {
                    frame: frames,
                    field: "substream_count",
                    actual: frames as u32 + 1,
                    expected: MAX_GROUP_FRAMES as u32,
                });
            }
            end += len;
            frames += 1;
        }
        Ok(Some(end))
    }

    pub fn frames(&self) -> &[Eac3Frame] {
        &self.frames
    }
    pub fn primary(&self) -> &Eac3Frame {
        &self.frames[0]
    }
    pub fn independent_substreams(&self) -> u8 {
        self.independent
    }
    pub fn sample_rate(&self) -> u32 {
        self.primary().sample_rate()
    }
    pub fn blocks(&self) -> u8 {
        self.blocks
    }
    pub fn samples_per_channel(&self) -> u32 {
        u32::from(self.blocks) * 256
    }
    /// Nominal payload rate across every synchronized service in this packet.
    pub fn bit_rate(&self) -> u32 {
        let bytes: u64 = self.frames.iter().map(|f| f.frame_size() as u64).sum();
        // MAX_BYTES * 8 * 48000 / 256 fits in u32.
        (bytes * 8 * u64::from(self.sample_rate()) / u64::from(self.samples_per_channel())) as u32
    }
    pub fn frame_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.frames.iter().scan(0, |start, frame| {
            let range = *start..*start + frame.frame_size();
            *start = range.end;
            Some(range)
        })
    }
    pub fn validate_crc(&self) -> Result<(), Ac3Error> {
        self.frames.iter().try_for_each(Eac3Frame::validate_crc)
    }

    /// The packet reader already checked the order and consistency of later groups.
    pub(super) fn services(&self) -> impl Iterator<Item = (usize, &Eac3Frame, &[Eac3Frame])> {
        let mut first = 0;
        (0..self.independent).map(move |_| {
            let index = first;
            let following = &self.frames[index + 1..];
            let count = following
                .iter()
                .take_while(|frame| frame.stream_type() == Eac3StreamType::Dependent)
                .count();
            first += 1 + count;
            (index, &self.frames[index], &following[..count])
        })
    }

    /// Compare the actual service and speaker configuration with dec3.
    /// The data rate can be a peak rate and need not equal this packet's rate.
    pub fn validate_config(&self, cfg: &Eac3Config) -> Result<(), Ac3Error> {
        check(
            0,
            "independent_substreams",
            self.independent,
            cfg.streams().len() as u8,
        )?;
        for ((first, frame, dependent), service) in self.services().zip(cfg.streams()) {
            let bsi = frame.bsi();
            check(
                first,
                "sample_rate",
                frame.sample_rate(),
                service.sample_rate(),
            )?;
            check(first, "bsid", bsi.bsid, service.bsid)?;
            check(first, "bsmod", bsi.bsmod.unwrap_or(0), service.bsmod)?;
            check(first, "acmod", bsi.acmod(), service.acmod())?;
            check(first, "lfeon", bsi.lfeon, service.lfeon)?;
            check(
                first,
                "dependent_substreams",
                dependent.len() as u8,
                service.dependent_substreams,
            )?;
            if let Some(locations) = service.channel_locations {
                check(first, "chan_loc", channel_locations(dependent), locations)?;
            }
        }
        Ok(())
    }

    /// Require a complete ISO sample, independent of container timing.
    pub fn validate_iso_sample(&self, cfg: &Eac3Config) -> Result<(), Ac3Error> {
        check(0, "audio_blocks", self.blocks, Self::ISO_BLOCKS)?;
        self.validate_config(cfg)
    }

    pub(crate) fn read_with<C: ByteCursor>(
        c: &mut C,
        read: impl FnMut(&mut C::Sub, bool) -> Result<Eac3Frame, Ac3Error>,
    ) -> Result<Self, Ac3Error> {
        Self::read_packet(c, None, read)
    }

    fn read_packet<C: ByteCursor>(
        c: &mut C,
        aggregate: Option<Eac3Aggregate>,
        mut read: impl FnMut(&mut C::Sub, bool) -> Result<Eac3Frame, Ac3Error>,
    ) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let mut packet = Self {
            frames: Vec::new(),
            independent: 0,
            blocks: 0,
        };
        // A contextual read replaces all synchronous frames atomically,
        // even when this sample contains several primary sync frames.
        c.scope(f.substreams, |c| {
            let mut group = Group::default();
            loop {
                let remaining = aggregate
                    .filter(|_| packet.blocks != 0)
                    .map(|_| Self::ISO_BLOCKS - packet.blocks);
                let Some((len, primary)) = Eac3Frame::window(c, remaining) else {
                    break;
                };
                let index = packet.frames.len();
                c.scope_indexed(f.frame, index as u32, |c| {
                    let frame = c.sub_bytes(f.syncframe, len, |sub| read(sub, primary))?;
                    group.push(&mut packet, frame)
                })?;
                if !c.has_remaining() {
                    break;
                }
            }
            group.finish(&packet)
        })?;
        Ok(packet)
    }
}

pub(super) fn channel_locations(dependent: &[Eac3Frame]) -> u16 {
    dependent.iter().fold(0, |locations, dep| {
        let map = dep.bsi().chanmap.unwrap_or(0);
        // Tables E.1.4 and F.6.1. chanmap counts from the MSB,
        // chan_loc from the LSB, omitting Lts/Rts and bed speakers.
        locations | ((map.reverse_bits() >> 5) & 0xff) | ((map & 2) << 7)
    })
}

impl WireDecodeWith<Eac3Aggregate> for Eac3Packet {
    type Error = Ac3Error;
    fn decode_with<B: Buf + Clone>(
        r: &mut ByteReader<B>,
        context: Eac3Aggregate,
    ) -> Result<Self, Ac3Error> {
        Self::decode_wire_with(r, context)
    }
}

impl WireInspectWith<Eac3Aggregate> for Eac3Packet {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        context: Eac3Aggregate,
    ) -> Result<Self, Ac3Error> {
        Self::read_packet(c, Some(context), |sub, _| Eac3Frame::decode_wire(sub))
    }
}

impl WireDecode for Eac3Packet {
    type Error = Ac3Error;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> Result<Self, Ac3Error> {
        Self::decode_wire(r)
    }
}

impl WireInspect for Eac3Packet {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Ac3Error> {
        Self::read_with(c, |sub, _| Eac3Frame::decode_wire(sub))
    }
}

// A group starts with independent substream zero. The first group fixes
// the service order. Following groups may vary the duration but must carry
// all the same services. At most 6 * 8 * (1 + 8) frames can be accepted.
#[derive(Default)]
struct Group {
    start: usize,
    width: Option<usize>,
    independent: u8,
    dependent: u8,
    converted: bool,
}

impl Group {
    fn finish(&self, packet: &Eac3Packet) -> Result<(), Ac3Error> {
        if let Some(width) = self.width {
            let index = packet.frames.len();
            check(
                index,
                "group_frames",
                (index - self.start) as u32,
                width as u32,
            )?;
        }
        Ok(())
    }

    fn push(&mut self, packet: &mut Eac3Packet, frame: Eac3Frame) -> Result<(), Ac3Error> {
        let index = packet.frames.len();
        if frame.is_primary() {
            if index > 0 {
                self.finish(packet)?;
                self.width.get_or_insert(index);
                self.start = index;
                self.independent = 0;
            }
            let total = packet.blocks + frame.blocks();
            if total > Eac3Packet::ISO_BLOCKS {
                return Err(Ac3Error::Packet {
                    frame: index,
                    field: "audio_blocks",
                    actual: total.into(),
                    expected: Eac3Packet::ISO_BLOCKS.into(),
                });
            }
            packet.blocks = total;
        } else if index == 0 {
            return Err(Ac3Error::Packet {
                frame: 0,
                field: "primary_first",
                actual: 0,
                expected: 1,
            });
        } else {
            check(
                index,
                "num_blocks",
                frame.blocks(),
                packet.frames[self.start].blocks(),
            )?;
        }
        if index > 0 {
            check(
                index,
                "sample_rate",
                frame.sample_rate(),
                packet.sample_rate(),
            )?;
        }
        match frame.stream_type() {
            Eac3StreamType::Dependent => {
                check(index, "converted_parent", self.converted, false)?;
                check(index, "dependent_id", frame.substream_id(), self.dependent)?;
                self.dependent += 1;
            }
            kind => {
                check(
                    index,
                    "independent_id",
                    frame.substream_id(),
                    self.independent,
                )?;
                self.independent += 1;
                self.converted = kind == Eac3StreamType::Converted;
                self.dependent = 0;
            }
        }
        if let Some(width) = self.width {
            let slot = index - self.start;
            if slot >= width {
                return Err(Ac3Error::Packet {
                    frame: index,
                    field: "group_frames",
                    actual: (slot + 1) as u32,
                    expected: width as u32,
                });
            }
            same_stream(index, &frame, &packet.frames[slot])?;
        } else {
            packet.independent = self.independent;
        }
        packet.frames.push(frame);
        Ok(())
    }
}

fn same_stream(i: usize, frame: &Eac3Frame, reference: &Eac3Frame) -> Result<(), Ac3Error> {
    check(
        i,
        "strmtyp",
        frame.stream_type() as u8,
        reference.stream_type() as u8,
    )?;
    check(
        i,
        "substreamid",
        frame.substream_id(),
        reference.substream_id(),
    )?;
    let (a, b) = (frame.bsi(), reference.bsi());
    check(i, "bsid", a.bsid, b.bsid)?;
    check(i, "bsmod", a.bsmod.unwrap_or(0), b.bsmod.unwrap_or(0))?;
    check(i, "acmod", a.acmod(), b.acmod())?;
    check(i, "lfeon", a.lfeon, b.lfeon)?;
    check(i, "chanmap", a.chanmap.unwrap_or(0), b.chanmap.unwrap_or(0))
}

fn check<T: Into<u32> + Eq>(
    frame: usize,
    field: &'static str,
    actual: T,
    expected: T,
) -> Result<(), Ac3Error> {
    if actual == expected {
        Ok(())
    } else {
        Err(Ac3Error::Packet {
            frame,
            field,
            actual: actual.into(),
            expected: expected.into(),
        })
    }
}
