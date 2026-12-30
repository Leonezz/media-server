//! ISO/IEC 14496-12 §8.3.4. Only memberships with the low flags bit
//! set share an identifier space with a track reference.
use std::{collections::HashMap, fmt};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    boxes::{FreeSpaceBox, MovieBox},
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{BoxHeader, decode_child_boxes, finish_exact_sub},
};

const TYPE_FLAG_BITS: u32 = 12;
const RESERVED_FLAGS: u32 = 11;
const VIEW_PADDING: u32 = 31;
const VERSION_ZERO: u8 = 0;
const BASE_PAYLOAD_BYTES: usize = 8;
const MAX_GROUP_BYTES: usize = 64 * 1024 * 1024;

fn invalid(field: &'static str, reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::TRGR,
        field,
        reason: reason.into(),
    }
}

/// One membership. The enclosing child header identifies the group type.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "track_group_type", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.4.2", semantics = "8.3.4.3")]
#[wire_scope(flags, doc = "Group-specific flags and reference eligibility.")]
#[wire_transient(reserved_flags, domain = Reserved, doc = "Eleven flag bits reserved for future use.")]
#[wire_scope(
    view,
    syntax = "8.3.4.4.2.2",
    doc = "Stereoscopic view identifier and padding."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    syntax = "8.3.4.4.2.2",
    doc = "Reserved low bits of the view field."
)]
pub struct TrackGroupTypeBox {
    /// Group type from the child box header.
    #[wire(skip)]
    pub track_group_type: FourCC,
    /// Extended kind when the child uses a UUID.
    #[wire(skip)]
    pub user_type: Option<[u8; 16]>,
    /// Syntax version of the specific group type.
    #[wire(domain = Numeric)]
    pub version: u8,
    /// High twelve flag bits available to derived group types.
    #[wire(domain = Bitmask)]
    pub type_flags: u16,
    /// Whether this identifier can appear in a track reference array.
    #[wire(domain = Flag, constraint = "8.3.4.1")]
    pub referenceable: bool,
    /// Identifier shared by all tracks in this group.
    #[wire(domain = Identifier)]
    pub track_group_id: u32,
    /// True for the left member of a stereoscopic pair.
    #[wire(domain = Flag, syntax = "8.3.4.4.2.2", semantics = "8.3.4.4.2.3")]
    pub left_view_flag: Option<bool>,
    /// Additional bytes belonging to an unrecognized derived group.
    #[wire(domain = Opaque)]
    pub extension: Bytes,
}

impl fmt::Debug for TrackGroupTypeBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrackGroupTypeBox")
            .field("track_group_type", &self.track_group_type)
            .field("track_group_id", &self.track_group_id)
            .field("referenceable", &self.referenceable)
            .field("left_view_flag", &self.left_view_flag)
            .field("extension_len", &self.extension.len())
            .finish_non_exhaustive()
    }
}

impl TrackGroupTypeBox {
    /// Tracks originating from one source (§8.3.4.4.1).
    pub fn multi_source(track_group_id: u32, referenceable: bool) -> Self {
        Self {
            track_group_type: FourCC::MSRC,
            user_type: None,
            version: VERSION_ZERO,
            type_flags: 0,
            referenceable,
            track_group_id,
            left_view_flag: None,
            extension: Bytes::new(),
        }
    }

    /// One view of a stereo pair (§8.3.4.4.2).
    pub fn stereo(track_group_id: u32, referenceable: bool, left_view_flag: bool) -> Self {
        Self {
            track_group_type: FourCC::STER,
            left_view_flag: Some(left_view_flag),
            ..Self::multi_source(track_group_id, referenceable)
        }
    }

    fn known(kind: FourCC) -> bool {
        matches!(kind, FourCC::MSRC | FourCC::STER)
    }

