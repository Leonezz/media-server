//! ISO/IEC 14496-12:2026 §§10.9 and 10.10. A VisualSampleGroupEntry
//! has no header. The fields and value constraints are those of §12.1.4.

use bytes::Bytes;
use wire_codec::{ByteCursor, WireCodecError, WireDecode, WireEncode, WireInspect};

use super::SampleGroupDescriptionEntry;
use crate::{
    boxes::{CleanApertureBox, PixelAspectRatioBox},
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
};

/// Version zero has no length fields. Never divide the remaining bytes by
/// the entry count for known layouts, even when the sizes happen to divide.
pub(super) fn fixed_len(kind: FourCC) -> Option<usize> {
    match kind {
        FourCC::PASR => Some(size_of::<[u32; 2]>()),
        FourCC::CASG => Some(size_of::<[i32; 8]>()),
        _ => None,
    }
}

impl SampleGroupDescriptionEntry {
    /// Interpret one complete `pasr` entry selected from a video track.
    pub fn as_pasr(&self) -> Mp4FormatResult<PixelAspectRatioBox> {
        PixelAspectRatioBox::decode_exact(self.payload.as_ref())
    }

    /// Interpret one complete `casg` entry selected from a video track.
    pub fn as_casg(&self) -> Mp4FormatResult<CleanApertureBox> {
        CleanApertureBox::decode_exact(self.payload.as_ref())
    }
}

impl TryFrom<PixelAspectRatioBox> for SampleGroupDescriptionEntry {
    type Error = Mp4FormatError;

    fn try_from(value: PixelAspectRatioBox) -> Mp4FormatResult<Self> {
        Ok(Self {
            payload: value.encode_to_bytes()?,
        })
    }
}

impl TryFrom<CleanApertureBox> for SampleGroupDescriptionEntry {
    type Error = Mp4FormatError;

    fn try_from(value: CleanApertureBox) -> Mp4FormatResult<Self> {
        Ok(Self {
            payload: value.encode_to_bytes()?,
        })
    }
}

