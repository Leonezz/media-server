//! RFC 8216bis M3U8 line and attribute-list parser backed by `wire_codec::TextCursor`.

use wire_codec::{FieldSpec, TextCursor, TextInspect, WireSchema};

use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{
        ByteRange, InitMap, MediaRendition, MediaSegment, MediaType, PartInf, PartialSegment,
        PlaylistType, PreloadHint, PreloadHintType, RenditionReport, Resolution, ServerControl,
        SkipInfo, VariantStream,
    },
};

// These tags can precede the first line that selects the playlist kind.
#[derive(Default, WireSchema)]
struct Preamble {
    version: Option<u8>,
    independent_segments: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaylistKindHint {
    Unknown,
    Master,
    Media,
}

/// Parse an M3U8 playlist on the zero-overhead production path (`PlainTextReader`).
pub fn parse_playlist(input: &str) -> HlsFormatResult<HlsPlaylist> {
    <HlsPlaylist as TextInspect>::parse_text(input)
}

/// Single normative cursor-based M3U8 parser shared by hot-path `parse_playlist`
/// (`PlainTextReader`) and byte-accurate syntax inspection (`InspectTextReader`).
pub fn decode_playlist_cursor<'a, C: TextCursor<'a>>(c: &mut C) -> HlsFormatResult<HlsPlaylist> {
    let first_raw = c
        .next_non_empty_trimmed_line()
        .ok_or(HlsFormatError::MissingHeader)?;
    let first = first_raw.strip_prefix('\u{feff}').unwrap_or(first_raw);
    c.try_map_str(HlsPlaylist::F.header, first, |s| {
        if s == "#EXTM3U" {
            Ok(s)
        } else {
            Err(HlsFormatError::MissingHeader)
        }
    })?;

    let mut kind = PlaylistKindHint::Unknown;
    let mut preamble = Preamble::default();

    // Master state
    let mut media_renditions = Vec::new();
    let mut variants = Vec::new();

    // Media state
    let mut target_duration: Option<u64> = None;
    let mut media_sequence: u64 = 0;
    let mut seen_media_sequence = false;
    let mut next_sequence: Option<u64> = None;
    let mut discontinuity_sequence: Option<u64> = None;
    let mut playlist_type: Option<PlaylistType> = None;
    let mut server_control: Option<ServerControl> = None;
    let mut part_inf: Option<PartInf> = None;
    let mut skip: Option<SkipInfo> = None;
    let mut current_init_map: Option<InitMap> = None;
    let mut current_init_dirty = false;
    let mut pending_discontinuity = false;
    let mut pending_program_date_time: Option<String> = None;
    let mut pending_byte_range: Option<ByteRange> = None;
    let mut pending_parts: Vec<PartialSegment> = Vec::new();
    let mut pending_extinf: Option<(&'a str, &'a str)> = None;
    let mut pending_stream_inf: Option<(&'a str, &'a str)> = None;
    let mut segments = Vec::new();
    let mut preload_hints = Vec::new();
    let mut rendition_reports = Vec::new();
    let mut end_list = false;

    // Syntax tree indices for repeated scopes/fields.
    let mut media_idx = 0u32;
    let mut variant_idx = 0u32;
    let mut part_idx = 0u32;
    let mut seg_idx = 0u32;
    let mut preload_idx = 0u32;
    let mut report_idx = 0u32;
    let mut comment_idx = 0u32;

    while let Some(line) = c.next_non_empty_trimmed_line() {
        if !line.starts_with('#') {
            if let Some((stream_line, stream_rest)) = pending_stream_inf.take() {
                let span_sub = span_between(c, stream_line, line);
                let variant =
                    c.scope_str_indexed(MasterPlaylist::F.variants, variant_idx, span_sub, |sc| {
                        let pv = decode_variant_inf_cursor(sc, stream_rest)?;
                        sc.record_str(VariantStream::F.uri, line);
                        Ok::<_, HlsFormatError>(VariantStream {
                            bandwidth: pv.bandwidth,
                            average_bandwidth: pv.average_bandwidth,
                            codecs: pv.codecs,
                            resolution: pv.resolution,
                            frame_rate: pv.frame_rate,
                            audio: pv.audio,
                            uri: line.to_owned(),
                        })
                    })?;
                variant_idx += 1;
                variants.push(variant);
                continue;
            }
            if let Some((extinf_line, extinf_rest)) = pending_extinf.take() {
                let span_sub = span_between(c, extinf_line, line);
                let seg =
                    c.scope_str_indexed(MediaPlaylist::F.segments, seg_idx, span_sub, |sc| {
                        let (duration, title) = decode_extinf_cursor(sc, extinf_rest)?;
                        sc.record_str(MediaSegment::F.uri, line);
                        let seq = next_sequence.unwrap_or(media_sequence);
                        let next_seq =
                            seq.checked_add(1)
                                .ok_or_else(|| HlsFormatError::InvalidNumber {
                                    context: "#EXT-X-MEDIA-SEQUENCE",
                                    detail: "media sequence number overflow".to_owned(),
                                })?;
                        next_sequence = Some(next_seq);
                        Ok::<_, HlsFormatError>(MediaSegment {
                            sequence: seq,
                            duration,
                            title,
                            uri: line.to_owned(),
                            byte_range: pending_byte_range.take(),
                            discontinuity: std::mem::take(&mut pending_discontinuity),
                            program_date_time: pending_program_date_time.take(),
                            init_map: if current_init_dirty {
                                current_init_dirty = false;
                                current_init_map.clone()
                            } else {
                                None
                            },
                            parts: std::mem::take(&mut pending_parts),
                        })
                    })?;
                seg_idx += 1;
                segments.push(seg);
                continue;
            }
            c.try_map_str::<(), _, _>(HlsPlaylist::F.tag, line, |u| {
                Err(HlsFormatError::InvalidTag {
                    tag: "#EXTINF",
                    detail: format!(
                        "unexpected standalone URI line `{u}` without preceding #EXTINF or #EXT-X-STREAM-INF"
                    ),
                })
            })?;
            unreachable!()
        }

        if let Some((stream_line, stream_rest)) = pending_stream_inf {
            if line.starts_with("#EXT") {
                c.scope_str_indexed(MasterPlaylist::F.variants, variant_idx, stream_line, |sc| {
                    let _ = decode_variant_inf_cursor(sc, stream_rest)?;
                    Err::<(), _>(HlsFormatError::UnexpectedEof {
                        tag: "#EXT-X-STREAM-INF",
                    })
                })?;
                unreachable!()
            } else {
                c.record_str_indexed(HlsPlaylist::F.comment, comment_idx, line);
                comment_idx += 1;
                continue;
            }
        }

        if line == "#EXT-X-INDEPENDENT-SEGMENTS" {
            c.record_str(Preamble::F.independent_segments, line);
            preamble.independent_segments = true;
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            if let Some((extinf_line, extinf_rest)) = pending_extinf.take() {
                c.scope_str_indexed(MediaPlaylist::F.segments, seg_idx, extinf_line, |sc| {
                    let _ = decode_extinf_cursor(sc, extinf_rest)?;
                    Err::<(), _>(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
                })?;
                unreachable!()
            }
            set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
            c.record_str(MediaPlaylist::F.end_list, line);
            end_list = true;
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
            c.record_str(MediaSegment::F.discontinuity, line);
            pending_discontinuity = true;
            continue;
        }

        let Some((tag, rest)) = line.split_once(':') else {
            c.record_str_indexed(HlsPlaylist::F.comment, comment_idx, line);
            comment_idx += 1;
            continue;
        };

        match tag {
            "#EXT-X-VERSION" => {
                preamble.version = Some(parse_u8_cursor(
                    c,
                    Preamble::F.version,
                    rest.trim(),
                    "#EXT-X-VERSION",
                )?);
            }
            "#EXT-X-MEDIA" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Master, line)?;
                let rendition =
                    c.scope_str_indexed(MasterPlaylist::F.media, media_idx, line, |sc| {
                        decode_media_rendition_cursor(sc, rest)
                    })?;
                media_idx += 1;
                media_renditions.push(rendition);
            }
            "#EXT-X-STREAM-INF" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Master, line)?;
                let mut check = wire_codec::PlainTextReader::new(c.root_str());
                if decode_variant_inf_cursor(&mut check, rest).is_err() {
                    c.scope_str_indexed(MasterPlaylist::F.variants, variant_idx, line, |sc| {
                        decode_variant_inf_cursor(sc, rest)
                    })?;
                    unreachable!()
                }
                pending_stream_inf = Some((line, rest));
            }
            "#EXT-X-TARGETDURATION" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                target_duration = Some(parse_u64_cursor(
                    c,
                    MediaPlaylist::F.target_duration,
                    rest.trim(),
                    "#EXT-X-TARGETDURATION",
                )?);
            }
            "#EXT-X-MEDIA-SEQUENCE" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                if seen_media_sequence
                    || !segments.is_empty()
                    || skip.is_some()
                    || pending_extinf.is_some()
                {
                    c.try_map_str::<(), _, _>(HlsPlaylist::F.tag, line, |_| {
                        Err(HlsFormatError::InvalidTag {
                            tag: "#EXT-X-MEDIA-SEQUENCE",
                            detail:
                                "#EXT-X-MEDIA-SEQUENCE must appear at most once and before any media segments or #EXT-X-SKIP"
                                    .to_owned(),
                        })
                    })?;
                    unreachable!()
                }
                seen_media_sequence = true;
                media_sequence = parse_u64_cursor(
                    c,
                    MediaPlaylist::F.media_sequence,
                    rest.trim(),
                    "#EXT-X-MEDIA-SEQUENCE",
                )?;
                next_sequence = Some(media_sequence);
            }
            "#EXT-X-DISCONTINUITY-SEQUENCE" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                discontinuity_sequence = Some(parse_u64_cursor(
                    c,
                    MediaPlaylist::F.discontinuity_sequence,
                    rest.trim(),
                    "#EXT-X-DISCONTINUITY-SEQUENCE",
                )?);
            }
            "#EXT-X-PLAYLIST-TYPE" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                let val_str = rest.trim();
                playlist_type = Some(c.try_map_str(
                    MediaPlaylist::F.playlist_type,
                    val_str,
                    PlaylistType::parse,
                )?);
            }
            "#EXT-X-SERVER-CONTROL" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                server_control =
                    Some(c.scope_str(MediaPlaylist::F.server_control, line, |sc| {
                        decode_server_control_cursor(sc, rest)
                    })?);
            }
            "#EXT-X-PART-INF" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                part_inf = Some(c.scope_str(MediaPlaylist::F.part_inf, line, |sc| {
                    decode_part_inf_cursor(sc, rest)
                })?);
            }
            "#EXT-X-SKIP" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                if skip.is_some() {
                    c.try_map_str::<(), _, _>(HlsPlaylist::F.tag, line, |_| {
                        Err(HlsFormatError::InvalidTag {
                            tag: "#EXT-X-SKIP",
                            detail: "duplicate #EXT-X-SKIP tag in media playlist".to_owned(),
                        })
                    })?;
                    unreachable!()
                }
                let info = c.scope_str(MediaPlaylist::F.skip, line, |sc| {
                    decode_skip_info_cursor(sc, rest)
                })?;
                let base_seq = next_sequence.unwrap_or(media_sequence);
                let advanced = base_seq.checked_add(info.skipped_segments).ok_or_else(|| {
                    HlsFormatError::InvalidNumber {
                        context: "SKIPPED-SEGMENTS",
                        detail: "media sequence number overflow in #EXT-X-SKIP".to_owned(),
                    }
                })?;
                next_sequence = Some(advanced);
                skip = Some(info);
            }
            "#EXT-X-MAP" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                let map = c.scope_str(MediaPlaylist::F.init_map, line, |sc| {
                    decode_init_map_cursor(sc, rest)
                })?;
                current_init_map = Some(map);
                current_init_dirty = true;
            }
            "#EXT-X-PROGRAM-DATE-TIME" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                let val_str = rest.trim();
                c.record_str(MediaSegment::F.program_date_time, val_str);
                pending_program_date_time = Some(val_str.to_owned());
            }
            "#EXT-X-BYTERANGE" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                let br_str = rest.trim();
                let br = c.scope_str(MediaSegment::F.byte_range, line, |sc| {
                    ByteRange::decode_from_cursor(sc, br_str)
                })?;
                pending_byte_range = Some(br);
            }
            "#EXT-X-PART" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                let part = c.scope_str_indexed(MediaSegment::F.parts, part_idx, line, |sc| {
                    decode_part_cursor(sc, rest)
                })?;
                part_idx += 1;
                pending_parts.push(part);
            }
            "#EXTINF" => {
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                if let Some((prev_line, prev_rest)) = pending_extinf.take() {
                    c.scope_str_indexed(MediaPlaylist::F.segments, seg_idx, prev_line, |sc| {
                        let _ = decode_extinf_cursor(sc, prev_rest)?;
                        Err::<(), _>(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
                    })?;
                    unreachable!()
                }
                let mut check = wire_codec::PlainTextReader::new(c.root_str());
                if decode_extinf_cursor(&mut check, rest).is_err() {
                    c.scope_str_indexed(MediaPlaylist::F.segments, seg_idx, line, |sc| {
                        decode_extinf_cursor(sc, rest)
                    })?;
                    unreachable!()
                }
                pending_extinf = Some((line, rest));
            }
            "#EXT-X-PRELOAD-HINT" => {
                if let Some((extinf_line, extinf_rest)) = pending_extinf.take() {
                    c.scope_str_indexed(MediaPlaylist::F.segments, seg_idx, extinf_line, |sc| {
                        let _ = decode_extinf_cursor(sc, extinf_rest)?;
                        Err::<(), _>(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
                    })?;
                    unreachable!()
                }
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                let hint =
                    c.scope_str_indexed(MediaPlaylist::F.preload_hints, preload_idx, line, |sc| {
                        decode_preload_hint_cursor(sc, rest)
                    })?;
                preload_idx += 1;
                preload_hints.push(hint);
            }
            "#EXT-X-RENDITION-REPORT" => {
                if let Some((extinf_line, extinf_rest)) = pending_extinf.take() {
                    c.scope_str_indexed(MediaPlaylist::F.segments, seg_idx, extinf_line, |sc| {
                        let _ = decode_extinf_cursor(sc, extinf_rest)?;
                        Err::<(), _>(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
                    })?;
                    unreachable!()
                }
                set_kind_cursor(c, &mut kind, PlaylistKindHint::Media, line)?;
                let report = c.scope_str_indexed(
                    MediaPlaylist::F.rendition_reports,
                    report_idx,
                    line,
                    |sc| decode_rendition_report_cursor(sc, rest),
                )?;
                report_idx += 1;
                rendition_reports.push(report);
            }
            _ => {
                c.record_str_indexed(HlsPlaylist::F.comment, comment_idx, line);
                comment_idx += 1;
            }
        }
    }

    if let Some((stream_line, stream_rest)) = pending_stream_inf.take() {
        c.scope_str_indexed(MasterPlaylist::F.variants, variant_idx, stream_line, |sc| {
            let _ = decode_variant_inf_cursor(sc, stream_rest)?;
            Err::<(), _>(HlsFormatError::UnexpectedEof {
                tag: "#EXT-X-STREAM-INF",
            })
        })?;
        unreachable!()
    }
    if let Some((extinf_line, extinf_rest)) = pending_extinf.take() {
        c.scope_str_indexed(MediaPlaylist::F.segments, seg_idx, extinf_line, |sc| {
            let _ = decode_extinf_cursor(sc, extinf_rest)?;
            Err::<(), _>(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
        })?;
        unreachable!()
    }

    let Preamble {
        version,
        independent_segments,
    } = preamble;
    match kind {
        PlaylistKindHint::Master => Ok(HlsPlaylist::Master(MasterPlaylist {
            version,
            independent_segments,
            media: media_renditions,
            variants,
        })),
        PlaylistKindHint::Media => {
            let td = target_duration.ok_or(HlsFormatError::InvalidTag {
                tag: "#EXT-X-TARGETDURATION",
                detail: "media playlist missing #EXT-X-TARGETDURATION".to_owned(),
            })?;
            let (init_map, trailing_init_map) = if current_init_dirty {
                if segments.is_empty() {
                    (current_init_map, None)
                } else {
                    (None, current_init_map)
                }
            } else {
                (None, None)
            };
            Ok(HlsPlaylist::Media(MediaPlaylist {
                version,
                target_duration: td,
                media_sequence,
                discontinuity_sequence,
                playlist_type,
                independent_segments,
                server_control,
                part_inf,
                skip,
                init_map,
                segments,
                trailing_init_map,
                trailing_discontinuity: pending_discontinuity,
                trailing_parts: pending_parts,
                preload_hints,
                rendition_reports,
                end_list,
            }))
        }
        PlaylistKindHint::Unknown => Ok(HlsPlaylist::Master(MasterPlaylist {
            version,
            independent_segments,
            media: Vec::new(),
            variants: Vec::new(),
        })),
    }
}

fn span_between<'a, C: TextCursor<'a>>(c: &C, start: &'a str, end: &'a str) -> &'a str {
    if let (Some(s_off), Some(e_off)) = (c.byte_offset_of(start), c.byte_offset_of(end)) {
        let end_byte = e_off + end.len();
        if s_off <= end_byte && end_byte <= c.root_str().len() {
            return &c.root_str()[s_off..end_byte];
        }
    }
    start
}

