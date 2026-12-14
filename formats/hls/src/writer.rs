//! Deterministic RFC 8216bis M3U8 playlist serializer.

use std::fmt::Write;

use crate::{
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{InitMap, PartialSegment, PreloadHint, RenditionReport, ServerControl},
};

pub fn render_playlist(playlist: &HlsPlaylist) -> String {
    match playlist {
        HlsPlaylist::Master(master) => render_master_playlist(master),
        HlsPlaylist::Media(media) => render_media_playlist(media),
    }
}

pub fn render_master_playlist(master: &MasterPlaylist) -> String {
    let mut out = String::from("#EXTM3U\n");
    if let Some(version) = master.version {
        let _ = writeln!(out, "#EXT-X-VERSION:{version}");
    }
    if master.independent_segments {
        out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    }

    for media in &master.media {
        let _ = write!(
            out,
            "#EXT-X-MEDIA:TYPE={},GROUP-ID=\"{}\",NAME=\"{}\"",
            media.media_type.as_str(),
            media.group_id,
            media.name
        );
        if let Some(ref lang) = media.language {
            let _ = write!(out, ",LANGUAGE=\"{lang}\"");
        }
        if media.default {
            out.push_str(",DEFAULT=YES");
        }
        if media.autoselect {
            out.push_str(",AUTOSELECT=YES");
        }
        if let Some(ref uri) = media.uri {
            let _ = write!(out, ",URI=\"{uri}\"");
        }
        out.push('\n');
    }

    for variant in &master.variants {
        let _ = write!(out, "#EXT-X-STREAM-INF:BANDWIDTH={}", variant.bandwidth);
        if let Some(avg) = variant.average_bandwidth {
            let _ = write!(out, ",AVERAGE-BANDWIDTH={avg}");
        }
        if let Some(ref codecs) = variant.codecs {
            let _ = write!(out, ",CODECS=\"{codecs}\"");
        }
        if let Some(res) = variant.resolution {
            let _ = write!(out, ",RESOLUTION={res}");
        }
        if let Some(fps) = variant.frame_rate {
            let _ = write!(out, ",FRAME-RATE={}", format_duration(fps));
        }
        if let Some(ref audio) = variant.audio {
            let _ = write!(out, ",AUDIO=\"{audio}\"");
        }
        let _ = writeln!(out, "\n{}", variant.uri);
    }

    out
}

pub fn render_media_playlist(media: &MediaPlaylist) -> String {
    let mut out = String::from("#EXTM3U\n");
    if let Some(version) = media.version {
        let _ = writeln!(out, "#EXT-X-VERSION:{version}");
    }
    let _ = writeln!(out, "#EXT-X-TARGETDURATION:{}", media.target_duration);
    let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{}", media.media_sequence);
    if let Some(disc_seq) = media.discontinuity_sequence {
        let _ = writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{disc_seq}");
    }
    if let Some(kind) = media.playlist_type {
        let _ = writeln!(out, "#EXT-X-PLAYLIST-TYPE:{}", kind.as_str());
    }
    if media.independent_segments {
        out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    }
    if let Some(sc) = media.server_control {
        write_server_control(&mut out, sc);
    }
    if let Some(part_inf) = media.part_inf {
        let _ = writeln!(
            out,
            "#EXT-X-PART-INF:PART-TARGET={}",
            format_duration(part_inf.part_target)
        );
    }

    let mut active_map: Option<&InitMap> = None;
    if let Some(ref map) = media.init_map {
        write_init_map(&mut out, map);
        active_map = Some(map);
    }
    for seg in &media.segments {
        if let Some(ref map) = seg.init_map
            && active_map != Some(map)
        {
            write_init_map(&mut out, map);
            active_map = Some(map);
        }
        if seg.discontinuity {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
        if let Some(ref pdt) = seg.program_date_time {
            let _ = writeln!(out, "#EXT-X-PROGRAM-DATE-TIME:{pdt}");
        }
        for part in &seg.parts {
            write_part(&mut out, part);
        }
        if let Some(br) = seg.byte_range {
            let _ = writeln!(out, "#EXT-X-BYTERANGE:{br}");
        }
        let _ = write!(out, "#EXTINF:{},", format_duration(seg.duration));
        if let Some(ref title) = seg.title {
            out.push_str(title);
        }
        let _ = writeln!(out, "\n{}", seg.uri);
    }

    for part in &media.trailing_parts {
        write_part(&mut out, part);
    }
    for hint in &media.preload_hints {
        write_preload_hint(&mut out, hint);
    }
    for report in &media.rendition_reports {
        write_rendition_report(&mut out, report);
    }
    if media.end_list {
        out.push_str("#EXT-X-ENDLIST\n");
    }

    out
}

fn write_server_control(out: &mut String, sc: ServerControl) {
    out.push_str("#EXT-X-SERVER-CONTROL:");
    let mut first = true;
    if sc.can_block_reload {
        out.push_str("CAN-BLOCK-RELOAD=YES");
        first = false;
    }
    if let Some(phb) = sc.part_hold_back {
        if !first {
            out.push(',');
        }
        let _ = write!(out, "PART-HOLD-BACK={}", format_duration(phb));
        first = false;
    }
    if let Some(hb) = sc.hold_back {
        if !first {
            out.push(',');
        }
        let _ = write!(out, "HOLD-BACK={}", format_duration(hb));
        first = false;
    }
    if let Some(skip) = sc.can_skip_until {
        if !first {
            out.push(',');
        }
        let _ = write!(out, "CAN-SKIP-UNTIL={}", format_duration(skip));
    }
    out.push('\n');
}

fn write_init_map(out: &mut String, map: &InitMap) {
    let _ = write!(out, "#EXT-X-MAP:URI=\"{}\"", map.uri);
    if let Some(br) = map.byte_range {
        let _ = write!(out, ",BYTERANGE=\"{br}\"");
    }
    out.push('\n');
}

fn write_part(out: &mut String, part: &PartialSegment) {
    let _ = write!(
        out,
        "#EXT-X-PART:DURATION={},URI=\"{}\"",
        format_duration(part.duration),
        part.uri
    );
    if part.independent {
        out.push_str(",INDEPENDENT=YES");
    }
    if let Some(br) = part.byte_range {
        let _ = write!(out, ",BYTERANGE=\"{br}\"");
    }
    if part.gap {
        out.push_str(",GAP=YES");
    }
    out.push('\n');
}

fn write_preload_hint(out: &mut String, hint: &PreloadHint) {
    let _ = write!(
        out,
        "#EXT-X-PRELOAD-HINT:TYPE={},URI=\"{}\"",
        hint.hint_type.as_str(),
        hint.uri
    );
    if let Some(start) = hint.byte_range_start {
        let _ = write!(out, ",BYTERANGE-START={start}");
    }
    if let Some(len) = hint.byte_range_length {
        let _ = write!(out, ",BYTERANGE-LENGTH={len}");
    }
    out.push('\n');
}

fn write_rendition_report(out: &mut String, report: &RenditionReport) {
    let _ = write!(out, "#EXT-X-RENDITION-REPORT:URI=\"{}\"", report.uri);
    if let Some(msn) = report.last_msn {
        let _ = write!(out, ",LAST-MSN={msn}");
    }
    if let Some(part) = report.last_part {
        let _ = write!(out, ",LAST-PART={part}");
    }
    out.push('\n');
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