    fn check_version(kind: FourCC, version: u8) -> Mp4FormatResult<u8> {
        if matches!(kind, FourCC::FREE | FourCC::SKIP) {
            return Err(invalid(
                "track_group_type",
                "free space cannot define a group",
            ));
        }
        if Self::known(kind) && version != VERSION_ZERO {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: kind,
                version,
            });
        }
        Ok(version)
    }

    fn check_flags(kind: FourCC, flags: u16) -> Mp4FormatResult<u16> {
        if flags >= 1 << TYPE_FLAG_BITS || (Self::known(kind) && flags != 0) {
            return Err(invalid("type_flags", "unexpected group-specific flags"));
        }
        Ok(flags)
    }

    fn payload_len(&self) -> Mp4FormatResult<usize> {
        let kind = self.track_group_type;
        Self::check_version(kind, self.version)?;
        Self::check_flags(kind, self.type_flags)?;
        if (kind == FourCC::STER) != self.left_view_flag.is_some() {
            return Err(invalid(
                "left_view_flag",
                "expected only for a stereo group",
            ));
        }
        if Self::known(kind) && !self.extension.is_empty() {
            return Err(invalid(
                "extension",
                "unexpected bytes for a defined group type",
            ));
        }
        let fixed = BASE_PAYLOAD_BYTES + if self.left_view_flag.is_some() { 4 } else { 0 };
        self.extension
            .len()
            .checked_add(fixed)
            .ok_or(Mp4FormatError::SizeOverflow("trgr"))
    }

    fn encode_box(&self, w: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        let payload_size = self.payload_len()?;
        BoxHeader {
            box_type: self.track_group_type,
            user_type: self.user_type,
            header_size: if self.user_type.is_some() { 24 } else { 8 },
            payload_size: Some(payload_size as u64),
        }
        .encode(w)?;
        w.write_u8(self.version);
        w.write_u24_be(
            (u32::from(self.type_flags) << (RESERVED_FLAGS + 1)) | u32::from(self.referenceable),
        )?;
        w.write_u32_be(self.track_group_id);
        if let Some(left) = self.left_view_flag {
            w.write_u32_be(u32::from(left) << VIEW_PADDING);
        }
        w.write_slice(&self.extension);
        Ok(())
    }
}

impl WireInspectWith<BoxHeader> for TrackGroupTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, header: BoxHeader) -> Mp4FormatResult<Self> {
        let f = Self::F;
        let kind = header.box_type;
        let version = c.try_map_u8(f.version, |v| Self::check_version(kind, v))?;
        let (type_flags, referenceable) =
            c.msb_fields::<3, _, _, Mp4FormatError, _>(f.flags, |bits| {
                let flags = bits.try_map_bits(f.type_flags, TYPE_FLAG_BITS, |v| {
                    Self::check_flags(kind, v as u16)
                })?;
                bits.u16_bits(f.reserved_flags, RESERVED_FLAGS)?;
                Ok((flags, bits.bit(f.referenceable)?))
            })?;
        let track_group_id = c.u32_be(f.track_group_id)?;
        let left_view_flag = if kind == FourCC::STER {
            Some(c.msb_fields::<4, _, _, Mp4FormatError, _>(f.view, |bits| {
                let left = bits.bit(f.left_view_flag)?;
                bits.u32_bits(f.reserved, VIEW_PADDING)?;
                Ok(left)
            })?)
        } else {
            None
        };
        let extension = if Self::known(kind) {
            finish_exact_sub(c)?;
            Bytes::new()
        } else {
            c.remaining_bytes(f.extension)
        };
        Ok(Self {
            track_group_type: kind,
            user_type: header.user_type,
            version,
            type_flags,
            referenceable,
            track_group_id,
            left_view_flag,
            extension,
        })
    }
}

/// Group memberships in physical child order, excluding free space.
#[derive(Debug, Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "trgr", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.4.2", semantics = "8.3.4.3")]
#[wire_scope(child_box, doc = "Physical group or free-space child.")]
#[wire_scope(box_header, doc = "Box header identifying the group or free space.")]
#[wire_scope(box_payload, doc = "Bounded payload of this child.")]
#[wire_scope(
    free_space,
    syntax = "8.1.2.2",
    doc = "Ignored padding between memberships."
)]
pub struct TrackGroupBox {
    /// Typed memberships declared by this track.
    #[wire(domain = Structure)]
    pub groups: Vec<TrackGroupTypeBox>,
}

