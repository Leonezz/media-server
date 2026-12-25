//! Deterministic RFC 8216bis M3U8 playlist serializer.

use std::fmt::Write;

use crate::{
    errors::{HlsFormatError, HlsFormatResult, NumberError},
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{
        DateRange, EncryptionKey, InitMap, KeyMethod, MediaType, PartialSegment, PreloadHint,
        RenditionReport, ServerControl, SkipInfo, format_hex_iv_128, validate_hex_sequence,
    },
};

fn check_quoted_attr(name: &'static str, value: &str) -> HlsFormatResult<()> {
    if value.chars().any(|c| matches!(c, '"' | '\r' | '\n' | '\0')) {
        return Err(HlsFormatError::InvalidAttribute {
            name,
            detail: "quoted HLS attribute must not contain quotes or line breaks",
            byte_offset: None,
        });
    }
    Ok(())
}

fn check_non_empty_quoted_attr(name: &'static str, value: &str) -> HlsFormatResult<()> {
    check_quoted_attr(name, value)?;
    if value.trim().is_empty() {
        return Err(HlsFormatError::InvalidAttribute {
            name,
            detail: "quoted HLS attribute must not be empty",
            byte_offset: None,
        });
    }
    Ok(())
}

fn check_line_value(tag: &'static str, value: &str) -> HlsFormatResult<()> {
    if value.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err(HlsFormatError::InvalidTag {
            tag,
            detail: "HLS tag value or URI must not contain line breaks or NUL bytes",
            byte_offset: None,
        });
    }
    Ok(())
}

fn check_uri_line(tag: &'static str, value: &str) -> HlsFormatResult<()> {
    check_line_value(tag, value)?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(HlsFormatError::InvalidTag {
            tag,
            detail: "HLS URI line must not be empty or whitespace-only",
            byte_offset: None,
        });
    }
    if trimmed.starts_with('#') {
        return Err(HlsFormatError::InvalidTag {
            tag,
            detail: "HLS URI line must not start with `#`",
            byte_offset: None,
        });
    }
    Ok(())
}

fn check_non_negative_f64(context: &'static str, value: f64) -> HlsFormatResult<()> {
    if !value.is_finite() || (value.is_sign_negative() && value != 0.0) {
        return Err(HlsFormatError::number(context, NumberError::NonNegative));
    }
    Ok(())
}

fn check_positive_f64(context: &'static str, value: f64) -> HlsFormatResult<()> {
    if !value.is_finite() || value <= 0.0 {
        return Err(HlsFormatError::number(context, NumberError::Positive));
    }
    Ok(())
}

fn validate_encryption_key(tag: &'static str, key: &EncryptionKey) -> HlsFormatResult<()> {
    if key.method == KeyMethod::None {
        if tag == "#EXT-X-SESSION-KEY" {
            return Err(HlsFormatError::InvalidAttribute {
                name: "METHOD",
                detail: "#EXT-X-SESSION-KEY METHOD must not be NONE",
                byte_offset: None,
            });
        }
        if key.uri.is_some()
            || key.iv.is_some()
            || key.keyformat.is_some()
            || key.keyformat_versions.is_some()
        {
            return Err(HlsFormatError::InvalidAttribute {
                name: "METHOD",
                detail: "METHOD=NONE must not carry URI, IV, KEYFORMAT, or KEYFORMATVERSIONS",
                byte_offset: None,
            });
        }
        return Ok(());
    }
    let Some(ref uri) = key.uri else {
        return Err(HlsFormatError::MissingAttribute { tag, name: "URI" });
    };
    check_non_empty_quoted_attr("URI", uri)?;
    if let Some(ref kf) = key.keyformat {
        check_non_empty_quoted_attr("KEYFORMAT", kf)?;
    }
    if let Some(ref kfv) = key.keyformat_versions {
        check_non_empty_quoted_attr("KEYFORMATVERSIONS", kfv)?;
    }
    Ok(())
}

