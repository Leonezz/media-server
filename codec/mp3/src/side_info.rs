use wire_codec::{BitCursor, InspectLabel, WireSchema};

use crate::{Mp3Config, Mp3Error, MpegVersion};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "mp3.block_type",
    spec = media_standards::ISO_11172_3_1993,
    clause = "2.4.2.7"
)]
pub enum BlockType {
    /// Long-to-short transition window.
    #[inspect(value = 1)]
    Start,
    /// Three consecutive short transform windows.
    #[inspect(value = 2)]
    Short,
    /// Short-to-long transition window.
    #[inspect(value = 3)]
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    Long {
        table_select: [u8; 3],
        region0_count: u8,
        region1_count: u8,
    },
    Switched {
        block_type: BlockType,
        mixed_block_flag: bool,
        table_select: [u8; 2],
        subblock_gain: [u8; 3],
    },
}

// Keep the escape widths used by the decoder and by inspection in one list.
// The side information remains inspectable without the optional decoder.
macro_rules! pair_codebooks {
    ($($id:literal => $width:literal),+ $(,)?) => {
        wire_codec::value_table! {
            pub(crate) PairCodebook, "mp3.table_select", media_standards::ISO_11172_3_1993, "Table B.7",
            [
                (Exact(0), Assigned, "Table 0", "Both values are zero and consume no Huffman bits."),
                (Exact(1), Assigned, "Table 1", "Pair magnitudes from 0 to 1."),
                (Exact(2), Assigned, "Table 2", "Pair magnitudes from 0 to 2."),
                (Exact(3), Assigned, "Table 3", "Pair magnitudes from 0 to 2."),
                (Exact(4), Reserved, "Reserved", "No pair codebook is assigned."),
                (Exact(5), Assigned, "Table 5", "Pair magnitudes from 0 to 3."),
                (Exact(6), Assigned, "Table 6", "Pair magnitudes from 0 to 3."),
                (Exact(7), Assigned, "Table 7", "Pair magnitudes from 0 to 5."),
                (Exact(8), Assigned, "Table 8", "Pair magnitudes from 0 to 5."),
                (Exact(9), Assigned, "Table 9", "Pair magnitudes from 0 to 5."),
                (Exact(10), Assigned, "Table 10", "Pair magnitudes from 0 to 7."),
                (Exact(11), Assigned, "Table 11", "Pair magnitudes from 0 to 7."),
                (Exact(12), Assigned, "Table 12", "Pair magnitudes from 0 to 7."),
                (Exact(13), Assigned, "Table 13", "Pair magnitudes from 0 to 15 without escape bits."),
                (Exact(14), Reserved, "Reserved", "No pair codebook is assigned."),
                (Exact(15), Assigned, "Table 15", "Pair magnitudes from 0 to 15 without escape bits."),
                $((Exact($id), Assigned, concat!("Table ", stringify!($id)),
                    concat!("Extend each magnitude of 15 with linbits = ", stringify!($width), ".")),)+
            ]
        }

        #[cfg(feature = "decode")]
        impl PairCodebook {
            pub(crate) const fn linbits(id: u8) -> usize {
                match id {
                    $($id => $width,)+
                    _ => 0,
                }
            }
        }
    };
}

pair_codebooks! {
    16 => 1, 17 => 2, 18 => 3, 19 => 4, 20 => 6, 21 => 8, 22 => 10, 23 => 13,
    24 => 4, 25 => 5, 26 => 6, 27 => 7, 28 => 8, 29 => 9, 30 => 11, 31 => 13,
}

wire_codec::value_table! {
    Count1Codebook, "mp3.count1table_select", media_standards::ISO_11172_3_1993, "Table B.7",
    [
        (Exact(0), Assigned, "Table A", "Use Huffman book 32 for count1 quadruples."),
        (Exact(1), Assigned, "Table B", "Use Huffman book 33 for count1 quadruples."),
    ]
}

