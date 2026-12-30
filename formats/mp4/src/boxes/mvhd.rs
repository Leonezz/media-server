use std::num::NonZeroU32;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

pub const IDENTITY_MATRIX: [i32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// `MovieHeaderBox` (`mvhd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mvhd", spec = media_standards::ISO_14496_12_2026, syntax = "8.2.2.2")]
#[wire_transient(reserved_16, domain = Reserved, doc = "2-byte reserved zero padding following volume.")]
#[wire_transient(
    reserved_64,
    domain = Reserved,
    doc = "8-byte reserved zero padding preceding the transformation matrix."
)]
#[wire_transient(
    pre_defined,
    domain = Fixed,
    doc = "24-byte pre-defined zero block between matrix and next_track_id."
)]
pub struct MovieHeaderBox {
    /// FullBox header. Version 0 uses 32-bit and version 1 uses 64-bit timestamps and duration.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Movie creation time in seconds since midnight 1904-01-01 UTC (32-bit in version 0, 64-bit in version 1).
    #[wire(domain = Numeric)]
    pub creation_time: u64,
    /// Movie last modification time in seconds since midnight 1904-01-01 UTC (32-bit in version 0, 64-bit in version 1).
    #[wire(domain = Numeric)]
    pub modification_time: u64,
    /// Nonzero movie clock frequency in ticks per second used by mvhd, tkhd, and elst durations.
    #[wire(domain = Numeric, unit = "ticks/s")]
    pub timescale: NonZeroU32,
    /// Presentation duration of the longest track in movie timescale ticks (32-bit in version 0, 64-bit in version 1).
    #[wire(domain = Numeric, unit = "ticks")]
    pub duration: u64,
    /// Preferred playback rate as a signed 16.16 fixed-point value (0x00010000 for 1.0 normal speed).
    #[wire(domain = Numeric, hex)]
    pub rate: i32,
    /// Preferred playback volume as a signed 8.8 fixed-point value (0x0100 for 1.0 full volume).
    #[wire(domain = Numeric, hex)]
    pub volume: i16,
    /// Nine 32-bit entries (indexed 0..9) forming the 3x3 video transformation matrix (16.16, last column 2.30 fixed-point).
    #[wire(domain = Numeric, hex)]
    pub matrix: [i32; 9],
    /// Nonzero integer greater than every track_id currently in the movie, reserved for the next added track.
    #[wire(domain = Identifier)]
    pub next_track_id: u32,
}

impl Default for MovieHeaderBox {
    fn default() -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            creation_time: 0,
            modification_time: 0,
            timescale: NonZeroU32::new(1000).expect("non-zero"),
            duration: 0,
            rate: 0x0001_0000,
            volume: 0x0100,
            matrix: IDENTITY_MATRIX,
            next_track_id: 1,
        }
    }
}

impl WireInspect for MovieHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::MVHD)
        })?;
        let (creation_time, modification_time, timescale, duration) = if full_header.version == 0 {
            let ct = u64::from(c.u32_be(f.creation_time)?);
            let mt = u64::from(c.u32_be(f.modification_time)?);
            let ts = c.try_map_u32_be(f.timescale, |raw| {
                NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                    box_type: FourCC::MVHD,
                    field: "timescale",
                    reason: "mvhd timescale cannot be zero".to_owned(),
                })
            })?;
            let dur = u64::from(c.u32_be(f.duration)?);
            (ct, mt, ts, dur)
        } else {
            let ct = c.u64_be(f.creation_time)?;
            let mt = c.u64_be(f.modification_time)?;
            let ts = c.try_map_u32_be(f.timescale, |raw| {
                NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                    box_type: FourCC::MVHD,
                    field: "timescale",
                    reason: "mvhd timescale cannot be zero".to_owned(),
                })
            })?;
            let dur = c.u64_be(f.duration)?;
            (ct, mt, ts, dur)
        };
        let rate = c.i32_be(f.rate)?;
        let volume = c.i16_be(f.volume)?;
        c.advance(f.reserved_16, 2)?;
        c.advance(f.reserved_64, 8)?;
        let mut matrix = [0i32; 9];
        for (idx, entry) in matrix.iter_mut().enumerate() {
            *entry = c.i32_be_indexed(f.matrix, idx as u32)?;
        }
        c.advance(f.pre_defined, 24)?;
        let next_track_id = c.try_map_u32_be(f.next_track_id, |id| {
            nonzero_track_id(FourCC::MVHD, "next_track_id", id)
        })?;

        Ok(Self {
            full_header,
            creation_time,
            modification_time,
            timescale,
            duration,
            rate,
            volume,
            matrix,
            next_track_id,
        })
    }
}

impl WireDecode for MovieHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

pub(super) fn nonzero_track_id(
    box_type: FourCC,
    field: &'static str,
    id: u32,
) -> Result<u32, Mp4FormatError> {
    if id == 0 {
        return Err(Mp4FormatError::InvalidField {
            box_type,
            field,
            reason: "track identifier must be nonzero".to_owned(),
        });
    }
    Ok(id)
}