fn validate_date_range(dr: &DateRange) -> HlsFormatResult<()> {
    check_non_empty_quoted_attr("ID", &dr.id)?;
    if let Some(ref class) = dr.class {
        check_non_empty_quoted_attr("CLASS", class)?;
    }
    check_non_empty_quoted_attr("START-DATE", &dr.start_date)?;
    if let Some(ref end_date) = dr.end_date {
        check_non_empty_quoted_attr("END-DATE", end_date)?;
    }
    if let Some(dur) = dr.duration {
        check_non_negative_f64("DURATION", dur)?;
    }
    if let Some(pd) = dr.planned_duration {
        check_non_negative_f64("PLANNED-DURATION", pd)?;
    }
    if let Some(ref cmd) = dr.scte35_cmd {
        validate_hex_sequence("SCTE35-CMD", cmd)?;
    }
    if let Some(ref out) = dr.scte35_out {
        validate_hex_sequence("SCTE35-OUT", out)?;
    }
    if let Some(ref inn) = dr.scte35_in {
        validate_hex_sequence("SCTE35-IN", inn)?;
    }
    if dr.end_on_next && dr.class.is_none() {
        return Err(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-DATERANGE",
            name: "CLASS",
        });
    }
    for (name, value) in &dr.client_attributes {
        if !name.starts_with("X-")
            || !name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(HlsFormatError::InvalidAttribute {
                name: "X-*",
                detail: "client attribute name must start with X-",
                byte_offset: None,
            });
        }
        check_line_value("#EXT-X-DATERANGE", value)?;
    }
    Ok(())
}

/// Reject control characters (`\r`, `\n`, `\0`), unescaped quotes (`"`), empty URIs/names, or invalid floats.
pub(crate) fn validate_master_playlist(master: &MasterPlaylist) -> HlsFormatResult<()> {
    for key in &master.session_keys {
        validate_encryption_key("#EXT-X-SESSION-KEY", key)?;
    }
    for media in &master.media {
        check_non_empty_quoted_attr("GROUP-ID", &media.group_id)?;
        check_non_empty_quoted_attr("NAME", &media.name)?;
        if let Some(ref lang) = media.language {
            check_quoted_attr("LANGUAGE", lang)?;
        }
        if let Some(ref chars) = media.characteristics {
            check_quoted_attr("CHARACTERISTICS", chars)?;
        }
        if let Some(ref channels) = media.channels {
            check_quoted_attr("CHANNELS", channels)?;
            crate::parser::validate_channels(channels)?;
        }
        if let Some(ref uri) = media.uri {
            check_non_empty_quoted_attr("URI", uri)?;
        }
    }
    for variant in &master.variants {
        if let Some(ref codecs) = variant.codecs {
            check_quoted_attr("CODECS", codecs)?;
        }
        if let Some(fps) = variant.frame_rate {
            check_positive_f64("FRAME-RATE", fps)?;
        }
        if let Some(ref audio) = variant.audio {
            check_quoted_attr("AUDIO", audio)?;
        }
        if let Some(ref subtitles) = variant.subtitles {
            check_quoted_attr("SUBTITLES", subtitles)?;
            if !master
                .media
                .iter()
                .any(|m| m.media_type == MediaType::Subtitles && m.group_id == *subtitles)
            {
                return Err(HlsFormatError::InvalidAttribute {
                    name: "SUBTITLES",
                    detail: "SUBTITLES group does not match any EXT-X-MEDIA TYPE=SUBTITLES GROUP-ID",
                    byte_offset: None,
                });
            }
        }
        check_uri_line("#EXT-X-STREAM-INF", &variant.uri)?;
    }
    Ok(())
}