wire_codec::value_table! {
    ScalefactorScale, "mp3.scalefac_scale", media_standards::ISO_11172_3_1993, "2.4.3.4.7",
    [
        (Exact(0), Assigned, "Half step", "Multiply each scalefactor by 0.5 in the base-2 attenuation exponent."),
        (Exact(1), Assigned, "Full step", "Use each scalefactor directly in the base-2 attenuation exponent."),
    ]
}

/// Layer III side information for one channel within one 576-sample granule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.2.7",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.1.7", role = syntax),
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.7", role = semantics)
)]
#[wire_transient(
    window_switching_flag,
    domain = Flag,
    doc = "Flag selecting switched MDCT windowing (1: reads block_type, mixed_block_flag, two table_select entries, and three subblock_gain entries; 0: reads three table_select entries, region0_count, and region1_count)."
)]
#[wire_transient(
    block_type,
    values = BlockType,
    doc = "Two-bit switched window type (1 = start, 2 = short, 3 = stop), present when window_switching_flag is set.",
    constraint = "2.4.2.7",
    note = "Value 0 is forbidden when window_switching_flag is 1."
)]
#[wire_transient(
    mixed_block_flag,
    domain = Flag,
    doc = "Flag selecting long windows for the lowest subbands (bands 0..8 in MPEG-1, 0..6 in MPEG-2 LSF and MPEG-2.5) and short windows above, present when window_switching_flag is set.",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.3.2", role = semantics)
)]
#[wire_scope(
    table_select,
    doc = "Indexed Huffman table selector entry (3 entries for long windows, 2 entries for switched windows)."
)]
#[wire_transient(
    index,
    values = PairCodebook,
    doc = "Five-bit Huffman codebook table number (0..=31; 0 skips region with zeros, 4 and 14 are reserved).",
    semantics = "2.4.3.4.6",
    reference(spec = media_standards::ISO_11172_3_1993, clause = "Table B.7", role = table)
)]
#[wire_scope(
    subblock_gain,
    doc = "Indexed per-short-window gain offset entry (indices 0..=2), present when window_switching_flag is set."
)]
#[wire_transient(
    gain,
    domain = Numeric,
    doc = "Three-bit gain offset for one short window, subtracting 8 * gain from the requantization exponent.",
    semantics = "2.4.3.4.7"
)]
#[wire_transient(
    region0_count,
    domain = Numeric,
    doc = "Four-bit count minus one of scalefactor bands in big_values region 0 (long windows only)."
)]
#[wire_transient(
    region1_count,
    domain = Numeric,
    doc = "Three-bit count minus one of scalefactor bands in big_values region 1 (long windows only)."
)]
pub struct GranuleChannel {
    /// Twelve-bit combined bit length of scalefactors (part 2) and Huffman-coded spectral data (part 3) for this granule/channel.
    #[wire(
        domain = Numeric,
        unit = "bits",
        constraint = "2.4.2.7",
        note = "Cumulative part2_3_length across all granules and channels in the frame must not exceed (main_data_begin + physical main_data bytes) * 8."
    )]
    pub part2_3_length: u16,
    /// Nine-bit count of spectral line pairs coded in the big_values region (2 * big_values lines).
    #[wire(
        domain = Numeric,
        constraint = "2.4.2.7",
        note = "Valid values are 0..=288 (at most 576 spectral lines)."
    )]
    pub big_values: u16,
    /// Eight-bit logarithmic quantizer step size offset (2^((global_gain - 210) / 4)) applied across this granule/channel.
    #[wire(domain = Numeric, semantics = "2.4.3.4.7")]
    pub global_gain: u8,
    /// Scalefactor bit-width selector (4 bits indexing slen1/slen2 in MPEG-1; 9 bits encoding four partition widths, intensity mode, and preflag in MPEG-2 LSF and MPEG-2.5).
    #[wire(
        domain = Contextual,
        semantics = "2.4.2.7",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.7", role = semantics),
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.3.2", role = semantics)
    )]
    pub scalefac_compress: u16,
    #[wire(skip)]
    pub window: Window,
    /// One-bit high-frequency pre-emphasis table enable flag, transmitted explicitly only in MPEG-1 (in MPEG-2 LSF and MPEG-2.5 derived from scalefac_compress).
    #[wire(
        domain = Flag,
        direct_only,
        spec = media_standards::ISO_11172_3_1993,
        syntax = "2.4.1.7",
        semantics = "2.4.3.4.7"
    )]
    pub preflag: Option<bool>,
    /// Scalefactor step size selector (0 = 0.5-step / sqrt(2) multiplier, 1 = 1.0-step / 2x multiplier per scalefactor unit).
    #[wire(values = ScalefactorScale, semantics = "2.4.3.4.7")]
    pub scalefac_scale: bool,
    /// Quadruple (count1) Huffman table selector (0 = table A / book 32, 1 = table B / book 33).
    #[wire(
        values = Count1Codebook,
        semantics = "2.4.3.4.6",
        reference(spec = media_standards::ISO_11172_3_1993, clause = "Table B.7", role = table)
    )]
    pub count1table_select: bool,
}

