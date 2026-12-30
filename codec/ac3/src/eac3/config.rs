//! An EC3SpecificBox describes up to eight independent substreams.
//! Preserve additional reserved bytes as required by Annex F.6.2.
use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, BitWrite, ByteCursor, ByteReader, ByteWriter, MsbBitWriter, StructSchema,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use super::{Eac3Packet, bitstream_id, packet::channel_locations};
use crate::{
    Ac3Error,
    config::{
        FULL_BAND_CHANNELS, Karaoke, SAMPLE_RATES, ServiceBindings, ServiceMode, VoiceOver, checked,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex F.6.1", semantics = "Annex F.6.2")]
#[wire_transient(
    reserved,
    domain = Reserved,
    semantics = "Annex F.6.2.6",
    doc = "Reserved zero bit following the bitstream identification."
)]
#[wire_transient(
    reserved_2,
    domain = Reserved,
    semantics = "Annex F.6.2.11",
    doc = "Three reserved zero bits following the LFE indication."
)]
#[wire_transient(
    reserved_3,
    domain = Reserved,
    semantics = "Annex F.6.2.14",
    doc = "Reserved zero bit in place of the channel location mask when there are no dependent substreams."
)]
#[wire_transient(
    asvc,
    domain = Flag,
    semantics = "Annex F.6.2.7",
    doc = "Set for an associated service to be mixed with a main service, clear for a standalone main service."
)]
#[wire_transient(
    num_dep_sub,
    domain = Numeric,
    semantics = "Annex F.6.2.12",
    doc = "Number of dependent substreams associated with the independent substream."
)]
#[wire_transient(
    chan_loc,
    domain = Bitmask,
    semantics = "Annex F.6.2.13",
    table = "Table F.6.1",
    doc = "Additional speaker mask from LSB to MSB: Lc/Rc, Lrs/Rrs, Cs, Ts, Lsd/Rsd, Lw/Rw, Lvh/Rvh, Cvh, LFE2."
)]
pub struct IndependentSubstream {
    /// Sampling frequency code of the independent substream.
    #[wire(values = crate::config::SampleRate, table = "Table E.1.2", semantics = "Annex F.6.2.4")]
    fscod: u8,
    /// Bitstream identification value of the independent substream.
    #[wire(values = crate::config::BitstreamId, semantics = "Annex F.6.2.5")]
    pub bsid: u8,
    #[wire(skip)]
    pub associated_service: bool,
    /// Service type of the independent substream. Mode 7 depends on acmod.
    #[wire(
        contextual_values(ServiceMode, VoiceOver, Karaoke),
        semantics = "Annex F.6.2.8"
    )]
    pub bsmod: u8,
    /// Full-bandwidth channel arrangement of the independent substream.
    #[wire(values = crate::config::AudioCodingMode, semantics = "Annex F.6.2.9")]
    acmod: u8,
    /// Indicates a low-frequency effects channel in the independent substream.
    #[wire(domain = Flag, semantics = "Annex F.6.2.10")]
    pub lfeon: bool,
    #[wire(skip)]
    pub dependent_substreams: u8,
    #[wire(skip)]
    pub channel_locations: Option<u16>,
}

impl IndependentSubstream {
    pub const fn sample_rate(&self) -> u32 {
        SAMPLE_RATES[self.fscod as usize]
    }

    /// Channels in this independent stream, before any dependent streams.
    pub const fn channels(&self) -> u8 {
        FULL_BAND_CHANNELS[self.acmod as usize] + self.lfeon as u8
    }

    pub const fn acmod(&self) -> u8 {
        self.acmod
    }

