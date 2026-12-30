//! ITU-T G.711 (PCMU mu-law / PCMA A-law) coding, configuration, and `WireInspect` grammar.

pub mod errors;

use std::num::NonZeroU8;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

pub use errors::{G711Error, G711Result};

const MULAW_BIAS: i32 = 0x84;
const MULAW_CLIP: u16 = 32_635;
const ALAW_CLIP: i32 = 32_767;
const ALAW_MASK: u8 = 0x55;

/// ITU-T G.711 companding law.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum G711Law {
    /// G.711 mu-law (`PCMU`, static RTP PT 0).
    MuLaw,
    /// G.711 A-law (`PCMA`, static RTP PT 8).
    ALaw,
}

impl G711Law {
    pub const fn sdp_name(self) -> &'static str {
        match self {
            Self::MuLaw => "PCMU",
            Self::ALaw => "PCMA",
        }
    }

    pub const fn static_payload_type(self) -> u8 {
        match self {
            Self::MuLaw => 0,
            Self::ALaw => 8,
        }
    }

    pub fn decode_sample(self, code: u8) -> i16 {
        match self {
            Self::MuLaw => mulaw_to_linear(code),
            Self::ALaw => alaw_to_linear(code),
        }
    }

    pub fn encode_sample(self, sample: i16) -> u8 {
        match self {
            Self::MuLaw => linear_to_mulaw(sample),
            Self::ALaw => linear_to_alaw(sample),
        }
    }
}

/// Validated G.711 stream configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct G711Config {
    law: G711Law,
    sample_rate: u32,
    channels: NonZeroU8,
}

impl G711Config {
    pub const DEFAULT_SAMPLE_RATE: u32 = 8_000;

    pub const fn pcmu() -> Self {
        Self {
            law: G711Law::MuLaw,
            sample_rate: Self::DEFAULT_SAMPLE_RATE,
            channels: NonZeroU8::MIN,
        }
    }

    pub const fn pcma() -> Self {
        Self {
            law: G711Law::ALaw,
            sample_rate: Self::DEFAULT_SAMPLE_RATE,
            channels: NonZeroU8::MIN,
        }
    }

    pub fn try_new(law: G711Law, sample_rate: u32, channels: u8) -> G711Result<Self> {
        if !(8_000..=48_000).contains(&sample_rate) {
            return Err(G711Error::InvalidSampleRate { rate: sample_rate });
        }
        let channels = NonZeroU8::new(channels)
            .filter(|ch| ch.get() <= 2)
            .ok_or(G711Error::InvalidChannels { channels })?;
        Ok(Self {
            law,
            sample_rate,
            channels,
        })
    }

    #[inline]
    pub const fn law(self) -> G711Law {
        self.law
    }

    #[inline]
    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }

    #[inline]
    pub const fn channels(self) -> u8 {
        self.channels.get()
    }
}

/// Convert one ITU-T G.711 mu-law octet into signed 16-bit linear PCM.
#[inline]
pub const fn mulaw_to_linear(code: u8) -> i16 {
    let u = !code;
    let sign = u & 0x80;
    let exponent = ((u >> 4) & 0x07) as u32;
    let mantissa = (u & 0x0F) as i32;
    let magnitude = (((mantissa << 3) + MULAW_BIAS) << exponent) - MULAW_BIAS;
    if sign != 0 {
        -magnitude as i16
    } else {
        magnitude as i16
    }
}

/// Convert one signed 16-bit linear PCM sample into ITU-T G.711 mu-law.
#[inline]
pub const fn linear_to_mulaw(sample: i16) -> u8 {
    let sign = if sample < 0 { 0x80u8 } else { 0x00u8 };
    let mag = sample.unsigned_abs();
    let clamped = if mag > MULAW_CLIP { MULAW_CLIP } else { mag } as i32;
    let biased = clamped + MULAW_BIAS;
    let exponent = if biased >= 0x4000 {
        7
    } else if biased >= 0x2000 {
        6
    } else if biased >= 0x1000 {
        5
    } else if biased >= 0x0800 {
        4
    } else if biased >= 0x0400 {
        3
    } else if biased >= 0x0200 {
        2
    } else if biased >= 0x0100 {
        1
    } else {
        0
    };
    let mantissa = ((biased >> (exponent + 3)) & 0x0F) as u8;
    !(sign | ((exponent as u8) << 4) | mantissa)
}

