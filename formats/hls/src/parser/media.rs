//! Media playlist state. Pending metadata belongs to the next URI, or to the
//! open LL-HLS tail when the playlist ends before another EXTINF.
use wire_codec::{TextCursor, TextInspect};

use super::{
    Line, Preamble, Record,
    attributes::{float, uint},
    duplicate_version_error, next_line, record_span, reject, unexpected_uri,
};
use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    playlist::{HlsPlaylist, MediaPlaylist},
    types::{
        ByteRange, InitMap, MediaSegment, PartInf, PartialSegment, PlaylistType, PreloadHint,
        RenditionReport, ServerControl, SkipInfo,
    },
};

pub(super) enum Tag<'a> {
    TargetDuration(&'a str),
    Sequence(&'a str),
    DiscontinuitySequence(&'a str),
    PlaylistType(&'a str),
    ServerControl,
    PartInf,
    Skip,
    Map,
    Discontinuity,
    Gap(Option<&'a str>),
    ProgramDateTime(&'a str),
    ByteRange(&'a str),
    Part,
    ExtInf(&'a str),
    PreloadHint,
    RenditionReport,
    EndList,
}

impl Tag<'_> {
    fn modifies_segment(&self) -> bool {
        matches!(
            self,
            Self::Map
                | Self::Discontinuity
                | Self::Gap(_)
                | Self::ProgramDateTime(_)
                | Self::ByteRange(_)
                | Self::Part
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Playlist,
    Segment,
}

#[derive(Default)]
struct PendingSegment {
    discontinuity: bool,
    gap: bool,
    init_map: Option<InitMap>,
    post_discontinuity_init_map: Option<InitMap>,
    program_date_time: Option<String>,
    byte_range: Option<ByteRange>,
    parts: Vec<PartialSegment>,
}

#[derive(Default)]
struct MediaBuilder {
    target_duration: Option<u64>,
    media_sequence: Option<u64>,
    next_sequence: u64,
    discontinuity_sequence: Option<u64>,
    playlist_type: Option<PlaylistType>,
    server_control: Option<ServerControl>,
    part_inf: Option<PartInf>,
    skip: Option<SkipInfo>,
    header_init_map: Option<InitMap>,
    segments: Vec<MediaSegment>,
    pending: PendingSegment,
    preload_hints: Vec<PreloadHint>,
    rendition_reports: Vec<RenditionReport>,
    end_list: bool,
}

pub(super) fn parse<'a>(
    c: &mut impl TextCursor<'a>,
    mut preamble: Preamble<'a>,
    mut next: Option<Line<'a>>,
) -> HlsFormatResult<MediaPlaylist> {
    let mut builder = MediaBuilder::default();
    // Hold borrowed lines from the first modifier through EXTINF. Shared
    // tags and comments interleaved with PART cannot split its owning scope.
    // SKIP closes header metadata before the first unskipped segment.
    let mut prefix = Vec::new();
    while let Some(line) = next {
        match line.record {
            Record::Media(Tag::ExtInf(value)) => {
                builder.segment(c, &mut preamble, &mut prefix, line.raw, value)?;
            }
            Record::Media(ref tag) if tag.modifies_segment() => prefix.push(line),
            Record::Media(Tag::Skip | Tag::Sequence(_) | Tag::DiscontinuitySequence(_))
            | Record::Master(_)
            | Record::Uri => {
                for previous in prefix.drain(..) {
                    builder.line(c, &mut preamble, previous, Owner::Playlist)?;
                }
                builder.line(c, &mut preamble, line, Owner::Playlist)?;
            }
            _ if prefix.is_empty() => builder.line(c, &mut preamble, line, Owner::Playlist)?,
            Record::Version(_)
            | Record::IndependentSegments
            | Record::Media(
                Tag::TargetDuration(_) | Tag::PlaylistType(_) | Tag::ServerControl | Tag::PartInf,
            ) if builder.header_map_allowed()
                && prefix
                    .iter()
                    .all(|l| matches!(l.record, Record::Media(Tag::Map) | Record::Comment)) =>
            {
                for previous in prefix.drain(..) {
                    builder.line(c, &mut preamble, previous, Owner::Playlist)?;
                }
                builder.line(c, &mut preamble, line, Owner::Playlist)?;
            }
            _ => prefix.push(line),
        }
        next = next_line(c);
    }
    for line in prefix {
        builder.line(c, &mut preamble, line, Owner::Playlist)?;
    }
    builder.finish(preamble)
}

impl MediaBuilder {
    fn line<'a>(
        &mut self,
        c: &mut impl TextCursor<'a>,
        preamble: &mut Preamble<'a>,
        Line { raw, record }: Line<'a>,
        owner: Owner,
    ) -> HlsFormatResult<()> {
        let f = MediaPlaylist::F;
        match record {
            Record::Comment => preamble.comment(c, raw),
            Record::IndependentSegments => {
                c.record_str(f.independent_segments, raw);
                preamble.independent_segments = true;
            }
            Record::Version(val) => {
                if preamble.version.is_some() {
                    return reject(c, HlsPlaylist::F.tag, raw, duplicate_version_error());
                }
                preamble.version = Some(uint(c, f.version, val, "#EXT-X-VERSION")?);
            }
            Record::Media(tag) => self.tag(c, raw, tag, owner)?,
            Record::Uri => return unexpected_uri(c, raw),
            Record::Master(_) => {
                return reject(
                    c,
                    HlsPlaylist::F.tag,
                    raw,
                    HlsFormatError::MixedPlaylistType,
                );
            }
        }
        Ok(())
    }

    fn tag<'a>(
        &mut self,
        c: &mut impl TextCursor<'a>,
        raw: &'a str,
        tag: Tag<'a>,
        owner: Owner,
    ) -> HlsFormatResult<()> {
        if matches!(
            tag,
            Tag::PreloadHint
                | Tag::RenditionReport
                | Tag::EndList
                | Tag::Skip
                | Tag::Part
                | Tag::ByteRange(_)
        ) && self.pending.byte_range.is_some()
        {
            return reject(
                c,
                HlsPlaylist::F.tag,
                raw,
                HlsFormatError::UnexpectedEof {
                    tag: "#EXT-X-BYTERANGE",
                },
            );
        }
        if matches!(
            tag,
            Tag::PreloadHint | Tag::RenditionReport | Tag::EndList | Tag::Skip
        ) && self.pending.gap
        {
            return reject(
                c,
                HlsPlaylist::F.tag,
                raw,
                HlsFormatError::UnexpectedEof { tag: "#EXT-X-GAP" },
            );
        }

        let f = MediaPlaylist::F;
        match tag {
            Tag::TargetDuration(value) => {
                if self.target_duration.is_some() {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-TARGETDURATION",
                            detail: "duplicate #EXT-X-TARGETDURATION tag in media playlist"
                                .to_owned(),
                        },
                    );
                }
                self.target_duration =
                    Some(uint(c, f.target_duration, value, "#EXT-X-TARGETDURATION")?)
            }
            Tag::Sequence(value) => {
                if self.media_sequence.is_some() || self.has_segment_or_modifier() {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-MEDIA-SEQUENCE",
                            detail: "#EXT-X-MEDIA-SEQUENCE must appear at most once and before any media segments, #EXT-X-PART, #EXT-X-DISCONTINUITY, or #EXT-X-SKIP".to_owned(),
                        },
                    );
                }
                self.next_sequence = uint(c, f.media_sequence, value, "#EXT-X-MEDIA-SEQUENCE")?;
                self.media_sequence = Some(self.next_sequence);
            }
            Tag::DiscontinuitySequence(value) => {
                if self.discontinuity_sequence.is_some() || self.has_segment_or_modifier() {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-DISCONTINUITY-SEQUENCE",
                            detail: "#EXT-X-DISCONTINUITY-SEQUENCE must appear at most once and before any media segments, #EXT-X-PART, #EXT-X-DISCONTINUITY, or #EXT-X-SKIP".to_owned(),
                        },
                    );
                }
                self.discontinuity_sequence = Some(uint(
                    c,
                    f.discontinuity_sequence,
                    value,
                    "#EXT-X-DISCONTINUITY-SEQUENCE",
                )?)
            }
            Tag::PlaylistType(value) => {
                if self.playlist_type.is_some() {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-PLAYLIST-TYPE",
                            detail: "duplicate #EXT-X-PLAYLIST-TYPE tag in media playlist"
                                .to_owned(),
                        },
                    );
                }
                self.playlist_type =
                    Some(c.try_map_str(f.playlist_type, value, PlaylistType::parse)?)
            }
            Tag::ServerControl => {
                if self.server_control.is_some() {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-SERVER-CONTROL",
                            detail: "duplicate #EXT-X-SERVER-CONTROL tag in media playlist"
                                .to_owned(),
                        },
                    );
                }
                self.server_control =
                    Some(c.scope_str(f.server_control, raw, ServerControl::decode_text)?)
            }
            Tag::PartInf => {
                if self.part_inf.is_some() {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-PART-INF",
                            detail: "duplicate #EXT-X-PART-INF tag in media playlist".to_owned(),
                        },
                    );
                }
                self.part_inf = Some(c.scope_str(f.part_inf, raw, PartInf::decode_text)?)
            }
            Tag::Skip => {
                if self.skip.is_some() {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-SKIP",
                            detail: "duplicate #EXT-X-SKIP tag in media playlist".to_owned(),
                        },
                    );
                }
                if !self.segments.is_empty()
                    || self.pending.discontinuity
                    || self.pending.gap
                    || !self.pending.parts.is_empty()
                    || self.pending.program_date_time.is_some()
                    || !self.preload_hints.is_empty()
                    || !self.rendition_reports.is_empty()
                    || self.end_list
                {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-SKIP",
                            detail:
                                "#EXT-X-SKIP must appear before media segments and segment tags"
                                    .to_owned(),
                        },
                    );
                }
                if let Some(map) = self.pending.init_map.take() {
                    self.header_init_map = Some(map);
                }
                let skip = c.scope_str(f.skip, raw, SkipInfo::decode_text)?;
                self.next_sequence = self
                    .next_sequence
                    .checked_add(skip.skipped_segments)
                    .ok_or_else(|| HlsFormatError::InvalidNumber {
                        context: "SKIPPED-SEGMENTS",
                        detail: "media sequence number overflow in #EXT-X-SKIP".to_owned(),
                    })?;
                self.skip = Some(skip);
            }
            Tag::ExtInf(_) => unreachable!("EXTINF opens the segment scope"),
            Tag::Map => {
                let is_header_map = owner == Owner::Playlist
                    && self.header_map_allowed()
                    && !self.pending.discontinuity;
                let field = if owner == Owner::Segment {
                    MediaSegment::F.init_map
                } else if is_header_map {
                    f.init_map
                } else {
                    f.trailing_init_map
                };
                let map = c.scope_str(field, raw, InitMap::decode_text)?;
                if is_header_map {
                    self.header_init_map = Some(map);
                } else if self.pending.discontinuity {
                    self.pending.post_discontinuity_init_map = Some(map);
                } else {
                    self.pending.init_map = Some(map);
                }
            }
            Tag::Discontinuity => {
                let field = if owner == Owner::Segment {
                    MediaSegment::F.discontinuity
                } else {
                    f.trailing_discontinuity
                };
                c.record_str(field, raw);
                self.pending.discontinuity = true;
            }
            Tag::Gap(Some(_)) => {
                return reject(
                    c,
                    HlsPlaylist::F.tag,
                    raw,
                    HlsFormatError::InvalidTag {
                        tag: "#EXT-X-GAP",
                        detail: "#EXT-X-GAP must not have attributes or arguments".to_owned(),
                    },
                );
            }
            Tag::Gap(None) => {
                if self.pending.gap {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidTag {
                            tag: "#EXT-X-GAP",
                            detail: "duplicate #EXT-X-GAP tag on media segment".to_owned(),
                        },
                    );
                }
                c.record_str(MediaSegment::F.gap, raw);
                self.pending.gap = true;
            }
            Tag::ProgramDateTime(value) => {
                self.pending.program_date_time = Some(
                    c.record_str(MediaSegment::F.program_date_time, value)
                        .to_owned(),
                );
            }
            Tag::ByteRange(value) => {
                self.pending.byte_range =
                    Some(c.scope_str(MediaSegment::F.byte_range, raw, |sc| {
                        ByteRange::decode_from_cursor(sc, value)
                    })?);
            }
            Tag::Part => {
                let field = if owner == Owner::Segment {
                    MediaSegment::F.parts
                } else {
                    f.trailing_parts
                };
                let part = c.scope_str_indexed(
                    field,
                    self.pending.parts.len() as u32,
                    raw,
                    PartialSegment::decode_text,
                )?;
                self.pending.parts.push(part);
            }
            Tag::PreloadHint => self.preload_hints.push(c.scope_str_indexed(
                f.preload_hints,
                self.preload_hints.len() as u32,
                raw,
                PreloadHint::decode_text,
            )?),
            Tag::RenditionReport => self.rendition_reports.push(c.scope_str_indexed(
                f.rendition_reports,
                self.rendition_reports.len() as u32,
                raw,
                RenditionReport::decode_text,
            )?),
            Tag::EndList => {
                c.record_str(f.end_list, raw);
                self.end_list = true;
            }
        }
        Ok(())
    }

    fn header_map_allowed(&self) -> bool {
        self.segments.is_empty() && self.skip.is_none()
    }

    fn has_segment_or_modifier(&self) -> bool {
        !self.segments.is_empty()
            || !self.pending.parts.is_empty()
            || self.pending.discontinuity
            || self.pending.gap
            || self.pending.byte_range.is_some()
            || self.pending.program_date_time.is_some()
            || self.skip.is_some()
    }

    fn segment<'a>(
        &mut self,
        c: &mut impl TextCursor<'a>,
        preamble: &mut Preamble<'a>,
        prefix: &mut Vec<Line<'a>>,
        extinf_line: &'a str,
        extinf_value: &'a str,
    ) -> HlsFormatResult<()> {
        // FFmpeg can place MAP, DISCONTINUITY, BYTERANGE, PROGRAM-DATE-TIME, and
        // comments between #EXTINF and its URI. Any other tag or EOF closes #EXTINF
        // without a URI and fails with UnexpectedEof { tag: "#EXTINF" }.
        let mut modifiers = Vec::new();
        let uri = loop {
            let Some(line) = next_line(c) else {
                break None;
            };
            match line.record {
                Record::Uri => break Some(line.raw),
                Record::Comment => modifiers.push(line),
                Record::Media(ref tag) if tag.modifies_segment() && !matches!(tag, Tag::Part) => {
                    modifiers.push(line)
                }
                _ => break None,
            }
        };

        let start = prefix.first().map_or(extinf_line, |line| line.raw);
        let end = uri
            .or_else(|| modifiers.last().map(|line| line.raw))
            .unwrap_or(extinf_line);
        let span = record_span(c, start, Some(end));
        let index = self.segments.len() as u32;
        let segment = c.scope_str_indexed(MediaPlaylist::F.segments, index, span, |sc| {
            for line in prefix.drain(..) {
                self.line(sc, preamble, line, Owner::Segment)?;
            }
            let sequence = self.next_sequence;
            let fields = MediaSegment::F;
            let (duration, title) = extinf_value.split_once(',').unwrap_or((extinf_value, ""));
            let duration = float(sc, fields.duration, duration.trim(), "#EXTINF")?;
            let title = title.trim();
            let title = (!title.is_empty()).then(|| sc.record_str(fields.title, title).to_owned());

            for line in modifiers {
                self.line(sc, preamble, line, Owner::Segment)?;
            }
            let uri = uri.ok_or(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })?;
            let uri = sc.record_str(fields.uri, uri).to_owned();
            self.next_sequence =
                sequence
                    .checked_add(1)
                    .ok_or_else(|| HlsFormatError::InvalidNumber {
                        context: "#EXT-X-MEDIA-SEQUENCE",
                        detail: "media sequence number overflow".to_owned(),
                    })?;
            let pending = std::mem::take(&mut self.pending);
            Ok::<_, HlsFormatError>(MediaSegment {
                sequence,
                duration,
                title,
                uri,
                byte_range: pending.byte_range,
                discontinuity: pending.discontinuity,
                gap: pending.gap,
                program_date_time: pending.program_date_time,
                init_map: pending.post_discontinuity_init_map.or(pending.init_map),
                parts: pending.parts,
            })
        })?;
        self.segments.push(segment);
        Ok(())
    }

    fn finish(self, preamble: Preamble<'_>) -> HlsFormatResult<MediaPlaylist> {
        if self.pending.byte_range.is_some() {
            return Err(HlsFormatError::UnexpectedEof {
                tag: "#EXT-X-BYTERANGE",
            });
        }
        if self.pending.gap {
            return Err(HlsFormatError::UnexpectedEof { tag: "#EXT-X-GAP" });
        }
        let target_duration = self
            .target_duration
            .ok_or_else(|| HlsFormatError::InvalidTag {
                tag: "#EXT-X-TARGETDURATION",
                detail: "media playlist missing #EXT-X-TARGETDURATION".to_owned(),
            })?;
        let (init_map, trailing_init_map) = if self.header_map_allowed() {
            (
                self.pending.init_map.or(self.header_init_map),
                self.pending.post_discontinuity_init_map,
            )
        } else {
            (
                self.header_init_map,
                self.pending
                    .post_discontinuity_init_map
                    .or(self.pending.init_map),
            )
        };
        Ok(MediaPlaylist {
            version: preamble.version,
            independent_segments: preamble.independent_segments,
            target_duration,
            media_sequence: self.media_sequence.unwrap_or_default(),
            discontinuity_sequence: self.discontinuity_sequence,
            playlist_type: self.playlist_type,
            server_control: self.server_control,
            part_inf: self.part_inf,
            skip: self.skip,
            init_map,
            segments: self.segments,
            trailing_init_map,
            trailing_discontinuity: self.pending.discontinuity,
            trailing_parts: self.pending.parts,
            preload_hints: self.preload_hints,
            rendition_reports: self.rendition_reports,
            end_list: self.end_list,
        })
    }
}
