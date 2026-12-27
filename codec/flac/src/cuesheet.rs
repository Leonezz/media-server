//! RFC 9639 §8.7. Track offsets are relative to the audio stream. Index
//! offsets are relative to their track and must not be used as byte positions.
use crate::FlacError;
use bytes::Buf;
use std::{fmt, num::NonZeroU8};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, FieldSpec, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

const CATALOG_BYTES: usize = 128;
const CD_CATALOG_DIGITS: usize = 13;
const ISRC_BYTES: usize = 12;
const SHEET_RESERVED: usize = 258;
const TRACK_RESERVED: usize = 13;
const INDEX_RESERVED: usize = 3;
const CD_MAX_TRACKS: u8 = 100; // Includes the lead-out.
const CD_MAX_INDICES: u8 = 100;
const CD_LEAD_OUT: u8 = 170;
const LEAD_OUT: u8 = 255;
const CD_SECTOR_SAMPLES: u64 = 588;
const CD_MIN_LEAD_IN: u64 = 2 * 44_100;
const FLAG_MSB: u8 = 0x80;
const PRE_EMPHASIS: u8 = 0x40;

fn reserved(c: &mut impl ByteCursor, field: FieldSpec, size: usize) -> Result<(), FlacError> {
    c.try_map_bytes(field, size, |bytes| {
        if bytes.iter().any(|&b| b != 0) {
            Err(FlacError::CueReserved)
        } else {
            Ok(())
        }
    })
}

fn reserved_bits(b: &mut impl BitCursor, field: FieldSpec, size: u32) -> Result<(), FlacError> {
    b.try_map_bits(field, size, |v| {
        if v == 0 {
            Ok(())
        } else {
            Err(FlacError::CueReserved)
        }
    })
}

fn offset(c: &mut impl ByteCursor, field: FieldSpec, cd: bool) -> Result<u64, FlacError> {
    let samples = c.u64_be(field)?;
    if cd && !samples.is_multiple_of(CD_SECTOR_SAMPLES) {
        return Err(c.field_error(field, FlacError::CueOffset(samples)));
    }
    Ok(samples)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::RFC9639,syntax="8.7.1.1",doc="Index point within a track.")]
#[wire_transient(reserved, doc = "Three zero bytes.")]
pub struct CueIndex {
    #[wire(unit = "samples", doc = "Offset relative to the track.")]
    pub offset: u64,
    /// Consecutive index starting at zero or one.
    pub number: u8,
}
impl CueIndex {
    fn read(c: &mut impl ByteCursor, cd: bool, previous: Option<&Self>) -> Result<Self, FlacError> {
        let f = Self::F;
        let offset = offset(c, f.offset, cd)?;
        let number = c.try_map_u8(f.number, |n| {
            let valid = match previous {
                None => n <= 1,
                Some(prev) => prev.number.checked_add(1) == Some(n),
            };
            if valid {
                Ok(n)
            } else {
                Err(FlacError::CueIndexNumber(n))
            }
        })?;
        reserved(c, f.reserved, INDEX_RESERVED)?;
        Ok(Self { offset, number })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::RFC9639,syntax="8.7.1",doc="Cue track or final lead-out.")]
