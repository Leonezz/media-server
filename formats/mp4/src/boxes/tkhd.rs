use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, SyntaxValue, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    boxes::mvhd::{IDENTITY_MATRIX, nonzero_track_id, write_header_times},
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::FullBoxHeader,
};

/// Flags defined for `tkhd` (ISO/IEC 14496-12 §8.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackHeaderFlags(pub u32);

impl TrackHeaderFlags {
    pub const ENABLED: u32 = 0x0000_0001;
    pub const IN_MOVIE: u32 = 0x0000_0002;
    /// Retained flag bit with no assigned preview semantics in this edition.
    pub const IN_PREVIEW: u32 = 0x0000_0004;
    pub const SIZE_IS_ASPECT_RATIO: u32 = 0x0000_0008;
}

/// `TrackHeaderBox` (`tkhd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tkhd", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.2.2")]
#[wire_transient(
    reserved_32,
    domain = Reserved,
    doc = "4-byte reserved zero field between track_id and duration."
)]
#[wire_transient(
    reserved_64,
    domain = Reserved,
    doc = "8-byte reserved zero field between duration and layer."
)]
#[wire_transient(
    reserved_16,
    domain = Reserved,
    doc = "2-byte reserved zero field between volume and matrix."
)]
#[wire_computed(
    width_px,
    domain = Numeric,
    unit = "px",
    doc = "Integer part of the declared 16.16 display width."
)]
#[wire_computed(
    height_px,
    domain = Numeric,
    unit = "px",
    doc = "Integer part of the declared 16.16 display height."
)]
pub struct TrackHeaderBox {
    /// Version 0 uses 32-bit times and duration, version 1 uses 64 bits. Flags 1 and 2 mark enabled and in-movie tracks. The former preview flag (4) is unassigned in this edition. Flag 8 makes width and height an aspect ratio.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Track creation time relative to the 1904 epoch.
    #[wire(domain = Numeric, unit = "seconds")]
    pub creation_time: u64,
    /// Most recent track modification relative to the 1904 epoch.
    #[wire(domain = Numeric, unit = "seconds")]
    pub modification_time: u64,
    /// Identifier of this track within the movie.
    #[wire(
        domain = Identifier,
        constraint = "8.3.2.3",
        note = "Must be nonzero and unique within the movie."
    )]
    pub track_id: u32,
    /// Track presentation duration in the movie timescale, after edits.
    #[wire(domain = Numeric, unit = "ticks", semantics = "8.3.2.3")]
    pub duration: u64,
    /// Front-to-back ordering of visual tracks. Lower values are closer.
    #[wire(domain = Numeric)]
    pub layer: i16,
    /// Nonzero values group tracks that are alternatives for playback.
    #[wire(domain = Identifier)]
    pub alternate_group: i16,
    /// Audio volume as a signed 8.8 fixed-point number.
    #[wire(domain = Numeric, hex)]
    pub volume: i16,
    /// Transformation from track coordinates to movie coordinates.
    #[wire(domain = Numeric, hex)]
    pub matrix: [i32; 9],
    /// 16.16 display width in pixels, or the horizontal aspect ratio component when flag 8 is set.
    #[wire(domain = Numeric, hex)]
    pub width_fixed: u32,
    /// 16.16 display height in pixels, or the vertical aspect ratio component when flag 8 is set.
    #[wire(domain = Numeric, hex)]
    pub height_fixed: u32,
}

impl TrackHeaderBox {
    pub fn default_video(track_id: u32, width: u16, height: u16, duration: u64) -> Self {
        Self {
            full_header: FullBoxHeader::new(
                u8::from(duration > u64::from(u32::MAX)),
                TrackHeaderFlags::ENABLED | TrackHeaderFlags::IN_MOVIE,
            ),
            creation_time: 0,
            modification_time: 0,
            track_id,
            duration,
            layer: 0,
            alternate_group: 0,
            volume: 0,
            matrix: IDENTITY_MATRIX,
            width_fixed: u32::from(width) << 16,
            height_fixed: u32::from(height) << 16,
        }
    }

    pub fn default_audio(track_id: u32, duration: u64) -> Self {
        Self {
            full_header: FullBoxHeader::new(
                u8::from(duration > u64::from(u32::MAX)),
                TrackHeaderFlags::ENABLED | TrackHeaderFlags::IN_MOVIE,
            ),
            creation_time: 0,
            modification_time: 0,
            track_id,
            duration,
            layer: 0,
            alternate_group: 0,
            volume: 0x0100,
            matrix: IDENTITY_MATRIX,
            width_fixed: 0,
            height_fixed: 0,
        }
    }

    pub fn default_subtitle(track_id: u32, duration: u64) -> Self {
        Self {
            full_header: FullBoxHeader::new(
                0,
                TrackHeaderFlags::ENABLED | TrackHeaderFlags::IN_MOVIE,
            ),
            creation_time: 0,
            modification_time: 0,
            track_id,
            duration,
            layer: 0,
            alternate_group: 0,
            volume: 0,
            matrix: IDENTITY_MATRIX,
            width_fixed: 0,
            height_fixed: 0,
        }
    }