fn set_kind_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    hint: &mut PlaylistKindHint,
    next: PlaylistKindHint,
    line: &'a str,
) -> HlsFormatResult<()> {
    match (*hint, next) {
        (PlaylistKindHint::Unknown, target) => {
            *hint = target;
            Ok(())
        }
        (a, b) if a == b => Ok(()),
        _ => {
            c.try_map_str::<(), _, _>(HlsPlaylist::F.tag, line, |_| {
                Err(HlsFormatError::MixedPlaylistType)
            })?;
            unreachable!()
        }
    }
}

struct PendingVariant {
    bandwidth: u64,
    average_bandwidth: Option<u64>,
    codecs: Option<String>,
    resolution: Option<Resolution>,
    frame_rate: Option<f64>,
    audio: Option<String>,
}

fn parse_attr_list_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
    unknown_field: FieldSpec,
) -> HlsFormatResult<Vec<(&'a str, &'a str, &'a str)>> {
    let mut attrs: Vec<(&'a str, &'a str, &'a str)> = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let item = raw[start..i].trim();
                if item.is_empty() {
                    c.try_map_str::<(), _, _>(unknown_field, raw, |r| {
                        Err(HlsFormatError::InvalidAttribute {
                            name: r.to_owned(),
                            detail: "empty attribute in attribute-list".to_owned(),
                        })
                    })?;
                    unreachable!()
                }
                let (k, v) = split_kv_cursor(c, item, unknown_field)?;
                if attrs.iter().any(|(_, existing, _)| *existing == k) {
                    c.try_map_str::<(), _, _>(unknown_field, item, |_| {
                        Err(HlsFormatError::InvalidAttribute {
                            name: k.to_owned(),
                            detail: format!("duplicate attribute `{k}` in attribute-list"),
                        })
                    })?;
                    unreachable!()
                }
                attrs.push((item, k, v));
                start = i + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        c.try_map_str::<(), _, _>(unknown_field, raw, |r| {
            Err(HlsFormatError::InvalidAttribute {
                name: r.to_owned(),
                detail: "unterminated quoted string".to_owned(),
            })
        })?;
        unreachable!()
    }
    let tail = raw[start..].trim();
    if tail.is_empty() {
        c.try_map_str::<(), _, _>(unknown_field, raw, |r| {
            Err(HlsFormatError::InvalidAttribute {
                name: r.to_owned(),
                detail: "empty attribute in attribute-list".to_owned(),
            })
        })?;
        unreachable!()
    }
    let (k, v) = split_kv_cursor(c, tail, unknown_field)?;
    if attrs.iter().any(|(_, existing, _)| *existing == k) {
        c.try_map_str::<(), _, _>(unknown_field, tail, |_| {
            Err(HlsFormatError::InvalidAttribute {
                name: k.to_owned(),
                detail: format!("duplicate attribute `{k}` in attribute-list"),
            })
        })?;
        unreachable!()
    }
    attrs.push((tail, k, v));
    Ok(attrs)
}

