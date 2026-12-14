//! Deterministic RFC 8216bis M3U8 playlist serializer.

use std::fmt::Write;

use crate::{
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{InitMap, PartialSegment, PreloadHint, RenditionReport, ServerControl},
};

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

    for media in &master.media {
        write!(
            out,
            "#EXT-X-MEDIA:TYPE={},GROUP-ID=\"{}\",NAME=\"{}\"",
            media.media_type.as_str(),
            media.group_id,
            media.name
        )?;
        if let Some(ref lang) = media.language {
            write!(out, ",LANGUAGE=\"{lang}\"")?;
        }
        if media.default {
            out.write_str(",DEFAULT=YES")?;
        }
        if media.autoselect {
            out.write_str(",AUTOSELECT=YES")?;
        }
        if let Some(ref uri) = media.uri {
            write!(out, ",URI=\"{uri}\"")?;
        }
        out.write_char('\n')?;
    }

    for variant in &master.variants {
        write!(out, "#EXT-X-STREAM-INF:BANDWIDTH={}", variant.bandwidth)?;
        if let Some(avg) = variant.average_bandwidth {
            write!(out, ",AVERAGE-BANDWIDTH={avg}")?;
        }
        if let Some(ref codecs) = variant.codecs {
            write!(out, ",CODECS=\"{codecs}\"")?;
        }
        if let Some(res) = variant.resolution {
            write!(out, ",RESOLUTION={res}")?;
        }
        if let Some(fps) = variant.frame_rate {
            write!(out, ",FRAME-RATE={}", format_duration(fps))?;
        }
        if let Some(ref audio) = variant.audio {
            write!(out, ",AUDIO=\"{audio}\"")?;
        }
        writeln!(out, "\n{}", variant.uri)?;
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
            format_duration(part_inf.part_target)
        )?;
    }

    let mut active_map: Option<&InitMap> = None;
    if let Some(ref map) = media.init_map {
        write_init_map(out, map)?;
        active_map = Some(map);
    }
    for seg in &media.segments {
        if let Some(ref map) = seg.init_map
            && active_map != Some(map)
        {
            write_init_map(out, map)?;
            active_map = Some(map);
        }
        if seg.discontinuity {
            out.write_str("#EXT-X-DISCONTINUITY\n")?;
        }
        if let Some(ref pdt) = seg.program_date_time {
            writeln!(out, "#EXT-X-PROGRAM-DATE-TIME:{pdt}")?;
        }
        for part in &seg.parts {
            write_part(out, part)?;
        }
        if let Some(br) = seg.byte_range {
            writeln!(out, "#EXT-X-BYTERANGE:{br}")?;
        }
        write!(out, "#EXTINF:{},", format_duration(seg.duration))?;
        if let Some(ref title) = seg.title {
            out.write_str(title)?;
        }
        writeln!(out, "\n{}", seg.uri)?;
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

fn write_init_map<W: Write>(out: &mut W, map: &InitMap) -> std::fmt::Result {
    write!(out, "#EXT-X-MAP:URI=\"{}\"", map.uri)?;
    if let Some(br) = map.byte_range {
        write!(out, ",BYTERANGE=\"{br}\"")?;
    }
    out.write_char('\n')
}

fn write_part<W: Write>(out: &mut W, part: &PartialSegment) -> std::fmt::Result {
    write!(
        out,
        "#EXT-X-PART:DURATION={},URI=\"{}\"",
        format_duration(part.duration),
        part.uri
    )?;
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
        "#EXT-X-PRELOAD-HINT:TYPE={},URI=\"{}\"",
        hint.hint_type.as_str(),
        hint.uri
    )?;
    if let Some(start) = hint.byte_range_start {
        write!(out, ",BYTERANGE-START={start}")?;
    }
    if let Some(len) = hint.byte_range_length {
        write!(out, ",BYTERANGE-LENGTH={len}")?;
    }
    out.write_char('\n')
}

fn write_rendition_report<W: Write>(out: &mut W, report: &RenditionReport) -> std::fmt::Result {
    write!(out, "#EXT-X-RENDITION-REPORT:URI=\"{}\"", report.uri)?;
    if let Some(msn) = report.last_msn {
        write!(out, ",LAST-MSN={msn}")?;
    }
    if let Some(part) = report.last_part {
        write!(out, ",LAST-PART={part}")?;
    }
    out.write_char('\n')
}

fn format_duration(val: f64) -> String {
    let formatted = format!("{val:.6}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || !trimmed.contains('.') {
        format!("{trimmed}.0")
    } else {
        trimmed.to_owned()
    }
}