#[wire_scope(flags, local, doc = "Track type and pre-emphasis.")]
#[wire_transient(reserved_bits, doc = "Six zero bits.")]
#[wire_transient(reserved, doc = "Thirteen zero bytes.")]
#[wire_transient(index_count, doc = "Number of index points.")]
pub struct CueTrack {
    #[wire(unit = "samples", doc = "Offset from the start of the audio.")]
    offset: u64,
    /// Unique track number. The final entry identifies the lead-out.
    number: NonZeroU8,
    /// The recording code, or twelve zero bytes if absent.
    isrc: Option<[u8; ISRC_BYTES]>,
    /// Set for a data track.
    non_audio: bool,
    /// CD-DA pre-emphasis flag.
    pre_emphasis: bool,
    /// Track-relative index points, empty only for the lead-out.
    indices: Vec<CueIndex>,
}
impl fmt::Debug for CueTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CueTrack")
            .field("number", &self.number)
            .field("offset", &self.offset)
            .field("index_count", &self.indices.len())
            .finish_non_exhaustive()
    }
}
impl CueTrack {
    pub const fn number(&self) -> NonZeroU8 {
        self.number
    }
    pub const fn offset(&self) -> u64 {
        self.offset
    }
    pub const fn isrc(&self) -> Option<&[u8; ISRC_BYTES]> {
        self.isrc.as_ref()
    }
    pub const fn non_audio(&self) -> bool {
        self.non_audio
    }
    pub const fn pre_emphasis(&self) -> bool {
        self.pre_emphasis
    }
    pub fn indices(&self) -> &[CueIndex] {
        &self.indices
    }
    pub fn is_lead_out(&self) -> bool {
        self.indices.is_empty()
    }

    fn read(
        c: &mut impl ByteCursor,
        cd: bool,
        last: bool,
        seen: &mut [bool; 256],
    ) -> Result<Self, FlacError> {
        let f = Self::F;
        let offset = offset(c, f.offset, cd)?;
        let number = c.try_map_u8(f.number, |n| {
            let lead_out = if cd { CD_LEAD_OUT } else { LEAD_OUT };
            let valid = if last {
                n == lead_out
            } else {
                n != lead_out && (!cd || n < CD_MAX_TRACKS)
            };
            let number = NonZeroU8::new(n)
                .filter(|_| valid)
                .ok_or(FlacError::CueTrackNumber(n))?;
            if std::mem::replace(&mut seen[n as usize], true) {
                return Err(FlacError::CueTrackDuplicate(n));
            }
            Ok(number)
        })?;
        let isrc = c.try_map_array::<ISRC_BYTES, _, _, _>(f.isrc, |bytes| {
            if bytes == [0; ISRC_BYTES] || bytes.iter().all(u8::is_ascii_alphanumeric) {
                Ok(bytes)
            } else {
                Err(FlacError::CueIsrc)
            }
        })?;
        let isrc = (isrc != [0; ISRC_BYTES]).then_some(isrc);
        let (non_audio, pre_emphasis) = c.msb_fields::<1, _, _, FlacError, _>(f.flags, |b| {
            let non_audio = b.bit(f.non_audio)?;
            let pre_emphasis = b.bit(f.pre_emphasis)?;
            reserved_bits(b, f.reserved_bits, 6)?;
            Ok((non_audio, pre_emphasis))
        })?;
        reserved(c, f.reserved, TRACK_RESERVED)?;
        let count = c.try_map_u8(f.index_count, |count| {
            if (count == 0) != last || (cd && count > CD_MAX_INDICES) {
                return Err(FlacError::CueIndexCount {
                    track: number.get(),
                    count,
                });
            }
            Ok(count)
        })?;
        let indices =
            c.table_entries_with_previous(f.indices, usize::from(count), |c, index, prev| {
                c.scope_indexed(f.indices, index, |c| CueIndex::read(c, cd, prev))
            })?;
        Ok(Self {
            offset,
            number,
            isrc,
            non_audio,
            pre_emphasis,
            indices,
        })
    }