fn split_kv_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    item: &'a str,
    unknown_field: FieldSpec,
) -> HlsFormatResult<(&'a str, &'a str)> {
    let Some((k, v)) = item.split_once('=') else {
        c.try_map_str::<(), _, _>(unknown_field, item, |it| {
            Err(HlsFormatError::InvalidAttribute {
                name: it.to_owned(),
                detail: "expected KEY=VALUE".to_owned(),
            })
        })?;
        unreachable!()
    };
    let k = k.trim();
    let v = v.trim();
    if k.is_empty()
        || !k
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
    {
        c.try_map_str::<(), _, _>(unknown_field, item, |_| {
            Err(HlsFormatError::InvalidAttribute {
                name: k.to_owned(),
                detail: "invalid HLS attribute name".to_owned(),
            })
        })?;
        unreachable!()
    }
    if v.is_empty() {
        c.try_map_str::<(), _, _>(unknown_field, item, |_| {
            Err(HlsFormatError::InvalidAttribute {
                name: k.to_owned(),
                detail: "empty HLS attribute value".to_owned(),
            })
        })?;
        unreachable!()
    }
    if let Some(rest) = v.strip_prefix('"') {
        let Some(inner) = rest.strip_suffix('"') else {
            c.try_map_str::<(), _, _>(unknown_field, v, |_| {
                Err(HlsFormatError::InvalidAttribute {
                    name: k.to_owned(),
                    detail: format!("malformed quoted string `{v}`"),
                })
            })?;
            unreachable!()
        };
        if inner.contains('"') {
            c.try_map_str::<(), _, _>(unknown_field, v, |_| {
                Err(HlsFormatError::InvalidAttribute {
                    name: k.to_owned(),
                    detail: format!("quoted string must not contain interior quotes: `{v}`"),
                })
            })?;
            unreachable!()
        }
    } else if v.contains('"') {
        c.try_map_str::<(), _, _>(unknown_field, v, |_| {
            Err(HlsFormatError::InvalidAttribute {
                name: k.to_owned(),
                detail: format!("unquoted attribute value must not contain quotes: `{v}`"),
            })
        })?;
        unreachable!()
    }
    Ok((k, v))
}