impl GranuleChannel {
    fn tables<const N: usize>(b: &mut impl BitCursor) -> Result<[u8; N], Mp3Error> {
        let mut tables = [0; N];
        for (i, index) in tables.iter_mut().enumerate() {
            *index = b.scope_indexed(Self::F.table_select, i as u32, |b| {
                b.u8_bits(Self::F.index, 5)
            })?;
        }
        Ok(tables)
    }

    fn decode(
        b: &mut impl BitCursor,
        mpeg1: bool,
        used_bits: &mut usize,
        available_bits: usize,
    ) -> Result<Self, Mp3Error> {
        let f = &Self::F;
        let part2_3_length = b.try_map_bits(f.part2_3_length, 12, |n| {
            // Up to four 12-bit lengths, in granule/channel order.
            *used_bits += n as usize;
            if *used_bits > available_bits {
                return Err(Mp3Error::MainDataOverflow {
                    required_bits: *used_bits,
                    available_bits,
                });
            }
            Ok(n as u16)
        })?;
        let big_values = b.try_map_bits(f.big_values, 9, |n| {
            if n > 288 {
                Err(Mp3Error::InvalidBigValues(n as u16))
            } else {
                Ok(n as u16)
            }
        })?;
        let global_gain = b.u8_bits(f.global_gain, 8)?;
        let scalefac_compress = b.u16_bits(f.scalefac_compress, if mpeg1 { 4 } else { 9 })?;
        let window = if b.bit(f.window_switching_flag)? {
            let block_type = b.try_map_bits(f.block_type, 2, |v| match v {
                1 => Ok(BlockType::Start),
                2 => Ok(BlockType::Short),
                3 => Ok(BlockType::Stop),
                _ => Err(Mp3Error::InvalidBlockType),
            })?;
            let mixed_block_flag = b.bit(f.mixed_block_flag)?;
            let table_select = Self::tables(b)?;
            let mut subblock_gain = [0; 3];
            for (i, gain) in subblock_gain.iter_mut().enumerate() {
                *gain = b.scope_indexed(f.subblock_gain, i as u32, |b| b.u8_bits(f.gain, 3))?;
            }
            Window::Switched {
                block_type,
                mixed_block_flag,
                table_select,
                subblock_gain,
            }
        } else {
            Window::Long {
                table_select: Self::tables(b)?,
                region0_count: b.u8_bits(f.region0_count, 4)?,
                region1_count: b.u8_bits(f.region1_count, 3)?,
            }
        };
        Ok(Self {
            part2_3_length,
            big_values,
            global_gain,
            scalefac_compress,
            window,
            preflag: if mpeg1 { Some(b.bit(f.preflag)?) } else { None },
            scalefac_scale: b.bit(f.scalefac_scale)?,
            count1table_select: b.bit(f.count1table_select)?,
        })
    }
}