/// Reject control characters (`\r`, `\n`, `\0`), unescaped quotes (`"`), empty URIs, or invalid floats.
pub(crate) fn validate_media_playlist(media: &MediaPlaylist) -> HlsFormatResult<()> {
    if let Some(sc) = media.server_control {
        if let Some(phb) = sc.part_hold_back {
            check_non_negative_f64("PART-HOLD-BACK", phb)?;
        }
        if let Some(hb) = sc.hold_back {
            check_non_negative_f64("HOLD-BACK", hb)?;
        }
        if let Some(skip_until) = sc.can_skip_until {
            check_non_negative_f64("CAN-SKIP-UNTIL", skip_until)?;
        }
    }
    if let Some(part_inf) = media.part_inf {
        check_positive_f64("PART-TARGET", part_inf.part_target)?;
    }
    if let Some(ref skip_info) = media.skip
        && let Some(ref dateranges) = skip_info.recently_removed_dateranges
    {
        check_quoted_attr("RECENTLY-REMOVED-DATERANGES", dateranges)?;
    }
    if let Some(ref map) = media.init_map {
        check_non_empty_quoted_attr("URI", &map.uri)?;
    }
    for dr in &media.date_ranges {
        validate_date_range(dr)?;
    }
    for seg in &media.segments {
        check_non_negative_f64("#EXTINF", seg.duration)?;
        for key in &seg.keys {
            validate_encryption_key("#EXT-X-KEY", key)?;
        }
        if let Some(ref map) = seg.init_map {
            check_non_empty_quoted_attr("URI", &map.uri)?;
        }
        if let Some(ref pdt) = seg.program_date_time {
            check_line_value("#EXT-X-PROGRAM-DATE-TIME", pdt)?;
        }
        for part in &seg.parts {
            check_non_negative_f64("DURATION", part.duration)?;
            check_non_empty_quoted_attr("URI", &part.uri)?;
        }
        if let Some(ref title) = seg.title {
            check_line_value("#EXTINF", title)?;
        }
        check_uri_line("#EXTINF", &seg.uri)?;
    }
    for key in &media.trailing_keys {
        validate_encryption_key("#EXT-X-KEY", key)?;
    }
    if let Some(ref map) = media.trailing_init_map {
        check_non_empty_quoted_attr("URI", &map.uri)?;
    }
    for part in &media.trailing_parts {
        check_non_negative_f64("DURATION", part.duration)?;
        check_non_empty_quoted_attr("URI", &part.uri)?;
    }
    for hint in &media.preload_hints {
        check_non_empty_quoted_attr("URI", &hint.uri)?;
    }
    for report in &media.rendition_reports {
        check_non_empty_quoted_attr("URI", &report.uri)?;
    }
    Ok(())
}

fn write_sanitized_quoted<W: Write>(
    out: &mut W,
    val: &str,
    escape_uri: bool,
    require_non_empty: bool,
) -> std::fmt::Result {
    out.write_char('"')?;
    let mut wrote_non_ws = false;
    for ch in val.chars() {
        match ch {
            '\r' | '\n' | '\0' => {}
            '"' if escape_uri => {
                out.write_str("%22")?;
                wrote_non_ws = true;
            }
            '"' => {
                out.write_char('\'')?;
                wrote_non_ws = true;
            }
            c => {
                if !c.is_whitespace() {
                    wrote_non_ws = true;
                }
                out.write_char(c)?;
            }
        }
    }
    if require_non_empty && !wrote_non_ws {
        out.write_char('_')?;
    }
    out.write_char('"')
}

fn write_sanitized_line_str<W: Write>(out: &mut W, val: &str) -> std::fmt::Result {
    for ch in val.chars() {
        if !matches!(ch, '\r' | '\n' | '\0') {
            out.write_char(ch)?;
        }
    }
    Ok(())
}

fn write_sanitized_uri_line<W: Write>(out: &mut W, val: &str) -> std::fmt::Result {
    let cleaned: String = val
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        out.write_char('_')
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        out.write_str("%23")?;
        out.write_str(rest)
    } else {
        out.write_str(trimmed)
    }
}

pub fn render_playlist(playlist: &HlsPlaylist) -> String {
    let mut out = String::new();
    let _ = write_playlist(&mut out, playlist);
    out
}

pub fn write_playlist<W: Write>(out: &mut W, playlist: &HlsPlaylist) -> std::fmt::Result {
    match playlist {
        HlsPlaylist::Master(master) => write_master_playlist(out, master),
        HlsPlaylist::Media(media) => write_media_playlist(out, media),
    }
}

pub fn render_master_playlist(master: &MasterPlaylist) -> String {
    let mut out = String::new();
    let _ = write_master_playlist(&mut out, master);
    out
}