fn unquote_slice<'a>(raw: &'a str, name: &str) -> HlsFormatResult<&'a str> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| HlsFormatError::InvalidAttribute {
            name: name.to_owned(),
            detail: format!("expected quoted string, got `{raw}`"),
        })?;
    if inner.contains('"') {
        return Err(HlsFormatError::InvalidAttribute {
            name: name.to_owned(),
            detail: format!("quoted string must not contain interior quotes: `{raw}`"),
        });
    }
    Ok(inner)
}

fn parse_non_empty_quoted_str_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    attr_name: &str,
) -> HlsFormatResult<String> {
    c.try_map_str(field, raw, |s| {
        let inner = unquote_slice(s, attr_name)?;
        if inner.trim().is_empty() {
            return Err(HlsFormatError::InvalidAttribute {
                name: attr_name.to_owned(),
                detail: format!("{attr_name} must not be empty"),
            });
        }
        Ok(inner.to_owned())
    })
}

fn parse_quoted_str_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    attr_name: &str,
) -> HlsFormatResult<String> {
    c.try_map_str(field, raw, |s| {
        unquote_slice(s, attr_name).map(str::to_owned)
    })
}

fn decode_quoted_byterange_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    attr_name: &str,
) -> HlsFormatResult<ByteRange> {
    match unquote_slice(raw, attr_name) {
        Ok(inner) => c.scope_str(field, inner, |sc| ByteRange::decode_from_cursor(sc, inner)),
        Err(err) => {
            c.try_map_str::<(), _, _>(field, raw, |_| Err(err))?;
            unreachable!()
        }
    }
}