// mvhd, tkhd and mdhd use the same paired timestamps and duration widths.
// Only the intervening fields (timescale or track ID and padding) differ.
pub(super) fn write_header_times(
    writer: &mut ByteWriter<'_>,
    header: FullBoxHeader,
    box_type: FourCC,
    [creation, modification, duration]: [u64; 3],
    write_middle: impl FnOnce(&mut ByteWriter<'_>),
) -> Result<(), Mp4FormatError> {
    let version = FullBoxHeader::require_v0_v1(box_type, header.version)?;
    if version == 0 {
        let narrow = |field, value| {
            u32::try_from(value).map_err(|_| Mp4FormatError::InvalidField {
                box_type,
                field,
                reason: format!("value {value} exceeds the 32-bit version 0 time field"),
            })
        };
        let creation = narrow("creation_time", creation)?;
        let modification = narrow("modification_time", modification)?;
        let duration = narrow("duration", duration)?;
        header.encode(writer)?;
        writer.write_u32_be(creation);
        writer.write_u32_be(modification);
        write_middle(writer);
        writer.write_u32_be(duration);
    } else {
        header.encode(writer)?;
        writer.write_u64_be(creation);
        writer.write_u64_be(modification);
        write_middle(writer);
        writer.write_u64_be(duration);
    }
    Ok(())
}

impl WireEncode for MovieHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        nonzero_track_id(FourCC::MVHD, "next_track_id", self.next_track_id)?;
        write_header_times(
            writer,
            self.full_header,
            FourCC::MVHD,
            [self.creation_time, self.modification_time, self.duration],
            |w| w.write_u32_be(self.timescale.get()),
        )?;
        writer.write_i32_be(self.rate);
        writer.write_i16_be(self.volume);
        writer.write_u16_be(0);
        writer.write_u64_be(0);
        for entry in &self.matrix {
            writer.write_i32_be(*entry);
        }
        writer.write_slice(&[0u8; 24]);
        writer.write_u32_be(self.next_track_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use wire_codec::{NodeStatus, SyntaxValue};

    use super::*;
    use crate::boxes::{MediaHeaderBox, TrackHeaderBox};

    #[test]
    fn zero_track_identifiers_are_invalid_at_their_wire_offsets() {
        let mut raw = [0u8; 100];
        raw[15] = 1; // timescale
        let movie = MovieHeaderBox::inspect_slice(&raw);
        let track = TrackHeaderBox::inspect_slice(&[0; 84]);
        for (report, name, range) in [
            (&movie.tree, "next_track_id", 96..100),
            (&track.tree, "track_id", 12..16),
        ] {
            let node = report.find_by_path(name).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.value, SyntaxValue::UInt(0));
        }
        for error in [
            movie.parsed.unwrap_err(),
            MovieHeaderBox::decode_exact(&raw[..]).unwrap_err(),
            MovieHeaderBox {
                next_track_id: 0,
                ..Default::default()
            }
            .encode_to_bytes()
            .unwrap_err(),
            track.parsed.unwrap_err(),
            TrackHeaderBox::decode_exact(&[0u8; 84][..]).unwrap_err(),
            TrackHeaderBox::default_audio(0, 1)
                .encode_to_bytes()
                .unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::InvalidField {
                    field: "track_id" | "next_track_id",
                    ..
                }
            ));
        }
    }

    #[test]
    fn time_headers_never_narrow_version_zero_values_or_emit_a_partial_header() {
        let large = 1u64 << 32;
        let mut output = BytesMut::from(&b"prefix"[..]);
        let movie = MovieHeaderBox {
            creation_time: large,
            ..Default::default()
        };
        let media = MediaHeaderBox {
            modification_time: large,
            ..Default::default()
        };
        let mut track = TrackHeaderBox::default_audio(1, large);
        assert_eq!(track.full_header.version, 1);
        let encoded = track.encode_to_bytes().unwrap();
        assert_eq!(&encoded[28..36], &large.to_be_bytes());
        let report = TrackHeaderBox::inspect_slice(&encoded);
        assert_eq!(report.parsed.unwrap(), track);
        let dur = report.tree.find_by_path("duration").unwrap();
        assert_eq!(dur.span.byte_range(), 28..36);
        assert_eq!(dur.value, SyntaxValue::UInt(large));
        track.full_header.version = 0;
        for (error, kind, name) in [
            (
                movie.encode(&mut ByteWriter::new(&mut output)).unwrap_err(),
                FourCC::MVHD,
                "creation_time",
            ),
            (
                media.encode(&mut ByteWriter::new(&mut output)).unwrap_err(),
                FourCC::MDHD,
                "modification_time",
            ),
            (
                track.encode(&mut ByteWriter::new(&mut output)).unwrap_err(),
                FourCC::TKHD,
                "duration",
            ),
        ] {
            assert!(
                matches!(error, Mp4FormatError::InvalidField {box_type,field,..} if box_type == kind && field == name)
            );
        }
        assert_eq!(output.as_ref(), b"prefix");
        let raw = [2, 0, 0, 0];
        let report = MediaHeaderBox::inspect_slice(&raw);
        for error in [
            report.parsed.unwrap_err(),
            MediaHeaderBox::decode_exact(raw.as_slice()).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::MDHD,
                    version: 2
                }
            ));
        }
        assert_eq!(
            report
                .tree
                .find_by_path("full_header.version")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
    }
}