/// Layer III frame side information carrying bit-reservoir back-pointer, private bits, MPEG-1 scalefactor reuse flags, and per-granule/channel parameters.
///
/// MPEG-1 uses two granules with optional scalefactor reuse. MPEG-2 LSF and MPEG-2.5 use only the first granule and encode the back-pointer in eight bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.2.7",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.1.7", role = syntax),
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.7", role = semantics)
)]
#[wire_scope(
    scfsi,
    direct_only,
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.2.7",
    doc = "Per-channel scalefactor selection information (scfsi) group, present only in MPEG-1."
)]
#[wire_scope(
    band_group,
    direct_only,
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.2.7",
    doc = "Indexed MPEG-1 scalefactor band group (0..=3) sharing one reuse decision between granule 0 and granule 1."
)]
#[wire_transient(
    reuse,
    domain = Flag,
    direct_only,
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.2.7",
    doc = "One-bit scfsi flag: when set on MPEG-1 long windows, granule 1 reuses granule 0's scalefactors for this band group."
)]
#[wire_scope(
    granule,
    doc = "Indexed granule side-information block (granules 0..=1 in MPEG-1; granule 0 only in MPEG-2 LSF and MPEG-2.5)."
)]
#[wire_scope(
    channel,
    doc = "Indexed channel side-information block within a granule (channel 0 for mono; channels 0..=1 for two-channel modes)."
)]
pub struct SideInfo {
    /// Negative byte offset into the bit reservoir pointing to the start of this frame's main_data (9 bits, 0..=511 in MPEG-1; 8 bits, 0..=255 in MPEG-2 LSF and MPEG-2.5).
    #[wire(
        domain = Numeric,
        unit = "bytes",
        semantics = "2.4.2.7",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.7", role = semantics)
    )]
    pub main_data_begin: u16,
    /// Bits whose meaning is defined by the application (5 bits MPEG-1 mono, 3 bits MPEG-1 stereo, 1 bit MPEG-2/2.5 mono, 2 bits MPEG-2/2.5 stereo).
    #[wire(domain = Contextual)]
    pub private_bits: u8,
    #[wire(skip)]
    pub scalefactor_reuse: [Option<[bool; 4]>; 2],
    /// Indexed by granule then channel. Absent entries have no wire bits.
    #[wire(skip)]
    pub granules: [[Option<GranuleChannel>; 2]; 2],
}

impl SideInfo {
    pub(crate) fn decode(
        b: &mut impl BitCursor,
        config: Mp3Config,
        data_len: usize,
    ) -> Result<Self, Mp3Error> {
        let f = &Self::F;
        let mpeg1 = config.version() == MpegVersion::Mpeg1;
        let channels = config.channels() as usize;
        let main_data_begin = b.u16_bits(f.main_data_begin, if mpeg1 { 9 } else { 8 })?;
        let private_width = match (mpeg1, channels) {
            (true, 1) => 5,
            (true, _) => 3,
            (false, 1) => 1,
            (false, _) => 2,
        };
        let private_bits = b.u8_bits(f.private_bits, private_width)?;
        let mut scalefactor_reuse = [None; 2];
        if mpeg1 {
            for (ch, flags) in scalefactor_reuse[..channels].iter_mut().enumerate() {
                *flags = Some(b.scope_indexed(f.scfsi, ch as u32, |b| {
                    let mut flags = [false; 4];
                    for (i, flag) in flags.iter_mut().enumerate() {
                        *flag = b.scope_indexed(f.band_group, i as u32, |b| b.bit(f.reuse))?;
                    }
                    Ok::<_, Mp3Error>(flags)
                })?);
            }
        }
        let mut granules = [[None; 2]; 2];
        let count = if mpeg1 { 2 } else { 1 };
        let available_bits = (main_data_begin as usize + data_len) * 8;
        let mut used_bits = 0;
        for (gr, granule) in granules[..count].iter_mut().enumerate() {
            b.scope_indexed(f.granule, gr as u32, |b| {
                for (ch, channel) in granule[..channels].iter_mut().enumerate() {
                    *channel = Some(b.scope_indexed(f.channel, ch as u32, |b| {
                        GranuleChannel::decode(b, mpeg1, &mut used_bits, available_bits)
                    })?);
                }
                Ok::<_, Mp3Error>(())
            })?;
        }
        Ok(Self {
            main_data_begin,
            private_bits,
            scalefactor_reuse,
            granules,
        })
    }
}
