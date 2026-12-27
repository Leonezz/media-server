//! One E-AC-3 programme per cursor. Synchronous substreams share a sample
//! clock, never a synthesis history (ETSI TS 102 366 V1.4.1, E.2.8).
use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, InspectOptions, InspectReport, StructSchema, WireDecodeWith,
    WireInspectWith,
};

use super::{
    BlockInfo, Channel, DecodedPcm, Decoder, Pending,
    enhanced::{decode_audio, frame_seed},
    ordered,
};
use crate::{
    Ac3Error, Eac3Config, Eac3Frame, Eac3Packet, Eac3Program, Eac3ProgramId, Eac3Route,
    eac3::FrameAddress,
};

/// Independent-only rendering is the compatible presentation. Complete
/// rendering applies replacements and extra channels for just this programme.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Eac3Selection {
    Independent(Eac3ProgramId),
    Complete(Eac3ProgramId),
}

impl Default for Eac3Selection {
    fn default() -> Self {
        Self::Independent(Eac3ProgramId::PRIMARY)
    }
}

struct SelectedProgram<'a> {
    program: Eac3Program<'a>,
    routes: Option<Vec<Eac3Route>>,
}

impl Eac3Selection {
    pub const fn id(self) -> Eac3ProgramId {
        match self {
            Self::Independent(id) | Self::Complete(id) => id,
        }
    }

    /// Check presence and speaker routing before counting this packet
    /// towards a seek. Independent playback never routes dependents.
    pub fn validate_program(self, packet: &Eac3Packet) -> Result<(), Ac3Error> {
        self.resolve(packet).map(drop)
    }

    fn resolve(self, packet: &Eac3Packet) -> Result<SelectedProgram<'_>, Ac3Error> {
        let program = packet.program(self.id())?;
        let routes = match self {
            Self::Complete(_) if !program.dependents().is_empty() => Some(program.routes()?),
            _ => None,
        };
        Ok(SelectedProgram { program, routes })
    }

    fn includes(self, address: FrameAddress) -> bool {
        address.program == self.id()
            && (address.dependent.is_none() || matches!(self, Self::Complete(_)))
    }
}

/// Block spectra retain the physical frame and the time interval separately.
/// Simultaneous frames have the same first block. Bit positions in each
/// BlockInfo refer to the complete packet.
#[derive(Clone, Debug, PartialEq)]
pub struct Eac3FrameBlocks {
    pub frame: usize,
    pub first_block: usize,
    /// For each entry of BlockInfo::channels, its final interleaved slot.
    /// An overwritten independent channel has no direct output.
    pub output_channels: Vec<Option<usize>>,
    pub blocks: Vec<BlockInfo>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedEac3Packet {
    pub packet: Eac3Packet,
    pub channels: Vec<Channel>,
    pub samples: Vec<f32>,
    pub frames: Vec<Eac3FrameBlocks>,
}

impl DecodedEac3Packet {
    fn from_pcm(pcm: DecodedPcm<Eac3Packet>, frames: Vec<Eac3FrameBlocks>) -> Self {
        Self {
            packet: pcm.header,
            channels: pcm.channels,
            samples: pcm.samples,
            frames,
        }
    }
}

/// Each dependent owns its own 256-sample tails. Changing programmes
/// requires a new cursor. A gap or a seek clears all histories together.
#[derive(Clone, Debug)]
pub struct Eac3Decoder {
    selection: Eac3Selection,
    independent: Decoder,
    dependents: Vec<Decoder>,
}

impl Decoder {
    /// Keep the level policy, but never carry a previous programme's tails
    /// across the selection boundary.
    pub fn into_program(mut self, selection: Eac3Selection) -> Eac3Decoder {
        self.reset();
        Eac3Decoder {
            selection,
            independent: self,
            dependents: Vec::new(),
        }
    }
}

impl Eac3Decoder {
    pub fn new(selection: Eac3Selection) -> Self {
        Decoder::new().into_program(selection)
    }
    pub const fn selection(&self) -> Eac3Selection {
        self.selection
    }

    pub fn reset(&mut self) {
        self.independent.reset();
        self.dependents.clear();
    }

    fn stream(&mut self, address: FrameAddress) -> &mut Decoder {
        let Some(id) = address.dependent else {
            return &mut self.independent;
        };
        let index = usize::from(id);
        if self.dependents.len() <= index {
            self.dependents.resize_with(index + 1, || {
                Decoder::new()
                    .with_dynamic_range(self.independent.drc)
                    .with_unclipped_output(self.independent.unclipped)
            });
        }
        &mut self.dependents[index]
    }

    /// The optional dec3 contract is part of the same transaction as
    /// CRC validation, speaker routing and the exact input boundary.
    fn read(
        &mut self,
        input: &[u8],
        config: Option<&Eac3Config>,
        frames: Option<&mut Vec<Eac3FrameBlocks>>,
    ) -> Result<DecodedPcm<Eac3Packet>, Ac3Error> {
        let mut candidate = self.clone();
        let pcm = DecodedPcm::decode_with_exact(
            input,
            PacketRead {
                decoder: &mut candidate,
                config,
                frames,
            },
        )?;
        *self = candidate;
        Ok(pcm)
    }

    pub fn decode_pcm(
        &mut self,
        input: &[u8],
        config: Option<&Eac3Config>,
    ) -> Result<DecodedPcm<Eac3Packet>, Ac3Error> {
        self.read(input, config, None)
    }

    pub fn decode(
        &mut self,
        input: &[u8],
        config: Option<&Eac3Config>,
    ) -> Result<DecodedEac3Packet, Ac3Error> {
        let mut frames = Vec::new();
        let pcm = self.read(input, config, Some(&mut frames))?;
        Ok(DecodedEac3Packet::from_pcm(pcm, frames))
    }