    fn read(b: &mut impl BitCursor, first: Option<&Self>) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let fscod = b.try_map_bits(f.fscod, 2, |v| {
            let code = checked("fscod", v as u8, 2)?;
            if let Some(master) = first
                && code != master.fscod
            {
                return Err(Ac3Error::SubstreamRate {
                    expected: master.sample_rate(),
                    actual: SAMPLE_RATES[code as usize],
                });
            }
            Ok(code)
        })?;
        let bsid = b.try_map_bits(f.bsid, 5, bitstream_id)?;
        let zero = |v: u64| checked("reserved", v as u8, 0);
        b.try_map_bits(f.reserved, 1, zero)?;
        let associated_service = b.bit(f.asvc)?;
        const SERVICE: ServiceBindings = ServiceBindings::new(IndependentSubstream::F.bsmod);
        let (bsmod, acmod) = SERVICE.read_pair(b, f.acmod)?;
        let lfeon = b.bit(f.lfeon)?;
        b.try_map_bits(f.reserved_2, 3, zero)?;
        let dependent_substreams =
            b.try_map_bits(f.num_dep_sub, 4, |v| checked("num_dep_sub", v as u8, 8))?;
        let channel_locations = if dependent_substreams > 0 {
            Some(b.u16_bits(f.chan_loc, 9)?)
        } else {
            b.try_map_bits(f.reserved_3, 1, zero)?;
            None
        };
        Ok(Self {
            fscod,
            bsid,
            associated_service,
            bsmod,
            acmod,
            lfeon,
            dependent_substreams,
            channel_locations,
        })
    }

    fn write(&self, b: &mut MsbBitWriter) -> Result<(), Ac3Error> {
        b.write_bits(2, self.fscod.into())?;
        b.write_bits(5, self.bsid.into())?;
        b.write_bit(false);
        b.write_bit(self.associated_service);
        b.write_bits(3, self.bsmod.into())?;
        b.write_bits(3, self.acmod.into())?;
        b.write_bit(self.lfeon);
        b.write_bits(3, 0)?;
        b.write_bits(4, self.dependent_substreams.into())?;
        if let Some(loc) = self.channel_locations {
            b.write_bits(9, loc.into())?;
        } else {
            b.write_bit(false);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex F.6.1", semantics = "Annex F.6.2")]
#[wire(name = "ec3_specific_box")]
#[wire_scope(
    fields,
    doc = "Bit-packed data rate, substream count and independent substream descriptions."
)]
#[wire_scope(
    stream,
    doc = "One independent substream description including its dependent channel locations."
)]
#[wire_scope(extension, direct_only, spec = media_standards::ETSI_TS_103_420_V121, syntax = "Annex C.3.1", doc = "Extension indicator octet following all independent substream records.")]
#[wire_transient(
    num_ind_sub,
    domain = Numeric,
    semantics = "Annex F.6.2.3",
    doc = "Number of independent substreams minus one."
)]
#[wire_transient(reserved, domain = Reserved, direct_only, spec = media_standards::ETSI_TS_103_420_V121, syntax = "Annex C.3.1", doc = "Seven reserved bits preceding the Type A extension flag in the box.")]
#[wire_transient(flag_ec3_extension_type_a, domain = Flag, direct_only, spec = media_standards::ETSI_TS_103_420_V121, syntax = "Annex C.3.1", semantics = "Annex C.3.2.2", doc = "Indicates that the audio track carries the Enhanced AC-3 Type A object audio extension.")]
pub struct Eac3Config {
    /// Combined bit rate of all substreams in kilobits per second, using the maximum rate for variable-rate coding.
    #[wire(domain = Numeric, semantics = "Annex F.6.2.2")]
    data_rate: u16,
    #[wire(skip)]
    streams: Vec<IndependentSubstream>,
    #[wire(skip)]
    extension_flags: Option<u8>,
    /// Type A decoding complexity expressed as the total object count in the audio metadata.
    #[wire(domain = Numeric, direct_only, spec = media_standards::ETSI_TS_103_420_V121, syntax = "Annex C.3.1", semantics = "Annex C.3.2.3")]
    complexity_index_type_a: Option<u8>,
    /// Additional reserved bytes extending to the end of the EC3SpecificBox.
    #[wire(domain = Reserved, semantics = "Annex F.6.2.14")]
    reserved_bytes: Bytes,
}

impl Eac3Config {
    /// Annex F.6.2.2 sums the simultaneous substream rates, then takes
    /// the peak across time. A six-block sample can span several rates.
    /// Round once to integral kb/s after summing. At 44.1 kHz an encoder
    /// alternates adjacent word counts even for a constant nominal rate.
    fn packet_peak(packet: &Eac3Packet) -> Result<u16, Ac3Error> {
        const MAX_DATA_RATE: u64 = (1 << 13) - 1;
        let mut peak = 0;
        let mut first = 0;
        for group in packet.frames().chunk_by(|_, next| !next.is_primary()) {
            let bytes: u64 = group.iter().map(|frame| frame.frame_size() as u64).sum();
            let denominator = u64::from(group[0].samples_per_frame()) * 1000;
            let rate =
                (bytes * 8 * u64::from(packet.sample_rate()) + denominator / 2) / denominator;
            if rate > MAX_DATA_RATE {
                return Err(Ac3Error::Packet {
                    frame: first,
                    field: "data_rate",
                    actual: rate as u32,
                    expected: MAX_DATA_RATE as u32,
                });
            }
            peak = peak.max(rate);
            first += group.len();
        }
        Ok(peak as u16)
    }

    /// Prepare a larger peak for an already validated sample. Never reduce
    /// a declared maximum or replace service associations and extensions.
    pub fn raised_peak_for(&self, packet: &Eac3Packet) -> Result<Option<Self>, Ac3Error> {
        let data_rate = Self::packet_peak(packet)?;
        Ok((data_rate > self.data_rate).then(|| Self {
            data_rate,
            ..self.clone()
        }))
    }

    /// A repeated declaration cannot lower an observed peak. All other
    /// dec3 fields, including out-of-band extensions, must match exactly.
    pub fn covers_declaration(&self, other: &Self) -> bool {
        self.data_rate >= other.data_rate
            && self.streams == other.streams
            && self.extension_flags == other.extension_flags
            && self.complexity_index_type_a == other.complexity_index_type_a
            && self.reserved_bytes == other.reserved_bytes
    }

