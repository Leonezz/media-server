//! Standalone attribute tags and playlist records share these typed decoders.
use wire_codec::{StructSchema, TextCursor, TextInspect};

use super::attributes::{Attributes, float, positive_float, uint};
use crate::{
    errors::HlsFormatError,
    types::{
        DateRange, EncryptionKey, InitMap, KeyMethod, MediaRendition, MediaType, PartInf,
        PartialSegment, PreloadHint, PreloadHintType, RenditionReport, ServerControl, SkipInfo,
        parse_hex_iv_128, validate_hex_sequence,
    },
};

impl TextInspect for EncryptionKey {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw
            .strip_prefix("#EXT-X-SESSION-KEY:")
            .or_else(|| raw.strip_prefix("#EXT-X-KEY:"))
            .unwrap_or(raw);
        let f = &Self::F;
        let mut method = None;
        let mut uri = None;
        let mut iv = None;
        let mut keyformat = None;
        let mut keyformat_versions = None;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "METHOD" => {
                    method = Some(
                        c.try_map_str(f.method, attr.value, KeyMethod::parse)
                            .map_err(|e| e.at_byte(c.byte_offset_of(attr.value)))?,
                    );
                }
                "URI" => uri = Some(attr.nonempty(c, f.uri)?),
                "IV" => {
                    iv = Some(
                        c.try_map_str(f.iv, attr.value, |s| {
                            let bytes = parse_hex_iv_128(s)?;
                            Ok::<_, HlsFormatError>(bytes)
                        })
                        .map_err(|e| e.at_byte(c.byte_offset_of(attr.value)))?,
                    );
                }
                "KEYFORMAT" => keyformat = Some(attr.nonempty(c, f.keyformat)?),
                "KEYFORMATVERSIONS" => {
                    keyformat_versions = Some(attr.nonempty(c, f.keyformat_versions)?);
                }
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }

        let method = method.ok_or(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-KEY",
            name: "METHOD",
        })?;
        if method == KeyMethod::None {
            if uri.is_some() || iv.is_some() || keyformat.is_some() || keyformat_versions.is_some()
            {
                return Err(HlsFormatError::InvalidAttribute {
                    name: "METHOD",
                    detail: "METHOD=NONE must not carry URI, IV, KEYFORMAT, or KEYFORMATVERSIONS",
                    byte_offset: c.byte_offset_of(raw),
                });
            }
        } else if uri.is_none() {
            return Err(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-KEY",
                name: "URI",
            });
        }

        Ok(EncryptionKey {
            method,
            uri,
            iv,
            keyformat,
            keyformat_versions,
        })
    }
}

impl TextInspect for DateRange {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let raw = c.remaining_str().trim();
        let raw = raw.strip_prefix("#EXT-X-DATERANGE:").unwrap_or(raw);
        let f = &Self::F;
        let mut id = None;
        let mut class = None;
        let mut start_date = None;
        let mut end_date = None;
        let mut duration = None;
        let mut planned_duration = None;
        let mut scte35_cmd = None;
        let mut scte35_out = None;
        let mut scte35_in = None;
        let mut end_on_next = false;
        let mut client_attributes = Vec::new();
        let mut client_attr_idx = 0u32;
        let mut attrs = Attributes::new(raw, f.unknown_attribute);

        while let Some(attr) = attrs.next(c)? {
            match attr.name {
                "ID" => id = Some(attr.nonempty(c, f.id)?),
                "CLASS" => class = Some(attr.nonempty(c, f.class)?),
                "START-DATE" => start_date = Some(attr.nonempty(c, f.start_date)?),
                "END-DATE" => end_date = Some(attr.nonempty(c, f.end_date)?),
                "DURATION" => {
                    duration = Some(float(c, f.duration, attr.value, "DURATION")?);
                }
                "PLANNED-DURATION" => {
                    planned_duration = Some(float(
                        c,
                        f.planned_duration,
                        attr.value,
                        "PLANNED-DURATION",
                    )?);
                }
                "SCTE35-CMD" => {
                    scte35_cmd = Some(
                        c.try_map_str(f.scte35_cmd, attr.value, |s| {
                            validate_hex_sequence("SCTE35-CMD", s)?;
                            Ok::<_, HlsFormatError>(s.to_owned())
                        })
                        .map_err(|e| e.at_byte(c.byte_offset_of(attr.value)))?,
                    );
                }
                "SCTE35-OUT" => {
                    scte35_out = Some(
                        c.try_map_str(f.scte35_out, attr.value, |s| {
                            validate_hex_sequence("SCTE35-OUT", s)?;
                            Ok::<_, HlsFormatError>(s.to_owned())
                        })
                        .map_err(|e| e.at_byte(c.byte_offset_of(attr.value)))?,
                    );
                }
                "SCTE35-IN" => {
                    scte35_in = Some(
                        c.try_map_str(f.scte35_in, attr.value, |s| {
                            validate_hex_sequence("SCTE35-IN", s)?;
                            Ok::<_, HlsFormatError>(s.to_owned())
                        })
                        .map_err(|e| e.at_byte(c.byte_offset_of(attr.value)))?,
                    );
                }
                "END-ON-NEXT" => end_on_next = attr.yes_no(c, f.end_on_next)?,
                name if name.starts_with("X-") => {
                    c.record_str_indexed(f.client_attribute, client_attr_idx, attr.value);
                    client_attr_idx += 1;
                    client_attributes.push((name.to_owned(), attr.value.to_owned()));
                }
                _ => {
                    attrs.unknown(c, attr);
                }
            }
        }

        let id = id.ok_or(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-DATERANGE",
            name: "ID",
        })?;
        let start_date = start_date.ok_or(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-DATERANGE",
            name: "START-DATE",
        })?;
        if end_on_next && class.is_none() {
            return Err(HlsFormatError::MissingAttribute {
                tag: "#EXT-X-DATERANGE",
                name: "CLASS",
            });
        }

        Ok(DateRange {
            id,
            class,
            start_date,
            end_date,
            duration,
            planned_duration,
            scte35_cmd,
            scte35_out,
            scte35_in,
            end_on_next,
            client_attributes,
        })
    }
}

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
        let mut forced = false;
        let mut characteristics = None;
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
                "FORCED" => forced = attr.yes_no(c, f.forced)?,
                "CHARACTERISTICS" => {
                    characteristics = Some(attr.quoted(c, f.characteristics)?);
                }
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
            forced,
            characteristics,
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