fn charge(remaining: &mut usize, extension: usize) -> Mp4FormatResult<()> {
    *remaining = remaining
        .checked_sub(size_of::<TrackGroupTypeBox>())
        .and_then(|left| left.checked_sub(extension))
        .ok_or_else(|| invalid("groups", "track group memory limit exceeded"))?;
    Ok(())
}

impl WireInspect for TrackGroupBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let f = Self::F;
        let mut groups = Vec::new();
        let mut remaining = MAX_GROUP_BYTES;
        decode_child_boxes(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            |header, sub| {
                if matches!(header.box_type, FourCC::FREE | FourCC::SKIP) {
                    sub.scope(f.free_space, FreeSpaceBox::decode_wire)?;
                } else {
                    let extra = if TrackGroupTypeBox::known(header.box_type) {
                        0
                    } else {
                        sub.remaining().saturating_sub(BASE_PAYLOAD_BYTES)
                    };
                    charge(&mut remaining, extra)?;
                    let index = groups.len() as u32;
                    groups.push(sub.scope_indexed(f.groups, index, |sc| {
                        TrackGroupTypeBox::decode_wire_with(sc, header)
                    })?);
                }
                Ok(())
            },
        )?;
        Ok(Self { groups })
    }
}

impl WireDecode for TrackGroupBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackGroupBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        let mut remaining = MAX_GROUP_BYTES;
        writer.transaction(|w| {
            for group in &self.groups {
                charge(&mut remaining, group.extension.len())?;
                group.encode_box(w)?;
            }
            Ok(())
        })
    }
}