/// Convert one ITU-T G.711 A-law octet into signed 16-bit linear PCM.
#[inline]
pub const fn alaw_to_linear(code: u8) -> i16 {
    let a = code ^ ALAW_MASK;
    let sign = a & 0x80;
    let exponent = ((a >> 4) & 0x07) as u32;
    let mantissa = (a & 0x0F) as i32;
    let magnitude = if exponent == 0 {
        (mantissa << 4) + 8
    } else {
        ((mantissa << 4) + 0x108) << (exponent - 1)
    };
    if sign != 0 {
        magnitude as i16
    } else {
        -magnitude as i16
    }
}

/// Convert one signed 16-bit linear PCM sample into ITU-T G.711 A-law.
#[inline]
pub const fn linear_to_alaw(sample: i16) -> u8 {
    let sign = if sample >= 0 { 0x80u8 } else { 0x00u8 };
    let mag_raw = if sample >= 0 {
        sample as i32
    } else {
        (!sample) as i32
    };
    let mag = if mag_raw > ALAW_CLIP {
        ALAW_CLIP
    } else {
        mag_raw
    };
    let (exponent, mantissa) = if mag >= 0x4000 {
        (7u8, ((mag >> 10) & 0x0F) as u8)
    } else if mag >= 0x2000 {
        (6u8, ((mag >> 9) & 0x0F) as u8)
    } else if mag >= 0x1000 {
        (5u8, ((mag >> 8) & 0x0F) as u8)
    } else if mag >= 0x0800 {
        (4u8, ((mag >> 7) & 0x0F) as u8)
    } else if mag >= 0x0400 {
        (3u8, ((mag >> 6) & 0x0F) as u8)
    } else if mag >= 0x0200 {
        (2u8, ((mag >> 5) & 0x0F) as u8)
    } else if mag >= 0x0100 {
        (1u8, ((mag >> 4) & 0x0F) as u8)
    } else {
        (0u8, ((mag >> 4) & 0x0F) as u8)
    };
    (sign | (exponent << 4) | mantissa) ^ ALAW_MASK
}

/// Decode a frame of G.711 octets into signed 16-bit linear PCM samples.
#[cfg(feature = "decode")]
pub fn decode_g711_frame(law: G711Law, input: &[u8], out: &mut Vec<i16>) {
    out.reserve(input.len());
    for &byte in input {
        out.push(law.decode_sample(byte));
    }
}

/// Wire layout of one G.711 logarithmic PCM codeword.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "g711_sample", spec = media_standards::G711_1988, syntax = "2", semantics = "3.2")]
#[wire_scope(fields, doc = "Packed 8-bit logarithmic PCM codeword bitfields.")]
pub struct G711SampleByte {
    /// Transmitted polarity bit. One selects positive polarity and zero negative for both laws.
    #[wire(domain = Flag)]
    pub sign: u8,
    /// Transmitted segment bits. Recover the index by complementing all bits for mu-law or toggling bits 2 and 0 for A-law.
    #[wire(domain = Contextual)]
    pub chord: u8,
    /// Transmitted step bits. Recover the step by complementing all four bits for mu-law or toggling bits 2 and 0 for A-law.
    #[wire(domain = Contextual)]
    pub step: u8,
}

impl G711SampleByte {
    pub const LEN: usize = 1;

    pub const fn to_byte(self) -> u8 {
        ((self.sign & 0x01) << 7) | ((self.chord & 0x07) << 4) | (self.step & 0x0F)
    }
}

impl WireInspect for G711SampleByte {
    type Error = G711Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> G711Result<Self> {
        let f = &Self::F;
        c.msb_fields::<1, _, _, G711Error, _>(f.fields, |b| {
            let sign = b.u8_bits(f.sign, 1)?;
            let chord = b.u8_bits(f.chord, 3)?;
            let step = b.u8_bits(f.step, 4)?;
            Ok(Self { sign, chord, step })
        })
    }
}