fn parse_yes_no_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    name: &str,
) -> HlsFormatResult<bool> {
    c.try_map_str(field, raw, |s| match s {
        "YES" => Ok(true),
        "NO" => Ok(false),
        other => Err(HlsFormatError::InvalidAttribute {
            name: name.to_owned(),
            detail: format!("expected YES or NO, got `{other}`"),
        }),
    })
}

fn parse_u8_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<u8> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        HlsFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_u32_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<u32> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        HlsFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_u64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<u64> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        HlsFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_f64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<f64> {
    c.try_map_float_str(field, raw, |s| {
        let val = s
            .parse::<f64>()
            .map_err(|e| HlsFormatError::InvalidNumber {
                context,
                detail: e.to_string(),
            })?;
        if !val.is_finite() || val < 0.0 {
            return Err(HlsFormatError::InvalidNumber {
                context,
                detail: format!("non-finite or negative float `{s}`"),
            });
        }
        Ok((val, val))
    })
}

fn parse_positive_f64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<f64> {
    c.try_map_float_str(field, raw, |s| {
        let val = s
            .parse::<f64>()
            .map_err(|e| HlsFormatError::InvalidNumber {
                context,
                detail: e.to_string(),
            })?;
        if !val.is_finite() || val <= 0.0 {
            return Err(HlsFormatError::InvalidNumber {
                context,
                detail: format!("expected positive float > 0.0, got `{s}`"),
            });
        }
        Ok((val, val))
    })
}