pub fn write_master_playlist<W: Write>(out: &mut W, master: &MasterPlaylist) -> std::fmt::Result {
    out.write_str("#EXTM3U\n")?;
    if let Some(version) = master.version {
        writeln!(out, "#EXT-X-VERSION:{version}")?;
    }
    if master.independent_segments {
        out.write_str("#EXT-X-INDEPENDENT-SEGMENTS\n")?;
    }
    for key in &master.session_keys {
        write_encryption_key(out, "#EXT-X-SESSION-KEY", key)?;
    }

    for media in &master.media {
        write!(
            out,
            "#EXT-X-MEDIA:TYPE={},GROUP-ID=",
            media.media_type.as_str()
        )?;
        write_sanitized_quoted(out, &media.group_id, false, true)?;
        out.write_str(",NAME=")?;
        write_sanitized_quoted(out, &media.name, false, true)?;
        if let Some(ref lang) = media.language {
            out.write_str(",LANGUAGE=")?;
            write_sanitized_quoted(out, lang, false, false)?;
        }
        if media.default {
            out.write_str(",DEFAULT=YES")?;
        }
        if media.autoselect {
            out.write_str(",AUTOSELECT=YES")?;
        }
        if media.forced {
            out.write_str(",FORCED=YES")?;
        }
        if let Some(ref chars) = media.characteristics {
            out.write_str(",CHARACTERISTICS=")?;
            write_sanitized_quoted(out, chars, false, false)?;
        }
        if let Some(ref channels) = media.channels {
            out.write_str(",CHANNELS=")?;
            write_sanitized_quoted(out, channels, false, true)?;
        }
        if let Some(ref uri) = media.uri {
            out.write_str(",URI=")?;
            write_sanitized_quoted(out, uri, true, true)?;
        }
        out.write_char('\n')?;
    }

    for variant in &master.variants {
        write!(out, "#EXT-X-STREAM-INF:BANDWIDTH={}", variant.bandwidth)?;
        if let Some(avg) = variant.average_bandwidth {
            write!(out, ",AVERAGE-BANDWIDTH={avg}")?;
        }
        if let Some(ref codecs) = variant.codecs {
            out.write_str(",CODECS=")?;
            write_sanitized_quoted(out, codecs, false, false)?;
        }
        if let Some(res) = variant.resolution {
            write!(out, ",RESOLUTION={res}")?;
        }
        if let Some(fps) = variant.frame_rate {
            write!(out, ",FRAME-RATE={}", format_duration(fps.max(0.000_001)))?;
        }
        if let Some(ref audio) = variant.audio {
            out.write_str(",AUDIO=")?;
            write_sanitized_quoted(out, audio, false, false)?;
        }
        if let Some(ref subtitles) = variant.subtitles {
            out.write_str(",SUBTITLES=")?;
            write_sanitized_quoted(out, subtitles, false, false)?;
        }
        out.write_char('\n')?;
        write_sanitized_uri_line(out, &variant.uri)?;
        out.write_char('\n')?;
    }

    Ok(())
}

pub fn render_media_playlist(media: &MediaPlaylist) -> String {
    let mut out = String::new();
    let _ = write_media_playlist(&mut out, media);
    out
}