impl MovieBox {
    /// Check shared identifiers and stereo views with all tracks present.
    /// An ordinary local group does not reserve an identifier for references.
    pub fn check_track_groups(&self) -> Mp4FormatResult<()> {
        let mut seen = HashMap::new();
        let mut views = HashMap::new();
        let mut remaining = MAX_GROUP_BYTES;
        for (index, track) in self.tracks.iter().enumerate() {
            let Some(trgr) = &track.trgr else { continue };
            for group in &trgr.groups {
                charge(&mut remaining, group.extension.len())?;
                let id = group.track_group_id;
                let declaration = (group.referenceable, group.track_group_type, group.user_type);
                let previous = *seen.entry(id).or_insert(declaration);
                if (previous.0 || group.referenceable) && previous != declaration {
                    return Err(invalid(
                        "track_group_id",
                        "conflicting group type or reference flag",
                    ));
                }
                if let Some(left) = group.left_view_flag
                    && let Some(other) = views.insert((id, left), index)
                    && other != index
                {
                    return Err(invalid(
                        "left_view_flag",
                        "multiple tracks declare the same stereo view",
                    ));
                }
            }
        }
        if !seen.is_empty()
            && self
                .tracks
                .iter()
                .any(|track| seen.get(&track.tkhd.track_id).is_some_and(|entry| entry.0))
        {
            return Err(invalid(
                "track_group_id",
                "referenceable group conflicts with track ID",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    #[test]
    fn physical_group_fields_and_extension_are_reversible() {
        // msrc id 37 is referenceable, stereo left eye id 2 is not.
        let raw = Bytes::from_static(
            b"\0\0\0\x10msrc\0\0\0\x01\0\0\0\x25\
            \0\0\0\x08free\0\0\0\x14ster\0\0\0\0\0\0\0\x02\x80\0\0\0\
            \0\0\0\x13test\x04\xab\xc0\x01\0\0\0\x35xyz",
        );
        let report = TrackGroupBox::inspect_bytes(raw.clone());
        let result = report.parsed.unwrap();
        assert_eq!(TrackGroupBox::decode_exact(raw.clone()).unwrap(), result);
        assert_eq!(result.groups.len(), 3);
        assert_eq!(result.groups[0], TrackGroupTypeBox::multi_source(37, true));
        assert_eq!(result.groups[1], TrackGroupTypeBox::stereo(2, false, true));
        assert_eq!(result.groups[2].version, 4);
        assert_eq!(result.groups[2].type_flags, 0xabc);
        assert_eq!(result.groups[2].extension.as_ref(), b"xyz");
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty());
        for (path, start, len) in [
            ("child_box[0].box_header.box_type", BitPos::new(4, 0), 32),
            (
                "child_box[0].box_payload.groups[0].flags.referenceable",
                BitPos::new(11, 7),
                1,
            ),
            (
                "child_box[0].box_payload.groups[0].track_group_id",
                BitPos::new(12, 0),
                32,
            ),
            (
                "child_box[2].box_payload.groups[1].view.left_view_flag",
                BitPos::new(40, 0),
                1,
            ),
            (
                "child_box[3].box_payload.groups[2].flags.type_flags",
                BitPos::new(53, 0),
                12,
            ),
            (
                "child_box[3].box_payload.groups[2].extension",
                BitPos::new(60, 0),
                24,
            ),
        ] {
            let node = tree.find_by_path(path).unwrap();
            assert_eq!(node.span.start, start);
            assert_eq!(node.span.wire_bits(), len);
            assert_eq!(tree.node_at_bit(start), BitHit::Node(node.id));
        }
        for node in tree.nodes.iter().filter(|n| n.value == SyntaxValue::Group) {
            let mut pos = node.span.start;
            for child in tree.nodes.iter().filter(|n| n.parent == Some(node.id)) {
                assert_eq!(pos, child.span.start, "{}", tree.node_path(child.id));
                pos = child.span.end;
            }
            assert_eq!(pos, node.span.end, "{}", tree.node_path(node.id));
        }
        assert_eq!(
            result.encode_to_bytes().unwrap().as_ref(),
            [&raw[..16], &raw[24..]].concat()
        );
        let uuid = b"\0\0\0\x23uuid0123456789abcdef\0\0\0\x01\0\0\0\x04xyz";
        let group = TrackGroupBox::decode_exact(uuid.as_slice()).unwrap();
        assert_eq!(group.groups[0].user_type, Some(*b"0123456789abcdef"));
        assert_eq!(group.encode_to_bytes().unwrap().as_ref(), uuid);
    }

    #[test]
    fn damaged_group_is_bounded_by_its_child_and_rolls_back() {
        for damaged in [
            b"\0\0\0\x10msrc\x01\0\0\0\0\0\0\x01".as_slice(),
            b"\0\0\0\x10ster\0\0\0\0\0\0\0\x02",
            b"\0\0\0\x10msrc\0\x80\0\0\0\0\0\x01",
            b"\0\0\0\x11msrc\0\0\0\0\0\0\0\x01\0",
        ] {
            let input = Bytes::from([damaged, b"\0\0\0\x08free"].concat());
            let mut plain = ByteReader::from_bytes(input.clone());
            let (report, rest) = TrackGroupBox::inspect_prefix(input);
            let error = TrackGroupBox::decode(&mut plain).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            assert_eq!(plain.read_remaining_bytes(), rest);
            assert!(rest.ends_with(b"\0\0\0\x08free"));
            assert!(!report.tree.diagnostics.is_empty());
            if damaged[8] != 0 {
                let version = report
                    .tree
                    .find_by_path("child_box[0].box_payload.groups[0].version")
                    .unwrap();
                assert_eq!(version.span.byte_range(), 8..9);
                assert_eq!(version.status, NodeStatus::Invalid);
            }
        }
        let mut result = TrackGroupBox {
            groups: vec![
                TrackGroupTypeBox::multi_source(37, true),
                TrackGroupTypeBox::stereo(2, false, true),
            ],
        };
        result.groups[1].left_view_flag = None;
        let mut out = BytesMut::from(&b"kept"[..]);
        assert!(result.encode(&mut ByteWriter::new(&mut out)).is_err());
        assert_eq!(&out[..], b"kept");
        let mut remaining = size_of::<TrackGroupTypeBox>() + 4;
        charge(&mut remaining, 4).unwrap();
        assert!(charge(&mut remaining, 0).is_err());
    }
}