/// Only the enclosing table owns framing. A bad value in a description
/// must not hide later entries or tracks, including when it is never used.
/// Consumers validate the selected raw entry via the exact decoders above.
pub(super) fn inspect_entry<C: ByteCursor>(
    c: &mut C,
    kind: FourCC,
    len: usize,
) -> Mp4FormatResult<Bytes> {
    let f = SampleGroupDescriptionEntry::F;
    let scope = if kind == FourCC::PASR { f.pasr } else { f.casg };
    let (raw, ()) = c.sub_bytes_with_raw(scope, len, |sub| {
        let parsed = if kind == FourCC::PASR {
            PixelAspectRatioBox::decode_wire(sub).map(|_| ())
        } else {
            CleanApertureBox::decode_wire(sub).map(|_| ())
        };
        // A truncated scalar already covers the attempted bytes. On value
        // failure only the untouched suffix needs a separate physical range.
        if sub.has_remaining()
            && !matches!(
                parsed,
                Err(Mp4FormatError::Wire(WireCodecError::UnexpectedEof { .. }))
            )
        {
            let tail = sub.remaining_bytes(f.unparsed);
            if parsed.is_ok() {
                sub.field_error(f.unparsed, WireCodecError::TrailingBytes(tail.len()));
            }
        }
        Ok::<_, Mp4FormatError>(())
    })?;
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boxes::SampleGroupDescriptionBox as Table;
    use wire_codec::{BitHit, BitPos, InspectOptions, NodeStatus, SyntaxTree, SyntaxValue};

    type Entry = SampleGroupDescriptionEntry;

    // v0, two headerless entries. Neither ratio is required to be reduced.
    const PASR: &[u8] =
        b"\0\0\0\0pasr\0\0\0\x02\0\0\0\x08\0\0\0\x06\xff\xff\xff\xff\xff\xff\xff\xff";
    // v1, fixed length. All fields, including the dimensions, are signed.
    const CASG: &[u8] = b"\x01\0\0\0casg\0\0\0\x20\0\0\0\x01\
        \0\0\x07\x81\0\0\0\x02\0\0\x04\x39\0\0\0\x03\
        \xff\xff\xff\xef\0\0\0\x04\x80\0\0\0\x7f\xff\xff\xff";
    const APERTURE: [(&str, i32); 8] = [
        ("clean_aperture_width_n", 1921),
        ("clean_aperture_width_d", 2),
        ("clean_aperture_height_n", 1081),
        ("clean_aperture_height_d", 3),
        ("horiz_off_n", -17),
        ("horiz_off_d", 4),
        ("vert_off_n", i32::MIN),
        ("vert_off_d", i32::MAX),
    ];

    fn checked(raw: &[u8]) -> (Table, SyntaxTree) {
        let bytes = Bytes::copy_from_slice(raw);
        let plain = Table::decode_exact(bytes.clone()).unwrap();
        let inspected = Table::inspect_bytes(bytes);
        let table = inspected.parsed.unwrap();
        assert_eq!(plain, table);
        assert_eq!(table.encode_to_bytes().unwrap().as_ref(), raw);
        for (p, t) in plain.entries.iter().zip(&table.entries) {
            assert_eq!(p.payload.as_ptr(), t.payload.as_ptr());
        }
        (table, inspected.tree)
    }

    fn scalar(tree: &SyntaxTree, path: &str, byte: usize, value: SyntaxValue, status: NodeStatus) {
        let node = tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in {tree}"));
        assert_eq!(node.value, value);
        assert_eq!(node.status, status);
        assert_eq!(node.span.start, BitPos::from_byte(byte));
        assert_eq!(node.span.end, BitPos::from_byte(byte + 4));
        for bit in byte * 8..(byte + 4) * 8 {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(node.id)
            );
        }
        if status == NodeStatus::Invalid {
            assert!(
                tree.diagnostics
                    .iter()
                    .any(|d| d.node_id == node.id && d.span == node.span)
            );
        }
    }

    #[test]
    fn visual_entries_share_the_box_fields_without_box_headers() {
        let (ratio, tree) = checked(PASR);
        let (crop, aperture) = checked(CASG);
        for (tree, path, clause) in [
            (&tree, "entries[0].pasr", "10.9.2"),
            (&aperture, "entries[0].casg", "10.10.2"),
        ] {
            let node = tree.find_by_path(path).unwrap();
            assert!(
                node.semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::ISO_14496_12_2026
                        && r.clause == Some(clause))
            );
            assert!(tree.diagnostics.is_empty());
        }
        for (i, (h, v)) in [(8, 6), (u32::MAX, u32::MAX)].into_iter().enumerate() {
            let entry = &ratio.entries[i];
            let pixel = entry.as_pasr().unwrap();
            assert_eq!((pixel.h_spacing, pixel.v_spacing), (h, v));
            assert_eq!(&Entry::try_from(pixel).unwrap(), entry);
            for (name, n, at) in [("h_spacing", h, 12), ("v_spacing", v, 16)] {
                scalar(
                    &tree,
                    &format!("entries[{i}].pasr.{name}"),
                    at + i * 8,
                    SyntaxValue::UInt(u64::from(n)),
                    NodeStatus::Ok,
                );
            }
        }
        let entry = &crop.entries[0];
        let value = entry.as_casg().unwrap();
        assert_eq!(value.horiz_off_n, -17);
        assert_eq!(value.vert_off_n, i32::MIN);
        assert_eq!(&Entry::try_from(value).unwrap(), entry);
        for (i, (name, n)) in APERTURE.into_iter().enumerate() {
            scalar(
                &aperture,
                &format!("entries[0].casg.{name}"),
                16 + 4 * i,
                SyntaxValue::Int(i64::from(n)),
                NodeStatus::Ok,
            );
        }
        assert!(
            Entry::try_from(CleanApertureBox {
                horiz_off_d: 0,
                ..value
            })
            .is_err()
        );
        assert!(
            Entry::try_from(PixelAspectRatioBox {
                h_spacing: 1,
                v_spacing: 0
            })
            .is_err()
        );
    }

    #[test]
    fn rejected_fields_stay_local_to_the_original_entry() {
        for (i, field) in ["h_spacing", "v_spacing"].into_iter().enumerate() {
            let mut raw = PASR.to_vec();
            let start = 12 + i * 4;
            raw[start..start + 4].fill(0);
            let (table, tree) = checked(&raw);
            assert!(
                matches!(table.entries[0].as_pasr(), Err(Mp4FormatError::InvalidField {field: f, ..}) if f == field)
            );
            scalar(
                &tree,
                &format!("entries[0].pasr.{field}"),
                start,
                SyntaxValue::UInt(0),
                NodeStatus::Invalid,
            );
            assert_eq!(table.entries[1].as_pasr().unwrap().h_spacing, u32::MAX);
        }
        for (i, (field, _)) in APERTURE.into_iter().enumerate() {
            for n in [-1i32, 0] {
                let mut raw = CASG.to_vec();
                let start = 16 + 4 * i;
                raw[start..start + 4].copy_from_slice(&n.to_be_bytes());
                let (table, tree) = checked(&raw);
                let value = table.entries[0].as_casg();
                let status = if matches!(field, "horiz_off_n" | "vert_off_n") {
                    assert!(value.is_ok());
                    NodeStatus::Ok
                } else {
                    assert!(
                        matches!(value, Err(Mp4FormatError::InvalidField {field:f,..}) if f == field)
                    );
                    NodeStatus::Invalid
                };
                scalar(
                    &tree,
                    &format!("entries[0].casg.{field}"),
                    start,
                    SyntaxValue::Int(i64::from(n)),
                    status,
                );
            }
        }
    }

    #[test]
    fn variable_lengths_never_borrow_from_the_following_entry() {
        // v2 uses the second description as its default, even when the
        // first one is empty, truncated or has trailing bytes.
        let header = b"\x02\0\0\0pasr\0\0\0\0\0\0\0\x02\0\0\0\x02";
        for len in 0..=9usize {
            let raw = [
                &header[..],
                &(len as u32).to_be_bytes(),
                &PASR[12..12 + len],
                b"\0\0\0\x08",
                &PASR[20..],
            ]
            .concat();
            let (table, tree) = checked(&raw);
            assert_eq!(table.default_sample_description_index, Some(2));
            assert_eq!(table.entries[0].payload.as_ref(), &PASR[12..12 + len]);
            let value = table.entries[0].as_pasr();
            if len < 8 {
                assert!(matches!(
                    value,
                    Err(Mp4FormatError::Wire(WireCodecError::UnexpectedEof { .. }))
                ));
                let (path, start) = if len < 4 {
                    ("h_spacing", 24)
                } else {
                    ("v_spacing", 28)
                };
                let bad = tree
                    .find_by_path(&format!("entries[0].pasr.{path}"))
                    .unwrap();
                assert_eq!(bad.status, NodeStatus::Truncated);
                assert_eq!(bad.span.byte_range(), start..24 + len);
            } else if len > 8 {
                assert!(matches!(
                    value,
                    Err(Mp4FormatError::Wire(WireCodecError::TrailingBytes(1)))
                ));
                let extra = tree.find_by_path("entries[0].pasr.unparsed").unwrap();
                assert_eq!(extra.status, NodeStatus::Invalid);
                assert_eq!(extra.span.byte_range(), 32..33);
            } else {
                assert!(value.is_ok());
                assert!(tree.diagnostics.is_empty());
            }
            assert_eq!(table.entries[1].as_pasr().unwrap().v_spacing, u32::MAX);
            scalar(
                &tree,
                "entries[1].pasr.h_spacing",
                28 + len,
                SyntaxValue::UInt(u32::MAX.into()),
                NodeStatus::Ok,
            );
        }
    }

    #[test]
    fn fixed_layouts_preserve_framing_and_table_budgets() {
        let casg_v0 = [&b"\0\0\0\0casg\0\0\0\x01"[..], &CASG[16..]].concat();
        for raw in [PASR, &casg_v0, CASG] {
            for end in 0..raw.len() {
                let part = &raw[..end];
                assert_eq!(
                    Table::inspect_slice(part).parsed.unwrap_err().to_string(),
                    Table::decode_exact(part).unwrap_err().to_string()
                );
            }
            let bytes = Bytes::from([raw, b"next"].concat());
            let (traced, tail) = Table::inspect_prefix(bytes.clone());
            let (plain, rest) = Table::decode_prefix(bytes).unwrap();
            assert_eq!(traced.parsed.unwrap(), plain);
            assert_eq!(tail, rest);
            assert_eq!(tail.as_ref(), b"next");
        }
        let report = Table::inspect_bytes_with_options(
            Bytes::from_static(PASR),
            InspectOptions::new().with_table_inline_limit(1),
        );
        assert_eq!(report.tree.omitted_entry_count(), 1);
        let mut table = report.parsed.unwrap();
        assert_eq!(table.entries[1].as_pasr().unwrap().v_spacing, u32::MAX);
        for entry in &mut table.entries {
            entry.payload.truncate(7);
        }
        assert!(table.encode_to_bytes().is_err());
        let mut unknown = PASR.to_vec();
        unknown[4..8].copy_from_slice(b"unkn");
        let (table, tree) = checked(&unknown);
        assert_eq!(table.entries[0].payload.as_ref(), &PASR[12..20]);
        assert!(tree.find_by_path("entry_payload[1]").is_some());
        assert!(tree.find_by_path("entries[0].pasr").is_none());
    }
}