pub fn write_media_playlist<W: Write>(out: &mut W, media: &MediaPlaylist) -> std::fmt::Result {
    out.write_str("#EXTM3U\n")?;
    if let Some(version) = media.version {
        writeln!(out, "#EXT-X-VERSION:{version}")?;
    }
    writeln!(out, "#EXT-X-TARGETDURATION:{}", media.target_duration)?;
    writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{}", media.media_sequence)?;
    if let Some(disc_seq) = media.discontinuity_sequence {
        writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{disc_seq}")?;
    }
    if let Some(kind) = media.playlist_type {
        writeln!(out, "#EXT-X-PLAYLIST-TYPE:{}", kind.as_str())?;
    }
    if media.independent_segments {
        out.write_str("#EXT-X-INDEPENDENT-SEGMENTS\n")?;
    }
    if let Some(sc) = media.server_control {
        write_server_control(out, sc)?;
    }
    if let Some(part_inf) = media.part_inf {
        writeln!(
            out,
            "#EXT-X-PART-INF:PART-TARGET={}",
            format_duration(part_inf.part_target.max(0.000_001))
        )?;
    }
    if let Some(ref map) = media.init_map {
        write_init_map(out, map)?;
    }
    if let Some(ref skip_info) = media.skip {
        write_skip_info(out, skip_info)?;
    }
    for dr in &media.date_ranges {
        write_date_range(out, dr)?;
    }

    let mut active_map: Option<&InitMap> = if media.skip.is_some() {
        None
    } else {
        media.init_map.as_ref()
    };
    for seg in &media.segments {
        if seg.discontinuity {
            out.write_str("#EXT-X-DISCONTINUITY\n")?;
            active_map = None;
        }
        if let Some(ref map) = seg.init_map
            && active_map != Some(map)
        {
            write_init_map(out, map)?;
            active_map = Some(map);
        }
        for key in &seg.keys {
            write_encryption_key(out, "#EXT-X-KEY", key)?;
        }
        if let Some(ref pdt) = seg.program_date_time {
            out.write_str("#EXT-X-PROGRAM-DATE-TIME:")?;
            write_sanitized_line_str(out, pdt)?;
            out.write_char('\n')?;
        }
        for part in &seg.parts {
            write_part(out, part)?;
        }
        if seg.gap {
            out.write_str("#EXT-X-GAP\n")?;
        }
        if let Some(br) = seg.byte_range {
            writeln!(out, "#EXT-X-BYTERANGE:{br}")?;
        }
        write!(out, "#EXTINF:{},", format_duration(seg.duration))?;
        if let Some(ref title) = seg.title {
            write_sanitized_line_str(out, title)?;
        }
        out.write_char('\n')?;
        write_sanitized_uri_line(out, &seg.uri)?;
        out.write_char('\n')?;
    }

    if media.trailing_discontinuity {
        out.write_str("#EXT-X-DISCONTINUITY\n")?;
    }
    if let Some(ref map) = media.trailing_init_map {
        write_init_map(out, map)?;
    }
    for key in &media.trailing_keys {
        write_encryption_key(out, "#EXT-X-KEY", key)?;
    }
    for part in &media.trailing_parts {
        write_part(out, part)?;
    }
    for hint in &media.preload_hints {
        write_preload_hint(out, hint)?;
    }
    for report in &media.rendition_reports {
        write_rendition_report(out, report)?;
    }
    if media.end_list {
        out.write_str("#EXT-X-ENDLIST\n")?;
    }

    Ok(())
}

fn write_server_control<W: Write>(out: &mut W, sc: ServerControl) -> std::fmt::Result {
    out.write_str("#EXT-X-SERVER-CONTROL:")?;
    let mut first = true;
    if sc.can_block_reload {
        out.write_str("CAN-BLOCK-RELOAD=YES")?;
        first = false;
    } else if sc.part_hold_back.is_none() && sc.hold_back.is_none() && sc.can_skip_until.is_none() {
        out.write_str("CAN-BLOCK-RELOAD=NO")?;
        first = false;
    }
    if let Some(phb) = sc.part_hold_back {
        if !first {
            out.write_char(',')?;
        }
        write!(out, "PART-HOLD-BACK={}", format_duration(phb))?;
        first = false;
    }
    if let Some(hb) = sc.hold_back {
        if !first {
            out.write_char(',')?;
        }
        write!(out, "HOLD-BACK={}", format_duration(hb))?;
        first = false;
    }
    if let Some(skip) = sc.can_skip_until {
        if !first {
            out.write_char(',')?;
        }
        write!(out, "CAN-SKIP-UNTIL={}", format_duration(skip))?;
    }
    out.write_char('\n')
}

fn write_skip_info<W: Write>(out: &mut W, skip: &SkipInfo) -> std::fmt::Result {
    write!(
        out,
        "#EXT-X-SKIP:SKIPPED-SEGMENTS={}",
        skip.skipped_segments
    )?;
    if let Some(ref dr) = skip.recently_removed_dateranges {
        out.write_str(",RECENTLY-REMOVED-DATERANGES=")?;
        write_sanitized_quoted(out, dr, false, false)?;
    }
    out.write_char('\n')
}

fn write_encryption_key<W: Write>(
    out: &mut W,
    tag: &'static str,
    key: &EncryptionKey,
) -> std::fmt::Result {
    write!(out, "{tag}:METHOD={}", key.method.as_str())?;
    if let Some(ref uri) = key.uri {
        out.write_str(",URI=")?;
        write_sanitized_quoted(out, uri, true, true)?;
    }
    if let Some(ref iv) = key.iv {
        write!(out, ",IV={}", format_hex_iv_128(iv))?;
    }
    if let Some(ref kf) = key.keyformat {
        out.write_str(",KEYFORMAT=")?;
        write_sanitized_quoted(out, kf, false, true)?;
    }
    if let Some(ref kfv) = key.keyformat_versions {
        out.write_str(",KEYFORMATVERSIONS=")?;
        write_sanitized_quoted(out, kfv, false, true)?;
    }
    out.write_char('\n')
}

