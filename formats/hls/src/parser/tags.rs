//! Standalone attribute tags and playlist records share these typed decoders.
use wire_codec::{StructSchema, TextCursor, TextInspect};

use super::attributes::{Attributes, float, positive_float, uint};
use crate::{
    errors::HlsFormatError,
    types::{
        InitMap, MediaRendition, MediaType, PartInf, PartialSegment, PreloadHint, PreloadHintType,
        RenditionReport, ServerControl, SkipInfo,
    },
};

impl TextInspect for MediaRendition {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-MEDIA:").unwrap_or(raw);
        let f = &Self::F;
        let mut media_type = None;
        let mut group_id = None;
        let mut name = None;
        let mut language = None;
        let mut default = false;
        let mut autoselect = false;
        let mut channels = None;
        let mut uri = None;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "TYPE" => {
                    media_type = Some(
                        c.try_map_str(f.media_type, attr.value, MediaType::parse)
                            .map_err(|e| e.at_byte(c.byte_offset_of(attr.value)))?,
                    )
                }
                "GROUP-ID" => group_id = Some(attr.nonempty(c, f.group_id)?),
                "NAME" => name = Some(attr.nonempty(c, f.name)?),
                "LANGUAGE" => language = Some(attr.quoted(c, f.language)?),
                "DEFAULT" => default = attr.yes_no(c, f.default)?,
                "AUTOSELECT" => autoselect = attr.yes_no(c, f.autoselect)?,
                "CHANNELS" => channels = Some(attr.channels(c, f.channels)?),
                "URI" => uri = Some(attr.nonempty(c, f.uri)?),
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }

        Ok(MediaRendition {
            media_type: media_type.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-MEDIA",
                name: "TYPE",
            })?,
            group_id: group_id.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-MEDIA",
                name: "GROUP-ID",
            })?,
            name: name.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-MEDIA",
                name: "NAME",
            })?,
            language,
            default,
            autoselect,
            channels,
            uri,
        })
    }
}

impl TextInspect for ServerControl {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-SERVER-CONTROL:").unwrap_or(raw);
        let f = &Self::F;
        let mut sc = ServerControl::default();
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "CAN-BLOCK-RELOAD" => {
                    sc.can_block_reload = attr.yes_no(c, f.can_block_reload)?;
                }
                "PART-HOLD-BACK" => {
                    sc.part_hold_back =
                        Some(float(c, f.part_hold_back, attr.value, "PART-HOLD-BACK")?);
                }
                "HOLD-BACK" => {
                    sc.hold_back = Some(float(c, f.hold_back, attr.value, "HOLD-BACK")?);
                }
                "CAN-SKIP-UNTIL" => {
                    sc.can_skip_until =
                        Some(float(c, f.can_skip_until, attr.value, "CAN-SKIP-UNTIL")?);
                }
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }
        Ok(sc)
    }
}

impl TextInspect for PartInf {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-PART-INF:").unwrap_or(raw);
        let f = &Self::F;
        let mut part_target = None;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            if attr.name == "PART-TARGET" {
                part_target = Some(positive_float(c, f.part_target, attr.value, "PART-TARGET")?);
            } else {
                attrs.unknown(c, attr);
            }
        }
        Ok(PartInf {
            part_target: part_target.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-PART-INF",
                name: "PART-TARGET",
            })?,
        })
    }
}

impl TextInspect for SkipInfo {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-SKIP:").unwrap_or(raw);
        let f = &Self::F;
        let mut skipped_segments = None;
        let mut recently_removed_dateranges = None;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "SKIPPED-SEGMENTS" => {
                    skipped_segments =
                        Some(uint(c, f.skipped_segments, attr.value, "SKIPPED-SEGMENTS")?);
                }
                "RECENTLY-REMOVED-DATERANGES" => {
                    recently_removed_dateranges =
                        Some(attr.quoted(c, f.recently_removed_dateranges)?);
                }
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }

        Ok(SkipInfo {
            skipped_segments: skipped_segments.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-SKIP",
                name: "SKIPPED-SEGMENTS",
            })?,
            recently_removed_dateranges,
        })
    }
}

impl TextInspect for InitMap {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-MAP:").unwrap_or(raw);
        let f = &Self::F;
        let mut uri = None;
        let mut byte_range = None;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "URI" => uri = Some(attr.nonempty(c, f.uri)?),
                "BYTERANGE" => {
                    byte_range = Some(attr.byte_range(c, f.byte_range)?);
                }
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }
        Ok(InitMap {
            uri: uri.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-MAP",
                name: "URI",
            })?,
            byte_range,
        })
    }
}

impl TextInspect for PartialSegment {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-PART:").unwrap_or(raw);
        let f = &Self::F;
        let mut uri = None;
        let mut duration = None;
        let mut independent = false;
        let mut byte_range = None;
        let mut gap = false;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "URI" => uri = Some(attr.nonempty(c, f.uri)?),
                "DURATION" => duration = Some(float(c, f.duration, attr.value, "DURATION")?),
                "INDEPENDENT" => independent = attr.yes_no(c, f.independent)?,
                "BYTERANGE" => {
                    byte_range = Some(attr.byte_range(c, f.byte_range)?);
                }
                "GAP" => gap = attr.yes_no(c, f.gap)?,
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }

        Ok(PartialSegment {
            uri: uri.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-PART",
                name: "URI",
            })?,
            duration: duration.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-PART",
                name: "DURATION",
            })?,
            independent,
            byte_range,
            gap,
        })
    }
}

impl TextInspect for PreloadHint {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-PRELOAD-HINT:").unwrap_or(raw);
        let f = &Self::F;
        let mut hint_type = None;
        let mut uri = None;
        let mut byte_range_start = None;
        let mut byte_range_length = None;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "TYPE" => {
                    hint_type = Some(
                        c.try_map_str(f.hint_type, attr.value, PreloadHintType::parse)
                            .map_err(|e| e.at_byte(c.byte_offset_of(attr.value)))?,
                    )
                }
                "URI" => uri = Some(attr.nonempty(c, f.uri)?),
                "BYTERANGE-START" => {
                    byte_range_start =
                        Some(uint(c, f.byte_range_start, attr.value, "BYTERANGE-START")?);
                }
                "BYTERANGE-LENGTH" => {
                    byte_range_length = Some(uint(
                        c,
                        f.byte_range_length,
                        attr.value,
                        "BYTERANGE-LENGTH",
                    )?);
                }
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }

        Ok(PreloadHint {
            hint_type: hint_type.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-PRELOAD-HINT",
                name: "TYPE",
            })?,
            uri: uri.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-PRELOAD-HINT",
                name: "URI",
            })?,
            byte_range_start,
            byte_range_length,
        })
    }
}

impl TextInspect for RenditionReport {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-RENDITION-REPORT:").unwrap_or(raw);
        let f = &Self::F;
        let mut uri = None;
        let mut last_msn = None;
        let mut last_part = None;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "URI" => uri = Some(attr.nonempty(c, f.uri)?),
                "LAST-MSN" => last_msn = Some(uint(c, f.last_msn, attr.value, "LAST-MSN")?),
                "LAST-PART" => last_part = Some(uint(c, f.last_part, attr.value, "LAST-PART")?),
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }

        Ok(RenditionReport {
            uri: uri.ok_or(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-RENDITION-REPORT",
                name: "URI",
            })?,
            last_msn,
            last_part,
        })
    }
}