impl WireDecode for G711SampleByte {
    type Error = G711Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> G711Result<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for G711SampleByte {
    type Error = G711Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> G711Result<()> {
        writer.write_u8(self.to_byte());
        Ok(())
    }
}

/// Non-empty frame of G.711 coded sample bytes.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "g711_frame", spec = media_standards::G711_1988, syntax = "2", semantics = "3.2")]
pub struct G711Frame {
    /// Sequence of encoded 8-bit G.711 logarithmic PCM sample octets.
    #[wire(domain = Bytes)]
    pub samples: Bytes,
}

impl WireInspect for G711Frame {
    type Error = G711Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> G711Result<Self> {
        let len = c.remaining();
        if len == 0 {
            return Err(G711Error::EmptyPayload);
        }
        Ok(Self {
            samples: c.bytes(Self::F.samples, len)?,
        })
    }
}

impl WireDecode for G711Frame {
    type Error = G711Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> G711Result<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for G711Frame {
    type Error = G711Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> G711Result<()> {
        if self.samples.is_empty() {
            return Err(G711Error::EmptyPayload);
        }
        writer.write_slice(&self.samples);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    #[test]
    fn g711_config_validates_bounds() {
        assert_eq!(G711Config::pcmu().sample_rate(), 8_000);
        assert_eq!(G711Config::pcma().channels(), 1);
        assert!(G711Config::try_new(G711Law::ALaw, 7_999, 1).is_err());
        assert!(G711Config::try_new(G711Law::ALaw, 48_001, 1).is_err());
        assert!(G711Config::try_new(G711Law::MuLaw, 8_000, 0).is_err());
        assert!(G711Config::try_new(G711Law::MuLaw, 8_000, 3).is_err());
        assert!(G711Config::try_new(G711Law::MuLaw, 16_000, 2).is_ok());
    }

    #[test]
    fn mulaw_and_alaw_roundtrip_and_boundary_behavior() {
        assert_eq!(linear_to_mulaw(0), 0xFF);
        assert_eq!(mulaw_to_linear(0xFF), 0);
        assert_eq!(mulaw_to_linear(linear_to_mulaw(i16::MAX)), 32_124);
        assert_eq!(mulaw_to_linear(linear_to_mulaw(i16::MIN)), -32_124);

        for code in 0u8..=255 {
            let mu_pcm = mulaw_to_linear(code);
            let a_pcm = alaw_to_linear(code);
            if code != 0x7F {
                assert_eq!(linear_to_mulaw(mu_pcm), code, "mulaw code {code:#x}");
            }
            assert_eq!(linear_to_alaw(a_pcm), code, "alaw code {code:#x}");
        }

        assert_eq!(alaw_to_linear(linear_to_alaw(i16::MAX)), 32_256);
        assert_eq!(alaw_to_linear(linear_to_alaw(i16::MIN)), -32_256);
        assert_eq!(alaw_to_linear(linear_to_alaw(1_000)), 1_008);
    }

    #[test]
    fn g711_wire_inspect_covers_all_bits_and_rejects_empty() {
        let report = G711SampleByte::inspect_slice(&[0b1_101_0110]);
        let sample = report.parsed.unwrap();
        assert_eq!(sample.sign, 1);
        assert_eq!(sample.chord, 5);
        assert_eq!(sample.step, 6);
        assert_eq!(sample.to_byte(), 0b1_101_0110);
        assert_eq!(
            sample,
            G711SampleByte::decode_exact(&[0b1_101_0110][..]).unwrap()
        );
        for (path, start, end, val) in [
            ("fields.sign", 0, 1, 1),
            ("fields.chord", 1, 4, 5),
            ("fields.step", 4, 8, 6),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Ok);
            assert_eq!(node.span.start.to_wire_bits(), start);
            assert_eq!(node.span.end.to_wire_bits(), end);
            assert_eq!(node.value, SyntaxValue::UInt(val));
            assert_eq!(
                report
                    .tree
                    .node_at_bit(BitPos::from_total_bits(0, start as usize)),
                BitHit::Node(node.id)
            );
        }

        assert!(matches!(
            G711Frame::inspect_slice(&[]).parsed,
            Err(G711Error::EmptyPayload)
        ));
        let frame_report = G711Frame::inspect_slice(&[0xD5, 0xFF, 0x55]);
        assert_eq!(frame_report.parsed.unwrap().samples.len(), 3);
        let samples = frame_report.tree.find_by_path("samples").unwrap();
        assert_eq!(
            samples.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Bytes)
        );
        let sign = report.tree.find_by_path("fields.sign").unwrap();
        assert_eq!(
            sign.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Flag)
        );
        for field in ["fields.chord", "fields.step"] {
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(
                node.desc.semantics.domain,
                Some(wire_codec::ValueDomain::Contextual)
            );
            assert!(node.value_info().is_none());
        }
        assert_eq!(samples.span.start.to_wire_bits(), 0);
        assert_eq!(samples.span.end.to_wire_bits(), 24);
    }

    #[cfg(feature = "decode")]
    #[test]
    fn decode_frame_expands_octets() {
        let mut out = Vec::new();
        decode_g711_frame(G711Law::MuLaw, &[0xFF, 0x80], &mut out);
        assert_eq!(out, vec![0, 32_124]);
    }
}
