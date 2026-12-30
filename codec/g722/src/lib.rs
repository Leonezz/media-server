//! ITU-T G.722 wideband SB-ADPCM codec tables, configuration, and `WireInspect` grammar.
//!
//! Per RFC 3551 §4.5.2, G.722 encodes 16 kHz wideband mono PCM into 64/56/48 kbps codewords,
//! while retaining the historical 8 kHz RTP timestamp clock rate (`1` octet = `2` PCM samples =
//! `1` RTP clock tick at 64 kbps).

pub mod errors;
mod sbadpcm;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

pub use errors::{G722Error, G722Result};
#[cfg(feature = "decode")]
pub use sbadpcm::G722Decoder;
pub use sbadpcm::G722Encoder;

/// ITU-T G.722 operating mode (lower sub-band bit allocation).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum G722Mode {
    /// Mode 1: 64 kbps (6 bits lower sub-band, 2 bits upper sub-band).
    #[default]
    Mode1_64kbps,
    /// Mode 2: 56 kbps (5 bits lower sub-band, 2 bits upper sub-band).
    Mode2_56kbps,
    /// Mode 3: 48 kbps (4 bits lower sub-band, 2 bits upper sub-band).
    Mode3_48kbps,
}

impl G722Mode {
    pub const fn bitrate_bps(self) -> u32 {
        match self {
            Self::Mode1_64kbps => 64_000,
            Self::Mode2_56kbps => 56_000,
            Self::Mode3_48kbps => 48_000,
        }
    }

    pub const fn lower_bits(self) -> u8 {
        match self {
            Self::Mode1_64kbps => 6,
            Self::Mode2_56kbps => 5,
            Self::Mode3_48kbps => 4,
        }
    }
}

/// Validated G.722 stream configuration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct G722Config {
    mode: G722Mode,
}

impl G722Config {
    /// Actual wideband decoded PCM sampling rate (Hz).
    pub const PCM_SAMPLE_RATE_HZ: u32 = 16_000;
    /// RFC 3551 §4.5.2 historical RTP timestamp clock rate (Hz).
    pub const RTP_CLOCK_RATE_HZ: u32 = 8_000;

    pub const fn new(mode: G722Mode) -> Self {
        Self { mode }
    }

    #[inline]
    pub const fn mode(self) -> G722Mode {
        self.mode
    }

    #[inline]
    pub const fn sample_rate(self) -> u32 {
        Self::PCM_SAMPLE_RATE_HZ
    }

    #[inline]
    pub const fn rtp_clock_rate(self) -> u32 {
        Self::RTP_CLOCK_RATE_HZ
    }

    #[inline]
    pub const fn channels(self) -> u8 {
        1
    }

    /// Number of 16 kHz PCM samples represented by `octets` G.722 octets.
    #[inline]
    pub const fn pcm_samples_for_octets(octets: usize) -> usize {
        octets * 2
    }
}

wire_codec::value_table! {
    HighBandInterval, "g722.ih", media_standards::G722_1988, "Table 21",
    [
        (Exact(0), Assigned, "Negative 2", "Negative high-band prediction error, outer quantizer interval."),
        (Exact(1), Assigned, "Negative 1", "Negative high-band prediction error, inner quantizer interval."),
        (Exact(2), Assigned, "Positive 2", "Nonnegative high-band prediction error, outer quantizer interval."),
        (Exact(3), Assigned, "Positive 1", "Nonnegative high-band prediction error, inner quantizer interval."),
    ]
}

/// One 8-bit ITU-T G.722 SB-ADPCM codeword.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "g722_codeword", spec = media_standards::G722_1988, syntax = "2")]
#[wire_scope(fields, doc = "Packed 8-bit SB-ADPCM codeword bitfields.")]
pub struct G722Codeword {
    /// Two-bit upper sub-band quantized codeword.
    #[wire(values = HighBandInterval)]
    pub ih: u8,
    /// Low-band field. Modes 1, 2 and 3 use the top 6, 5 and 4 bits respectively for audio.
    /// In the lower-rate modes the remaining low bits carry auxiliary data.
    #[wire(
        domain = Contextual,
        reference(spec = media_standards::G722_1988, clause = "Table 18", role = table),
        reference(spec = media_standards::G722_1988, clause = "Table 19", role = table),
        reference(spec = media_standards::G722_1988, clause = "Table 17", role = table)
    )]
    pub il: u8,
}

impl G722Codeword {
    pub const LEN: usize = 1;

    pub const fn to_byte(self) -> u8 {
        ((self.ih & 0x03) << 6) | (self.il & 0x3F)
    }
}