pub(crate) fn decode_media_rendition_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<MediaRendition> {
    let f = &MediaRendition::F;
    let mut media_type = None;
    let mut group_id = None;
    let mut name = None;
    let mut language = None;
    let mut default = false;
    let mut autoselect = false;
    let mut uri = None;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "TYPE" => media_type = Some(c.try_map_str(f.media_type, v, MediaType::parse)?),
            "GROUP-ID" => group_id = Some(parse_non_empty_quoted_str_cursor(c, f.group_id, v, k)?),
            "NAME" => name = Some(parse_non_empty_quoted_str_cursor(c, f.name, v, k)?),
            "LANGUAGE" => language = Some(parse_quoted_str_cursor(c, f.language, v, k)?),
            "DEFAULT" => default = parse_yes_no_cursor(c, f.default, v, k)?,
            "AUTOSELECT" => autoselect = parse_yes_no_cursor(c, f.autoselect, v, k)?,
            "URI" => uri = Some(parse_non_empty_quoted_str_cursor(c, f.uri, v, k)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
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
        uri,
    })
}

fn decode_variant_inf_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<PendingVariant> {
    let f = &VariantStream::F;
    let mut bandwidth = None;
    let mut average_bandwidth = None;
    let mut codecs = None;
    let mut resolution = None;
    let mut frame_rate = None;
    let mut audio = None;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "BANDWIDTH" => bandwidth = Some(parse_u64_cursor(c, f.bandwidth, v, "BANDWIDTH")?),
            "AVERAGE-BANDWIDTH" => {
                average_bandwidth = Some(parse_u64_cursor(
                    c,
                    f.average_bandwidth,
                    v,
                    "AVERAGE-BANDWIDTH",
                )?);
            }
            "CODECS" => codecs = Some(parse_quoted_str_cursor(c, f.codecs, v, k)?),
            "RESOLUTION" => {
                resolution =
                    Some(c.scope_str(f.resolution, v, |sc| Resolution::decode_from_cursor(sc, v))?);
            }
            "FRAME-RATE" => {
                frame_rate = Some(parse_positive_f64_cursor(c, f.frame_rate, v, "FRAME-RATE")?);
            }
            "AUDIO" => audio = Some(parse_quoted_str_cursor(c, f.audio, v, k)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
            }
        }
    }

    Ok(PendingVariant {
        bandwidth: bandwidth.ok_or(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-STREAM-INF",
            name: "BANDWIDTH",
        })?,
        average_bandwidth,
        codecs,
        resolution,
        frame_rate,
        audio,
    })
}

