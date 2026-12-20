//! Open bitstream units (section 5.3): splitting a temporal unit into OBUs, and reading the `av1C` configuration
//! record that Matroska (CodecPrivate) and MP4 (the `av1C` box) carry.

use crate::Av1Error;
use crate::bits::leb128;

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_METADATA: u8 = 5;
pub const OBU_FRAME: u8 = 6;
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
pub const OBU_TILE_LIST: u8 = 8;
pub const OBU_PADDING: u8 = 15;

/// One OBU: its type, its layer, and its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Obu<'a> {
    pub kind: u8,
    pub has_extension: bool,
    pub temporal_id: u32,
    pub spatial_id: u32,
    pub payload: &'a [u8],
}

/// Reads the OBU at the start of `data` (the low-overhead format: each OBU with its size, or the rest of the data
/// for one without), giving it and how many bytes it took.
pub fn read(data: &[u8]) -> Result<(Obu<'_>, usize), Av1Error> {
    let Some(&header) = data.first() else {
        return Err(Av1Error::Truncated);
    };
    if header & 0x80 != 0 {
        return Err(Av1Error::Corrupt("an OBU's forbidden bit is set"));
    }
    let kind = (header >> 3) & 15;
    let has_extension = header & 4 != 0;
    let has_size = header & 2 != 0;
    let mut at = 1;
    let (mut temporal_id, mut spatial_id) = (0, 0);
    if has_extension {
        let Some(&ext) = data.get(1) else {
            return Err(Av1Error::Truncated);
        };
        temporal_id = u32::from(ext >> 5);
        spatial_id = u32::from((ext >> 3) & 3);
        at = 2;
    }
    let size = if has_size {
        let Some((size, len)) = leb128(&data[at..]) else {
            return Err(Av1Error::Truncated);
        };
        at += len;
        size
    } else {
        (data.len() - at) as u64
    };
    if size > (data.len() - at) as u64 {
        return Err(Av1Error::Truncated);
    }
    let end = at + size as usize;
    Ok((
        Obu {
            kind,
            has_extension,
            temporal_id,
            spatial_id,
            payload: &data[at..end],
        },
        end,
    ))
}

/// What an `av1C` configuration record says about a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av1Config<'a> {
    pub profile: u8,
    pub level_idx: u8,
    pub tier: u8,
    pub bit_depth: u8,
    pub monochrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    /// Frames of delay before the first is shown, when the record gives it.
    pub initial_presentation_delay: Option<u8>,
    /// OBUs (a sequence header, perhaps metadata) for the decoder before the first temporal unit.
    pub config_obus: &'a [u8],
}

/// Reads an `av1C` configuration record (AV1 Codec ISO Media File Format Binding, section 2.3).
pub fn read_av1c(data: &[u8]) -> Result<Av1Config<'_>, Av1Error> {
    if data.len() < 4 {
        return Err(Av1Error::Truncated);
    }
    if data[0] & 0x80 == 0 || data[0] & 0x7f != 1 {
        return Err(Av1Error::Unsupported(
            "its configuration record is a version this decoder doesn't know",
        ));
    }
    let high_bitdepth = data[2] & 0x40 != 0;
    let twelve_bit = data[2] & 0x20 != 0;
    Ok(Av1Config {
        profile: data[1] >> 5,
        level_idx: data[1] & 31,
        tier: data[2] >> 7,
        bit_depth: if twelve_bit {
            12
        } else if high_bitdepth {
            10
        } else {
            8
        },
        monochrome: data[2] & 0x10 != 0,
        subsampling_x: data[2] & 0x08 != 0,
        subsampling_y: data[2] & 0x04 != 0,
        chroma_sample_position: data[2] & 3,
        initial_presentation_delay: if data[3] & 0x10 != 0 {
            Some((data[3] & 15) + 1)
        } else {
            None
        },
        config_obus: &data[4..],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obus_are_split_by_their_sizes() {
        // A temporal delimiter (size 0), then a padding OBU with an extension and 3 bytes
        let data = [0x12, 0x00, 0x7e, 0b0110_1000, 0x03, 1, 2, 3, 0xaa];
        let (a, n) = read(&data).unwrap();
        assert_eq!((a.kind, n, a.payload.len()), (OBU_TEMPORAL_DELIMITER, 2, 0));
        let (b, m) = read(&data[n..]).unwrap();
        assert_eq!(
            (b.kind, b.has_extension, b.temporal_id, b.spatial_id),
            (OBU_PADDING, true, 3, 1)
        );
        assert_eq!((b.payload, m), (&[1u8, 2, 3][..], 6));
    }

    #[test]
    fn an_obu_without_a_size_takes_the_rest() {
        let data = [OBU_TILE_GROUP << 3, 9, 8, 7];
        let (o, n) = read(&data).unwrap();
        assert_eq!(
            (o.kind, o.payload, n),
            (OBU_TILE_GROUP, &[9u8, 8, 7][..], 4)
        );
    }

    #[test]
    fn damaged_obus_are_refused() {
        assert_eq!(read(&[]), Err(Av1Error::Truncated));
        assert!(read(&[0x80, 0]).is_err());
        assert_eq!(read(&[0x12, 0x05, 1]), Err(Av1Error::Truncated));
        assert_eq!(read(&[0x16]), Err(Av1Error::Truncated));
        assert_eq!(read(&[0x12, 0xff]), Err(Av1Error::Truncated));
    }

    #[test]
    fn configuration_records_are_read() {
        // Main profile, level 8, 10-bit 4:2:0, then a sequence header OBU's first bytes
        let record = [0x81, 0x08, 0x4c, 0x00, 0x0a, 0x0b, 0x00];
        let c = read_av1c(&record).unwrap();
        assert_eq!((c.profile, c.level_idx, c.tier, c.bit_depth), (0, 8, 0, 10));
        assert!(c.subsampling_x && c.subsampling_y && !c.monochrome);
        assert_eq!(c.config_obus, &[0x0a, 0x0b, 0x00]);
        assert!(read_av1c(&[0x81, 0]).is_err());
        assert!(read_av1c(&[0x02, 0, 0, 0]).is_err());
    }
}