    /// Derive the service description from a bounded in-band access unit.
    /// Annex F.6.2.7's association with an external main programme cannot
    /// be inferred from BSI. Never replace a container's dec3 with this value.
    pub fn from_packet(packet: &Eac3Packet) -> Result<Self, Ac3Error> {
        let data_rate = Self::packet_peak(packet)?;
        let streams = packet
            .services()
            .map(|(_, frame, dependent)| {
                let bsi = frame.bsi();
                IndependentSubstream {
                    fscod: bsi.decoder_config().fscod,
                    bsid: bsi.bsid,
                    associated_service: false,
                    bsmod: bsi.bsmod.unwrap_or(0),
                    acmod: bsi.acmod(),
                    lfeon: bsi.lfeon,
                    dependent_substreams: dependent.len() as u8,
                    channel_locations: (!dependent.is_empty())
                        .then(|| channel_locations(dependent)),
                }
            })
            .collect();
        let complexity_index_type_a = packet
            .frames()
            .iter()
            .filter_map(|frame| frame.bsi().complexity_index_type_a)
            .max();
        Ok(Self {
            data_rate,
            streams,
            extension_flags: complexity_index_type_a.map(|_| 1),
            complexity_index_type_a,
            reserved_bytes: Bytes::new(),
        })
    }

    /// Only compare fields carried by the syncframes. The maximum bit
    /// rate, service associations and reserved dec3 bytes are out of band.
    pub fn matches_inband(&self, inband: &Self) -> bool {
        self.streams.len() == inband.streams.len()
            && self
                .streams
                .iter()
                .zip(&inband.streams)
                .all(|(declared, actual)| {
                    IndependentSubstream {
                        associated_service: declared.associated_service,
                        ..*actual
                    } == *declared
                })
    }

    /// Independent substream zero is always present (Annex F.6.2.3).
    pub fn primary(&self) -> &IndependentSubstream {
        &self.streams[0]
    }

    pub fn retained_bytes(&self) -> usize {
        size_of_val(self.streams.as_slice()) + self.reserved_bytes.len()
    }

    pub const fn data_rate_kbps(&self) -> u16 {
        self.data_rate
    }
    pub fn streams(&self) -> &[IndependentSubstream] {
        &self.streams
    }
    /// ETSI TS 103 420 C.3. An object-audio declaration alone does not
    /// indicate that a decoder can render the object metadata.
    pub const fn complexity_index(&self) -> Option<u8> {
        self.complexity_index_type_a
    }
}

impl WireDecode for Eac3Config {
    type Error = Ac3Error;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, Ac3Error> {
        Self::decode_wire(c)
    }
}

impl WireInspect for Eac3Config {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Ac3Error> {
        let f = Self::F;
        // Two common bytes and at most eight four-byte stream records.
        let (data_rate, streams) = c.msb_prefix::<34, _, _, Ac3Error, _>(f.fields, |b| {
            let data_rate = b.u16_bits(f.data_rate, 13)?;
            let count = b.u8_bits(f.num_ind_sub, 3)? + 1;
            let mut streams = Vec::with_capacity(count.into());
            for i in 0..count {
                let stream = b.scope_indexed(f.stream, i.into(), |b| {
                    IndependentSubstream::read(b, streams.first())
                })?;
                streams.push(stream);
            }
            Ok((data_rate, streams))
        })?;
        let mut extension_flags = None;
        let mut complexity_index_type_a = None;
        if c.remaining() > 0 {
            let (reserved, present) = c.msb_fields::<1, _, _, Ac3Error, _>(f.extension, |b| {
                Ok((
                    b.u8_bits(f.reserved, 7)?,
                    b.bit(f.flag_ec3_extension_type_a)?,
                ))
            })?;
            extension_flags = Some((reserved << 1) | u8::from(present));
            if present {
                complexity_index_type_a = Some(c.try_map_u8(f.complexity_index_type_a, |v| {
                    checked("complexity_index_type_a", v, 16)
                })?);
            }
        }
        let reserved_bytes = if c.remaining() == 0 {
            Bytes::new()
        } else {
            c.bytes(f.reserved_bytes, c.remaining())?
        };
        Ok(Self {
            data_rate,
            streams,
            extension_flags,
            complexity_index_type_a,
            reserved_bytes,
        })
    }
}

impl WireEncode for Eac3Config {
    type Error = Ac3Error;
    fn encoded_size_hint(&self) -> usize {
        2 + self
            .streams
            .iter()
            .map(|x| 3 + usize::from(x.channel_locations.is_some()))
            .sum::<usize>()
            + usize::from(self.extension_flags.is_some())
            + usize::from(self.complexity_index_type_a.is_some())
            + self.reserved_bytes.len()
    }
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Ac3Error> {
        let mut bits = MsbBitWriter::new();
        bits.write_bits(13, self.data_rate.into())?;
        bits.write_bits(3, (self.streams.len() - 1) as u64)?;
        for stream in &self.streams {
            stream.write(&mut bits)?;
        }
        w.write_slice(&bits.into_vec());
        if let Some(flags) = self.extension_flags {
            w.write_u8(flags);
        }
        if let Some(index) = self.complexity_index_type_a {
            w.write_u8(index);
        }
        w.write_slice(&self.reserved_bytes);
        Ok(())
    }
}