pub(crate) fn decode_server_control_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<ServerControl> {
    let f = &ServerControl::F;
    let mut sc = ServerControl::default();
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "CAN-BLOCK-RELOAD" => {
                sc.can_block_reload = parse_yes_no_cursor(c, f.can_block_reload, v, k)?;
            }
            "PART-HOLD-BACK" => {
                sc.part_hold_back =
                    Some(parse_f64_cursor(c, f.part_hold_back, v, "PART-HOLD-BACK")?);
            }
            "HOLD-BACK" => {
                sc.hold_back = Some(parse_f64_cursor(c, f.hold_back, v, "HOLD-BACK")?);
            }
            "CAN-SKIP-UNTIL" => {
                sc.can_skip_until =
                    Some(parse_f64_cursor(c, f.can_skip_until, v, "CAN-SKIP-UNTIL")?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
            }
        }
    }
    Ok(sc)
}

pub(crate) fn decode_part_inf_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<PartInf> {
    let f = &PartInf::F;
    let mut part_target = None;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        if k == "PART-TARGET" {
            part_target = Some(parse_positive_f64_cursor(
                c,
                f.part_target,
                v,
                "PART-TARGET",
            )?);
        } else {
            c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
            unknown_idx += 1;
        }
    }
    Ok(PartInf {
        part_target: part_target.ok_or(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-PART-INF",
            name: "PART-TARGET",
        })?,
    })
}