    pub fn inspect_with_options(
        &mut self,
        input: Bytes,
        config: Option<&Eac3Config>,
        options: InspectOptions,
    ) -> InspectReport<DecodedEac3Packet, Ac3Error> {
        let mut candidate = self.clone();
        let mut frames = Vec::new();
        let report = DecodedPcm::inspect_bytes_with_options(
            input,
            PacketRead {
                decoder: &mut candidate,
                config,
                frames: Some(&mut frames),
            },
            options,
        );
        InspectReport {
            tree: report.tree,
            parsed: report.parsed.map(|pcm| {
                *self = candidate;
                DecodedEac3Packet::from_pcm(pcm, frames)
            }),
        }
    }
}

struct PacketRead<'a> {
    decoder: &'a mut Eac3Decoder,
    config: Option<&'a Eac3Config>,
    frames: Option<&'a mut Vec<Eac3FrameBlocks>>,
}

impl WireDecodeWith<PacketRead<'_>> for DecodedPcm<Eac3Packet> {
    type Error = Ac3Error;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: PacketRead<'_>,
    ) -> Result<Self, Ac3Error> {
        Self::decode_wire_with(c, ctx)
    }
}

struct DecodedStream {
    channels: Vec<Channel>,
    samples: Vec<f32>,
    blocks: Vec<BlockInfo>,
}

impl WireInspectWith<PacketRead<'_>> for DecodedPcm<Eac3Packet> {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Eac3Packet::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: PacketRead<'_>) -> Result<Self, Ac3Error> {
        // All time groups in this access unit share one physical bit domain.
        ctx.decoder.independent.next_input();
        for dependent in &mut ctx.decoder.dependents {
            dependent.next_input();
        }
        let selection = ctx.decoder.selection;
        let mut streams = Vec::new();
        let mut offset = 0;
        let packet = Eac3Packet::read_with(c, |sub, slot| {
            let seed = frame_seed(sub);
            let frame = slot.read(sub, |b, address, kind, bsi, size| {
                if !selection.includes(address) {
                    return Ok(Eac3Frame::F.audio_blocks_and_fill);
                }
                let mut blocks = Vec::new();
                let (fill, samples) = decode_audio(
                    b,
                    Pending {
                        decoder: ctx.decoder.stream(address),
                        blocks: ctx.frames.is_some().then_some(&mut blocks),
                        offset,
                    },
                    kind,
                    bsi,
                    size,
                    seed,
                )?;
                streams.push(DecodedStream {
                    channels: ordered(bsi.acmod(), bsi.lfeon, bsi.chanmap),
                    samples,
                    blocks,
                });
                Ok(fill)
            })?;
            frame.validate_crc()?;
            offset += frame.frame_size() * 8;
            Ok(frame)
        })?;
        if let Some(config) = ctx.config {
            packet.validate_config(config)?;
        }
        let SelectedProgram { program, routes } = selection.resolve(&packet)?;
        let dependent_count = routes.as_ref().map_or(0, |_| program.dependents().len());
        ctx.decoder.dependents.truncate(dependent_count);
        let width = 1 + dependent_count;
        if let Some(frames) = ctx.frames {
            let mut first_block = 0;
            for ((start, group), decoded) in program.groups().zip(streams.chunks_exact_mut(width)) {
                for (slot, stream) in decoded.iter_mut().enumerate() {
                    frames.push(Eac3FrameBlocks {
                        frame: start + slot,
                        first_block,
                        output_channels: stream
                            .channels
                            .iter()
                            .enumerate()
                            .map(|(index, &channel)| match routes.as_deref() {
                                Some(routes) => routes.iter().position(|route| {
                                    route.frame == slot && route.channel == channel
                                }),
                                None => Some(index),
                            })
                            .collect(),
                        blocks: std::mem::take(&mut stream.blocks),
                    });
                }
                first_block += usize::from(group[0].blocks());
            }
        }

        let (channels, samples) = match routes {
            None => independent_pcm(streams),
            Some(routes) => interleave(
                routes,
                &streams,
                width,
                packet.samples_per_channel() as usize,
            ),
        };
        Ok(Self {
            header: packet,
            channels,
            samples,
        })
    }
}

/// A single independent frame can hand off its sample buffer directly.
fn independent_pcm(streams: Vec<DecodedStream>) -> (Vec<Channel>, Vec<f32>) {
    let mut streams = streams.into_iter();
    let mut first = streams
        .next()
        .expect("validated programme has an independent frame");
    for next in streams {
        first.samples.extend(next.samples);
    }
    (first.channels, first.samples)
}

/// Render each source once into its own destination slot. Simultaneous
/// dependent frames share the group's interval, including short groups.
fn interleave(
    routes: Vec<Eac3Route>,
    streams: &[DecodedStream],
    width: usize,
    n: usize,
) -> (Vec<Channel>, Vec<f32>) {
    let mut pcm = vec![0.; n * routes.len()];
    for (out, route) in routes.iter().enumerate() {
        // A custom map follows bitstream order. Each transform has
        // already sorted its samples by native speaker position.
        let slot = streams[route.frame]
            .channels
            .binary_search(&route.channel)
            .expect("routes and synthesis use the same validated channel assignment");
        let mut dst = pcm[out..].iter_mut().step_by(routes.len());
        for group in streams.chunks_exact(width) {
            let source = &group[route.frame];
            for (sample, target) in source.samples[slot..]
                .iter()
                .step_by(source.channels.len())
                .zip(dst.by_ref())
            {
                *target = *sample;
            }
        }
    }

    (routes.into_iter().map(|r| r.channel).collect(), pcm)
}