impl WireInspect for G722Codeword {
    type Error = G722Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> G722Result<Self> {
        let f = &Self::F;
        c.msb_fields::<1, _, _, G722Error, _>(f.fields, |b| {
            let ih = b.u8_bits(f.ih, 2)?;
            let il = b.u8_bits(f.il, 6)?;
            Ok(Self { ih, il })
        })
    }
}

impl WireDecode for G722Codeword {
    type Error = G722Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> G722Result<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for G722Codeword {
    type Error = G722Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> G722Result<()> {
        writer.write_u8(self.to_byte());
        Ok(())
    }
}

/// Non-empty frame of G.722 SB-ADPCM codewords.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "g722_frame", spec = media_standards::G722_1988, syntax = "2")]
pub struct G722Frame {
    /// Sequence of encoded 8-bit G.722 SB-ADPCM codeword octets.
    #[wire(domain = Bytes)]
    pub codewords: Bytes,
}

impl WireInspect for G722Frame {
    type Error = G722Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> G722Result<Self> {
        let len = c.remaining();
        if len == 0 {
            return Err(G722Error::EmptyPayload);
        }
        Ok(Self {
            codewords: c.bytes(Self::F.codewords, len)?,
        })
    }
}

impl WireDecode for G722Frame {
    type Error = G722Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> G722Result<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for G722Frame {
    type Error = G722Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> G722Result<()> {
        if self.codewords.is_empty() {
            return Err(G722Error::EmptyPayload);
        }
        writer.write_slice(&self.codewords);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    #[test]
    fn high_band_intervals_are_fixed_while_low_band_precision_depends_on_mode() {
        for (code, expected) in [
            (0x00, "Negative 2"),
            (0x40, "Negative 1"),
            (0x80, "Positive 2"),
            (0xc0, "Positive 1"),
        ] {
            let report = G722Codeword::inspect_slice(&[code | 0x3f]);
            assert_eq!(report.parsed.unwrap().il, 0x3f);
            let ih = report.tree.find_by_path("fields.ih").unwrap();
            assert_eq!(ih.value_info().unwrap().label, expected);
            let il = report.tree.find_by_path("fields.il").unwrap();
            assert_eq!(
                il.desc.semantics.domain,
                Some(wire_codec::ValueDomain::Contextual)
            );
            assert!(il.value_info().is_none());
        }
    }

    #[test]
    fn g722_rates_and_wire_inspect() {
        let cfg = G722Config::default();
        assert_eq!(cfg.sample_rate(), 16_000);
        assert_eq!(cfg.rtp_clock_rate(), 8_000);
        assert_eq!(cfg.channels(), 1);
        assert_eq!(G722Config::pcm_samples_for_octets(160), 320);

        let report = G722Codeword::inspect_slice(&[0b10_110101]);
        let cw = report.parsed.unwrap();
        assert_eq!(cw.ih, 2);
        assert_eq!(cw.il, 0b110101);
        assert_eq!(cw.to_byte(), 0b10_110101);
        for (path, start, end, val) in [("fields.ih", 0, 2, 2), ("fields.il", 2, 8, 0b110101)] {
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
        let frame = G722Frame::inspect_slice(&[0x00, 0x40, 0x80, 0xc0]);
        let bytes = frame.tree.find_by_path("codewords").unwrap();
        assert_eq!(
            bytes.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Bytes)
        );
        assert_eq!(bytes.span.byte_range(), 0..4);
        assert!(matches!(
            G722Frame::inspect_slice(&[]).parsed,
            Err(G722Error::EmptyPayload)
        ));
    }

    #[cfg(feature = "decode")]
    #[test]
    fn g722_encode_decode_preserves_sine_correlation() {
        let mut enc = G722Encoder::default();
        let mut dec = G722Decoder::new(G722Mode::Mode1_64kbps);
        let n = 640usize; // 40ms @ 16kHz
        let pcm: Vec<i16> = (0..n)
            .map(|i| {
                let phase = 2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 16_000.0;
                (phase.sin() * 8_000.0) as i16
            })
            .collect();
        let mut encoded = Vec::new();
        enc.encode(&pcm, &mut encoded);
        assert_eq!(encoded.len(), n / 2);

        let mut decoded = Vec::new();
        dec.decode(&encoded, &mut decoded);
        assert_eq!(decoded.len(), n);

        // Account for 22-sample QMF filter delay and confirm strong correlation.
        let delay = 22usize;
        let len = n - delay - 32;
        let mut num = 0.0f64;
        let mut den_a = 0.0f64;
        let mut den_b = 0.0f64;
        for i in 0..len {
            let a = pcm[i] as f64;
            let b = decoded[i + delay] as f64;
            num += a * b;
            den_a += a * a;
            den_b += b * b;
        }
        let corr = num / (den_a.sqrt() * den_b.sqrt());
        assert!(corr > 0.9, "expected strong G.722 correlation, got {corr}");
    }
}