pub(crate) fn decode_skip_info_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<SkipInfo> {
    let f = &SkipInfo::F;
    let mut skipped_segments = None;
    let mut recently_removed_dateranges = None;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "SKIPPED-SEGMENTS" => {
                skipped_segments = Some(parse_u64_cursor(
                    c,
                    f.skipped_segments,
                    v,
                    "SKIPPED-SEGMENTS",
                )?);
            }
            "RECENTLY-REMOVED-DATERANGES" => {
                recently_removed_dateranges = Some(parse_quoted_str_cursor(
                    c,
                    f.recently_removed_dateranges,
                    v,
                    k,
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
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

pub(crate) fn decode_init_map_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<InitMap> {
    let f = &InitMap::F;
    let mut uri = None;
    let mut byte_range = None;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "URI" => uri = Some(parse_non_empty_quoted_str_cursor(c, f.uri, v, k)?),
            "BYTERANGE" => {
                byte_range = Some(decode_quoted_byterange_cursor(c, f.byte_range, v, k)?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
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

pub(crate) fn decode_part_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<PartialSegment> {
    let f = &PartialSegment::F;
    let mut uri = None;
    let mut duration = None;
    let mut independent = false;
    let mut byte_range = None;
    let mut gap = false;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "URI" => uri = Some(parse_non_empty_quoted_str_cursor(c, f.uri, v, k)?),
            "DURATION" => duration = Some(parse_f64_cursor(c, f.duration, v, "DURATION")?),
            "INDEPENDENT" => independent = parse_yes_no_cursor(c, f.independent, v, k)?,
            "BYTERANGE" => {
                byte_range = Some(decode_quoted_byterange_cursor(c, f.byte_range, v, k)?);
            }
            "GAP" => gap = parse_yes_no_cursor(c, f.gap, v, k)?,
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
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

fn decode_extinf_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<(f64, Option<String>)> {
    let f = &MediaSegment::F;
    match raw.split_once(',') {
        Some((d, t)) => {
            let dur = parse_f64_cursor(c, f.duration, d.trim(), "#EXTINF")?;
            let t_trim = t.trim();
            let title = if t_trim.is_empty() {
                None
            } else {
                c.record_str(f.title, t_trim);
                Some(t_trim.to_owned())
            };
            Ok((dur, title))
        }
        None => {
            let dur = parse_f64_cursor(c, f.duration, raw.trim(), "#EXTINF")?;
            Ok((dur, None))
        }
    }
}

pub(crate) fn decode_preload_hint_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<PreloadHint> {
    let f = &PreloadHint::F;
    let mut hint_type = None;
    let mut uri = None;
    let mut byte_range_start = None;
    let mut byte_range_length = None;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "TYPE" => hint_type = Some(c.try_map_str(f.hint_type, v, PreloadHintType::parse)?),
            "URI" => uri = Some(parse_non_empty_quoted_str_cursor(c, f.uri, v, k)?),
            "BYTERANGE-START" => {
                byte_range_start = Some(parse_u64_cursor(
                    c,
                    f.byte_range_start,
                    v,
                    "BYTERANGE-START",
                )?);
            }
            "BYTERANGE-LENGTH" => {
                byte_range_length = Some(parse_u64_cursor(
                    c,
                    f.byte_range_length,
                    v,
                    "BYTERANGE-LENGTH",
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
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

pub(crate) fn decode_rendition_report_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
) -> HlsFormatResult<RenditionReport> {
    let f = &RenditionReport::F;
    let mut uri = None;
    let mut last_msn = None;
    let mut last_part = None;
    let mut unknown_idx = 0u32;

    for (item, k, v) in parse_attr_list_cursor(c, raw, f.unknown_attribute)? {
        match k {
            "URI" => uri = Some(parse_non_empty_quoted_str_cursor(c, f.uri, v, k)?),
            "LAST-MSN" => last_msn = Some(parse_u64_cursor(c, f.last_msn, v, "LAST-MSN")?),
            "LAST-PART" => last_part = Some(parse_u32_cursor(c, f.last_part, v, "LAST-PART")?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_idx, item);
                unknown_idx += 1;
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
