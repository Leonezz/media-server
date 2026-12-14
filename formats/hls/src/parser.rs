//! RFC 8216bis M3U8 line and attribute-list parser.

use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{
        ByteRange, InitMap, MediaRendition, MediaSegment, MediaType, PartInf, PartialSegment,
        PlaylistType, PreloadHint, PreloadHintType, RenditionReport, Resolution, ServerControl,
        VariantStream,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaylistKindHint {
    Unknown,
    Master,
    Media,
}

pub fn parse_playlist(input: &str) -> HlsFormatResult<HlsPlaylist> {
    let mut lines = input
        .lines()
        .map(|l| l.trim_end_matches('\r').trim())
        .filter(|l| !l.is_empty());

    let first = lines.next().ok_or(HlsFormatError::MissingHeader)?;
    let first = first.strip_prefix('\u{feff}').unwrap_or(first);
    if first != "#EXTM3U" {
        return Err(HlsFormatError::MissingHeader);
    }

    let mut kind = PlaylistKindHint::Unknown;
    let mut version: Option<u8> = None;
    let mut independent_segments = false;

    // Master state
    let mut media_renditions = Vec::new();
    let mut variants = Vec::new();
    let mut pending_variant: Option<PendingVariant> = None;

    // Media state
    let mut target_duration: Option<u64> = None;
    let mut media_sequence: u64 = 0;
    let mut next_sequence: Option<u64> = None;
    let mut discontinuity_sequence: Option<u64> = None;
    let mut playlist_type: Option<PlaylistType> = None;
    let mut server_control: Option<ServerControl> = None;
    let mut part_inf: Option<PartInf> = None;
    let mut current_init_map: Option<InitMap> = None;
    let mut current_init_dirty = false;
    let mut pending_discontinuity = false;
    let mut pending_program_date_time: Option<String> = None;
    let mut pending_byte_range: Option<ByteRange> = None;
    let mut pending_parts: Vec<PartialSegment> = Vec::new();
    let mut pending_extinf: Option<(f64, Option<String>)> = None;
    let mut segments = Vec::new();
    let mut preload_hints = Vec::new();
    let mut rendition_reports = Vec::new();
    let mut end_list = false;

    for line in lines {
        if let Some(variant) = pending_variant.take() {
            if line.starts_with('#') {
                return Err(HlsFormatError::UnexpectedEof {
                    tag: "#EXT-X-STREAM-INF",
                });
            }
            variants.push(VariantStream {
                bandwidth: variant.bandwidth,
                average_bandwidth: variant.average_bandwidth,
                codecs: variant.codecs,
                resolution: variant.resolution,
                frame_rate: variant.frame_rate,
                audio: variant.audio,
                uri: line.to_owned(),
            });
            continue;
        }

        if let Some((duration, title)) = pending_extinf.take() {
            if line.starts_with('#') {
                return Err(HlsFormatError::UnexpectedEof { tag: "#EXTINF" });
            }
            let seq = next_sequence.unwrap_or(media_sequence);
            next_sequence = Some(seq + 1);
            segments.push(MediaSegment {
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
            });
            continue;
        }

        if !line.starts_with('#') {
            continue;
        }

        if line == "#EXT-X-INDEPENDENT-SEGMENTS" {
            independent_segments = true;
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            set_kind(&mut kind, PlaylistKindHint::Media)?;
            end_list = true;
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            set_kind(&mut kind, PlaylistKindHint::Media)?;
            pending_discontinuity = true;
            continue;
        }

        let Some((tag, rest)) = line.split_once(':') else {
            continue;
        };

        match tag {
            "#EXT-X-VERSION" => {
                version = Some(parse_u8(rest.trim(), "#EXT-X-VERSION")?);
            }
            "#EXT-X-MEDIA" => {
                set_kind(&mut kind, PlaylistKindHint::Master)?;
                media_renditions.push(parse_media_rendition(rest)?);
            }
            "#EXT-X-STREAM-INF" => {
                set_kind(&mut kind, PlaylistKindHint::Master)?;
                pending_variant = Some(parse_variant_inf(rest)?);
            }
            "#EXT-X-TARGETDURATION" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                target_duration = Some(parse_u64(rest.trim(), "#EXT-X-TARGETDURATION")?);
            }
            "#EXT-X-MEDIA-SEQUENCE" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                media_sequence = parse_u64(rest.trim(), "#EXT-X-MEDIA-SEQUENCE")?;
                if next_sequence.is_none() {
                    next_sequence = Some(media_sequence);
                }
            }
            "#EXT-X-DISCONTINUITY-SEQUENCE" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                discontinuity_sequence =
                    Some(parse_u64(rest.trim(), "#EXT-X-DISCONTINUITY-SEQUENCE")?);
            }
            "#EXT-X-PLAYLIST-TYPE" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                playlist_type = Some(PlaylistType::parse(rest)?);
            }
            "#EXT-X-SERVER-CONTROL" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                server_control = Some(parse_server_control(rest)?);
            }
            "#EXT-X-PART-INF" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                part_inf = Some(parse_part_inf(rest)?);
            }
            "#EXT-X-MAP" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                current_init_map = Some(parse_init_map(rest)?);
                current_init_dirty = true;
            }
            "#EXT-X-PROGRAM-DATE-TIME" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                pending_program_date_time = Some(rest.trim().to_owned());
            }
            "#EXT-X-BYTERANGE" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                pending_byte_range = Some(ByteRange::parse(rest.trim())?);
            }
            "#EXT-X-PART" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                pending_parts.push(parse_part(rest)?);
            }
            "#EXTINF" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                pending_extinf = Some(parse_extinf(rest)?);
            }
            "#EXT-X-PRELOAD-HINT" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                preload_hints.push(parse_preload_hint(rest)?);
            }
            "#EXT-X-RENDITION-REPORT" => {
                set_kind(&mut kind, PlaylistKindHint::Media)?;
                rendition_reports.push(parse_rendition_report(rest)?);
            }
            _ => {}
        }
    }

    if pending_variant.is_some() {
        return Err(HlsFormatError::UnexpectedEof {
            tag: "#EXT-X-STREAM-INF",
        });
    }
    if pending_extinf.is_some() {
        return Err(HlsFormatError::UnexpectedEof { tag: "#EXTINF" });
    }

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
            Ok(HlsPlaylist::Media(MediaPlaylist {
                version,
                target_duration: td,
                media_sequence,
                discontinuity_sequence,
                playlist_type,
                independent_segments,
                server_control,
                part_inf,
                init_map: if segments.is_empty() && current_init_dirty {
                    current_init_map
                } else {
                    None
                },
                segments,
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

fn set_kind(hint: &mut PlaylistKindHint, next: PlaylistKindHint) -> HlsFormatResult<()> {
    match (*hint, next) {
        (PlaylistKindHint::Unknown, target) => {
            *hint = target;
            Ok(())
        }
        (a, b) if a == b => Ok(()),
        _ => Err(HlsFormatError::MixedPlaylistType),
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

fn parse_attr_list(raw: &str) -> HlsFormatResult<Vec<(&str, &str)>> {
    let mut attrs = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let item = raw[start..i].trim();
                if !item.is_empty() {
                    attrs.push(split_kv(item)?);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return Err(HlsFormatError::InvalidAttribute {
            name: raw.to_owned(),
            detail: "unterminated quoted string".to_owned(),
        });
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        attrs.push(split_kv(tail)?);
    }
    Ok(attrs)
}

fn split_kv(item: &str) -> HlsFormatResult<(&str, &str)> {
    let (k, v) = item
        .split_once('=')
        .ok_or_else(|| HlsFormatError::InvalidAttribute {
            name: item.to_owned(),
            detail: "expected KEY=VALUE".to_owned(),
        })?;
    Ok((k.trim(), v.trim()))
}

fn unquote(raw: &str, name: &str) -> HlsFormatResult<String> {
    raw.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .map(str::to_owned)
        .ok_or_else(|| HlsFormatError::InvalidAttribute {
            name: name.to_owned(),
            detail: format!("expected quoted string, got `{raw}`"),
        })
}

fn parse_yes_no(raw: &str, name: &str) -> HlsFormatResult<bool> {
    match raw {
        "YES" => Ok(true),
        "NO" => Ok(false),
        other => Err(HlsFormatError::InvalidAttribute {
            name: name.to_owned(),
            detail: format!("expected YES or NO, got `{other}`"),
        }),
    }
}

fn parse_u8(raw: &str, context: &'static str) -> HlsFormatResult<u8> {
    raw.parse::<u8>()
        .map_err(|e| HlsFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        })
}

fn parse_u32(raw: &str, context: &'static str) -> HlsFormatResult<u32> {
    raw.parse::<u32>()
        .map_err(|e| HlsFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        })
}

fn parse_u64(raw: &str, context: &'static str) -> HlsFormatResult<u64> {
    raw.parse::<u64>()
        .map_err(|e| HlsFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        })
}

fn parse_f64(raw: &str, context: &'static str) -> HlsFormatResult<f64> {
    let val = raw
        .parse::<f64>()
        .map_err(|e| HlsFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        })?;
    if !val.is_finite() || val < 0.0 {
        return Err(HlsFormatError::InvalidNumber {
            context,
            detail: format!("non-finite or negative float `{raw}`"),
        });
    }
    Ok(val)
}

fn parse_media_rendition(raw: &str) -> HlsFormatResult<MediaRendition> {
    let mut media_type = None;
    let mut group_id = None;
    let mut name = None;
    let mut language = None;
    let mut default = false;
    let mut autoselect = false;
    let mut uri = None;

    for (k, v) in parse_attr_list(raw)? {
        match k {
            "TYPE" => media_type = Some(MediaType::parse(v)?),
            "GROUP-ID" => group_id = Some(unquote(v, k)?),
            "NAME" => name = Some(unquote(v, k)?),
            "LANGUAGE" => language = Some(unquote(v, k)?),
            "DEFAULT" => default = parse_yes_no(v, k)?,
            "AUTOSELECT" => autoselect = parse_yes_no(v, k)?,
            "URI" => uri = Some(unquote(v, k)?),
            _ => {}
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

fn parse_variant_inf(raw: &str) -> HlsFormatResult<PendingVariant> {
    let mut bandwidth = None;
    let mut average_bandwidth = None;
    let mut codecs = None;
    let mut resolution = None;
    let mut frame_rate = None;
    let mut audio = None;

    for (k, v) in parse_attr_list(raw)? {
        match k {
            "BANDWIDTH" => bandwidth = Some(parse_u64(v, "BANDWIDTH")?),
            "AVERAGE-BANDWIDTH" => average_bandwidth = Some(parse_u64(v, "AVERAGE-BANDWIDTH")?),
            "CODECS" => codecs = Some(unquote(v, k)?),
            "RESOLUTION" => resolution = Some(Resolution::parse(v)?),
            "FRAME-RATE" => frame_rate = Some(parse_f64(v, "FRAME-RATE")?),
            "AUDIO" => audio = Some(unquote(v, k)?),
            _ => {}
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

fn parse_server_control(raw: &str) -> HlsFormatResult<ServerControl> {
    let mut sc = ServerControl::default();
    for (k, v) in parse_attr_list(raw)? {
        match k {
            "CAN-BLOCK-RELOAD" => sc.can_block_reload = parse_yes_no(v, k)?,
            "PART-HOLD-BACK" => sc.part_hold_back = Some(parse_f64(v, "PART-HOLD-BACK")?),
            "HOLD-BACK" => sc.hold_back = Some(parse_f64(v, "HOLD-BACK")?),
            "CAN-SKIP-UNTIL" => sc.can_skip_until = Some(parse_f64(v, "CAN-SKIP-UNTIL")?),
            _ => {}
        }
    }
    Ok(sc)
}

fn parse_part_inf(raw: &str) -> HlsFormatResult<PartInf> {
    let mut part_target = None;
    for (k, v) in parse_attr_list(raw)? {
        if k == "PART-TARGET" {
            part_target = Some(parse_f64(v, "PART-TARGET")?);
        }
    }
    Ok(PartInf {
        part_target: part_target.ok_or(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-PART-INF",
            name: "PART-TARGET",
        })?,
    })
}

fn parse_init_map(raw: &str) -> HlsFormatResult<InitMap> {
    let mut uri = None;
    let mut byte_range = None;
    for (k, v) in parse_attr_list(raw)? {
        match k {
            "URI" => uri = Some(unquote(v, k)?),
            "BYTERANGE" => byte_range = Some(ByteRange::parse(&unquote(v, k)?)?),
            _ => {}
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

fn parse_part(raw: &str) -> HlsFormatResult<PartialSegment> {
    let mut uri = None;
    let mut duration = None;
    let mut independent = false;
    let mut byte_range = None;
    let mut gap = false;

    for (k, v) in parse_attr_list(raw)? {
        match k {
            "URI" => uri = Some(unquote(v, k)?),
            "DURATION" => duration = Some(parse_f64(v, "DURATION")?),
            "INDEPENDENT" => independent = parse_yes_no(v, k)?,
            "BYTERANGE" => byte_range = Some(ByteRange::parse(&unquote(v, k)?)?),
            "GAP" => gap = parse_yes_no(v, k)?,
            _ => {}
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

fn parse_extinf(raw: &str) -> HlsFormatResult<(f64, Option<String>)> {
    let (dur_str, title) = match raw.split_once(',') {
        Some((d, t)) => {
            let trimmed = t.trim();
            (d.trim(), (!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        None => (raw.trim(), None),
    };
    Ok((parse_f64(dur_str, "#EXTINF")?, title))
}

fn parse_preload_hint(raw: &str) -> HlsFormatResult<PreloadHint> {
    let mut hint_type = None;
    let mut uri = None;
    let mut byte_range_start = None;
    let mut byte_range_length = None;

    for (k, v) in parse_attr_list(raw)? {
        match k {
            "TYPE" => hint_type = Some(PreloadHintType::parse(v)?),
            "URI" => uri = Some(unquote(v, k)?),
            "BYTERANGE-START" => byte_range_start = Some(parse_u64(v, "BYTERANGE-START")?),
            "BYTERANGE-LENGTH" => byte_range_length = Some(parse_u64(v, "BYTERANGE-LENGTH")?),
            _ => {}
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

fn parse_rendition_report(raw: &str) -> HlsFormatResult<RenditionReport> {
    let mut uri = None;
    let mut last_msn = None;
    let mut last_part = None;

    for (k, v) in parse_attr_list(raw)? {
        match k {
            "URI" => uri = Some(unquote(v, k)?),
            "LAST-MSN" => last_msn = Some(parse_u64(v, "LAST-MSN")?),
            "LAST-PART" => last_part = Some(parse_u32(v, "LAST-PART")?),
            _ => {}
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