fn write_date_range<W: Write>(out: &mut W, dr: &DateRange) -> std::fmt::Result {
    out.write_str("#EXT-X-DATERANGE:ID=")?;
    write_sanitized_quoted(out, &dr.id, false, true)?;
    if let Some(ref class) = dr.class {
        out.write_str(",CLASS=")?;
        write_sanitized_quoted(out, class, false, true)?;
    }
    out.write_str(",START-DATE=")?;
    write_sanitized_quoted(out, &dr.start_date, false, true)?;
    if let Some(ref end_date) = dr.end_date {
        out.write_str(",END-DATE=")?;
        write_sanitized_quoted(out, end_date, false, true)?;
    }
    if let Some(dur) = dr.duration {
        write!(out, ",DURATION={}", format_duration(dur))?;
    }
    if let Some(pd) = dr.planned_duration {
        write!(out, ",PLANNED-DURATION={}", format_duration(pd))?;
    }
    if let Some(ref cmd) = dr.scte35_cmd {
        out.write_str(",SCTE35-CMD=")?;
        write_sanitized_line_str(out, cmd)?;
    }
    if let Some(ref scte_out) = dr.scte35_out {
        out.write_str(",SCTE35-OUT=")?;
        write_sanitized_line_str(out, scte_out)?;
    }
    if let Some(ref scte_in) = dr.scte35_in {
        out.write_str(",SCTE35-IN=")?;
        write_sanitized_line_str(out, scte_in)?;
    }
    if dr.end_on_next {
        out.write_str(",END-ON-NEXT=YES")?;
    }
    for (name, val) in &dr.client_attributes {
        write!(out, ",{name}=")?;
        write_sanitized_line_str(out, val)?;
    }
    out.write_char('\n')
}

fn write_init_map<W: Write>(out: &mut W, map: &InitMap) -> std::fmt::Result {
    out.write_str("#EXT-X-MAP:URI=")?;
    write_sanitized_quoted(out, &map.uri, true, true)?;
    if let Some(br) = map.byte_range {
        write!(out, ",BYTERANGE=\"{br}\"")?;
    }
    out.write_char('\n')
}

fn write_part<W: Write>(out: &mut W, part: &PartialSegment) -> std::fmt::Result {
    write!(
        out,
        "#EXT-X-PART:DURATION={},URI=",
        format_duration(part.duration),
    )?;
    write_sanitized_quoted(out, &part.uri, true, true)?;
    if part.independent {
        out.write_str(",INDEPENDENT=YES")?;
    }
    if let Some(br) = part.byte_range {
        write!(out, ",BYTERANGE=\"{br}\"")?;
    }
    if part.gap {
        out.write_str(",GAP=YES")?;
    }
    out.write_char('\n')
}

fn write_preload_hint<W: Write>(out: &mut W, hint: &PreloadHint) -> std::fmt::Result {
    write!(
        out,
        "#EXT-X-PRELOAD-HINT:TYPE={},URI=",
        hint.hint_type.as_str(),
    )?;
    write_sanitized_quoted(out, &hint.uri, true, true)?;
    if let Some(start) = hint.byte_range_start {
        write!(out, ",BYTERANGE-START={start}")?;
    }
    if let Some(len) = hint.byte_range_length {
        write!(out, ",BYTERANGE-LENGTH={len}")?;
    }
    out.write_char('\n')
}

fn write_rendition_report<W: Write>(out: &mut W, report: &RenditionReport) -> std::fmt::Result {
    out.write_str("#EXT-X-RENDITION-REPORT:URI=")?;
    write_sanitized_quoted(out, &report.uri, true, true)?;
    if let Some(msn) = report.last_msn {
        write!(out, ",LAST-MSN={msn}")?;
    }
    if let Some(part) = report.last_part {
        write!(out, ",LAST-PART={part}")?;
    }
    out.write_char('\n')
}

fn format_duration(val: f64) -> String {
    let safe = if val.is_finite() && val > 0.0 {
        val
    } else {
        0.0
    };
    let formatted = format!("{safe:.6}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || !trimmed.contains('.') {
        format!("{trimmed}.0")
    } else {
        trimmed.to_owned()
    }
}