    fn write(&self, w: &mut ByteWriter<'_>) {
        w.write_u64_be(self.offset);
        w.write_u8(self.number.get());
        w.write_slice(&self.isrc.unwrap_or([0; ISRC_BYTES]));
        w.write_u8(
            (u8::from(self.non_audio) * FLAG_MSB) | (u8::from(self.pre_emphasis) * PRE_EMPHASIS),
        );
        w.write_zeros(TRACK_RESERVED);
        w.write_u8(self.indices.len() as u8);
        for index in &self.indices {
            w.write_u64_be(index.offset);
            w.write_u8(index.number);
            w.write_zeros(INDEX_RESERVED);
        }
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::RFC9639,syntax="8.7",doc="Track and index positions in the audio stream.")]
#[wire_scope(flags, local, doc = "CD-DA indicator and reserved bits.")]
#[wire_transient(reserved_bits, doc = "Seven zero bits.")]
#[wire_transient(reserved, doc = "258 zero bytes.")]
#[wire_transient(track_count, doc = "Number of tracks including the lead-out.")]
pub struct CueSheet {
    /// Printable ASCII catalog number with right zero padding.
    catalog: String,
    #[wire(unit = "samples", doc = "CD-DA lead-in length.")]
    lead_in: u64,
    /// CD-DA restrictions apply to this sheet.
    is_cd: bool,
    /// Tracks in encoded order, ending with the lead-out.
    tracks: Vec<CueTrack>,
}
impl fmt::Debug for CueSheet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CueSheet")
            .field("is_cd", &self.is_cd)
            .field("track_count", &self.tracks.len())
            .finish_non_exhaustive()
    }
}
impl CueSheet {
    pub fn catalog(&self) -> &str {
        &self.catalog
    }
    pub const fn lead_in(&self) -> u64 {
        self.lead_in
    }
    pub const fn is_cd(&self) -> bool {
        self.is_cd
    }
    pub fn tracks(&self) -> &[CueTrack] {
        &self.tracks
    }
}
impl WireInspect for CueSheet {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, FlacError> {
        let f = Self::F;
        let catalog = c.try_map_bytes(f.catalog, CATALOG_BYTES, |bytes| {
            let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            if !bytes[..len].iter().all(|b| matches!(b, 0x20..=0x7e))
                || bytes[len..].iter().any(|&b| b != 0)
            {
                return Err(FlacError::CueCatalog);
            }
            std::str::from_utf8(&bytes[..len])
                .map(str::to_owned)
                .map_err(|_| FlacError::CueCatalog)
        })?;
        let lead_in = c.u64_be(f.lead_in)?;
        let is_cd = c.msb_fields::<1, _, _, FlacError, _>(f.flags, |b| {
            let cd = b.bit(f.is_cd)?;
            reserved_bits(b, f.reserved_bits, 7)?;
            Ok(cd)
        })?;
        if is_cd {
            // A missing catalog is zero-filled by reference encoders.
            if !catalog.is_empty()
                && (catalog.len() != CD_CATALOG_DIGITS
                    || !catalog.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(c.field_error(f.catalog, FlacError::CueCatalog));
            }
            if lead_in < CD_MIN_LEAD_IN {
                return Err(c.field_error(f.lead_in, FlacError::CueLeadIn(lead_in)));
            }
        }
        reserved(c, f.reserved, SHEET_RESERVED)?;
        let count = c.try_map_u8(f.track_count, |count| {
            if count == 0 || (is_cd && count > CD_MAX_TRACKS) {
                Err(FlacError::CueTrackCount(count))
            } else {
                Ok(count)
            }
        })?;
        let mut seen = [false; 256];
        let mut tracks = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            let track = c.scope_indexed(f.tracks, u32::from(i), |c| {
                CueTrack::read(c, is_cd, i + 1 == count, &mut seen)
            })?;
            tracks.push(track);
        }
        Ok(Self {
            catalog,
            lead_in,
            is_cd,
            tracks,
        })
    }
}
impl WireDecode for CueSheet {
    type Error = FlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, FlacError> {
        Self::decode_wire(c)
    }
}
impl WireEncode for CueSheet {
    type Error = FlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        // All counts come from validated byte fields. The object is immutable.
        w.write_slice(self.catalog.as_bytes());
        w.write_zeros(CATALOG_BYTES - self.catalog.len());
        w.write_u64_be(self.lead_in);
        w.write_u8(u8::from(self.is_cd) * FLAG_MSB);
        w.write_zeros(SHEET_RESERVED);
        w.write_u8(self.tracks.len() as u8);
        for track in &self.tracks {
            track.write(w);
        }
        Ok(())
    }
}