    #[inline]
    pub const fn is_enabled(&self) -> bool {
        (self.full_header.flags & TrackHeaderFlags::ENABLED) != 0
    }

    const fn has_pixel_size(flags: u32) -> bool {
        flags & TrackHeaderFlags::SIZE_IS_ASPECT_RATIO == 0
    }

    /// Zero indicates that the header does not specify a pixel width.
    #[inline]
    pub const fn width_px(&self) -> u16 {
        if Self::has_pixel_size(self.full_header.flags) {
            (self.width_fixed >> 16) as u16
        } else {
            0
        }
    }

    /// Zero indicates that the header does not specify a pixel height.
    #[inline]
    pub const fn height_px(&self) -> u16 {
        if Self::has_pixel_size(self.full_header.flags) {
            (self.height_fixed >> 16) as u16
        } else {
            0
        }
    }
}

impl WireInspect for TrackHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::TKHD)
        })?;
        let (creation_time, modification_time, track_id, duration) = if full_header.version == 0 {
            let ct = u64::from(c.u32_be(f.creation_time)?);
            let mt = u64::from(c.u32_be(f.modification_time)?);
            let tid = c.try_map_u32_be(f.track_id, |id| {
                nonzero_track_id(FourCC::TKHD, "track_id", id)
            })?;
            c.advance(f.reserved_32, 4)?;
            let dur = u64::from(c.u32_be(f.duration)?);
            (ct, mt, tid, dur)
        } else {
            let ct = c.u64_be(f.creation_time)?;
            let mt = c.u64_be(f.modification_time)?;
            let tid = c.try_map_u32_be(f.track_id, |id| {
                nonzero_track_id(FourCC::TKHD, "track_id", id)
            })?;
            c.advance(f.reserved_32, 4)?;
            let dur = c.u64_be(f.duration)?;
            (ct, mt, tid, dur)
        };
        c.advance(f.reserved_64, 8)?;
        let layer = c.i16_be(f.layer)?;
        let alternate_group = c.i16_be(f.alternate_group)?;
        let volume = c.i16_be(f.volume)?;
        c.advance(f.reserved_16, 2)?;
        let mut matrix = [0i32; 9];
        for (idx, entry) in matrix.iter_mut().enumerate() {
            *entry = c.i32_be_indexed(f.matrix, idx as u32)?;
        }
        let width_fixed = c.u32_be(f.width_fixed)?;
        let height_fixed = c.u32_be(f.height_fixed)?;

        if Self::has_pixel_size(full_header.flags) {
            c.computed(f.width_px, || {
                (
                    SyntaxValue::UInt(u64::from((width_fixed >> 16) as u16)),
                    None,
                )
            });
            c.computed(f.height_px, || {
                (
                    SyntaxValue::UInt(u64::from((height_fixed >> 16) as u16)),
                    None,
                )
            });
        }

        Ok(Self {
            full_header,
            creation_time,
            modification_time,
            track_id,
            duration,
            layer,
            alternate_group,
            volume,
            matrix,
            width_fixed,
            height_fixed,
        })
    }
}

impl WireDecode for TrackHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        nonzero_track_id(FourCC::TKHD, "track_id", self.track_id)?;
        write_header_times(
            writer,
            self.full_header,
            FourCC::TKHD,
            [self.creation_time, self.modification_time, self.duration],
            |w| {
                w.write_u32_be(self.track_id);
                w.write_u32_be(0);
            },
        )?;
        writer.write_u64_be(0);
        writer.write_i16_be(self.layer);
        writer.write_i16_be(self.alternate_group);
        writer.write_i16_be(self.volume);
        writer.write_u16_be(0);
        for entry in &self.matrix {
            writer.write_i32_be(*entry);
        }
        writer.write_u32_be(self.width_fixed);
        writer.write_u32_be(self.height_fixed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_aspect_ratio_is_not_a_pixel_size() {
        let mut raw = [0u8; 84];
        raw[3] = 8;
        raw[15] = 1;
        raw[76..].copy_from_slice(&[0, 16, 0, 0, 0, 9, 0, 0]);
        let report = TrackHeaderBox::inspect_slice(&raw);
        let header = TrackHeaderBox::decode_exact(raw.as_slice()).unwrap();
        assert_eq!(report.parsed.unwrap(), header);
        assert_eq!(
            (header.width_fixed, header.height_fixed),
            (16 << 16, 9 << 16)
        );
        assert_eq!((header.width_px(), header.height_px()), (0, 0));
        assert_eq!(header.encode_to_bytes().unwrap().as_ref(), raw);
        assert_eq!(
            report
                .tree
                .find_by_path("width_fixed")
                .unwrap()
                .span
                .byte_range(),
            76..80
        );
        assert_eq!(
            report
                .tree
                .find_by_path("height_fixed")
                .unwrap()
                .span
                .byte_range(),
            80..84
        );
        assert!(report.tree.find_by_path("width_px").is_none());
        assert!(report.tree.find_by_path("height_px").is_none());
    }
}
