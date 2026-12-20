use wire_codec::{BitCursor, InspectLabel, WireSchema};

use crate::{Mp3Config, Mp3Error, MpegVersion};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum BlockType {
    Start,
    Short,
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

/// Side information for the 576 samples in one granule of one channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire_transient(window_switching_flag)]
#[wire_transient(block_type)]
#[wire_transient(mixed_block_flag)]
#[wire_scope(table_select)]
#[wire_transient(index)]
#[wire_scope(subblock_gain)]
#[wire_transient(gain)]
#[wire_transient(region0_count)]
#[wire_transient(region1_count)]
pub struct GranuleChannel {
    #[wire(unit = "bits")]
    pub part2_3_length: u16,
    pub big_values: u16,
    pub global_gain: u8,
    pub scalefac_compress: u16,
    #[wire(skip)]
    pub window: Window,
    /// Only MPEG-1 carries the preflag explicitly.
    pub preflag: Option<bool>,
    pub scalefac_scale: bool,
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

/// MPEG-1 uses two granules with optional scalefactor reuse. MPEG-2/2.5 use
/// only the first granule and encode the back-pointer in eight bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire_scope(scfsi)]
#[wire_scope(band_group)]
#[wire_transient(reuse)]
#[wire_scope(granule)]
#[wire_scope(channel)]
pub struct SideInfo {
    #[wire(unit = "bytes")]
    pub main_data_begin: u16,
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
