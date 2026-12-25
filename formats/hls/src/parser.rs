//! RFC 8216bis playlist dispatch. Plain and inspected parsing share one line cursor.
mod attributes;
mod master;
mod media;
mod tags;

pub(crate) use attributes::{uint, validate_channels};
use wire_codec::{FieldSpec, TextCursor, TextInspect};

use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
};

/// Parse an M3U8 playlist on the production path.
pub fn parse_playlist(input: &str) -> HlsFormatResult<HlsPlaylist> {
    HlsPlaylist::parse_text(input)
}

enum PreambleItem<'a> {
    Version(&'a str),
    IndependentSegments(&'a str),
    Comment(&'a str),
}

/// Shared tags can appear before the first tag that selects a playlist kind.
/// Their syntax-tree nodes are flushed once the owning model (`MasterPlaylist` vs
/// `MediaPlaylist`) is known so every node points to its real model descriptor.
#[derive(Default)]
struct Preamble<'a> {
    version: Option<u8>,
    independent_segments: bool,
    comments: u32,
    deferred: Vec<PreambleItem<'a>>,
}

enum Record<'a> {
    Version(&'a str),
    IndependentSegments,
    Comment,
    Master(master::Tag<'a>),
    Media(media::Tag<'a>),
    Uri,
}

struct Line<'a> {
    raw: &'a str,
    record: Record<'a>,
}

/// Select a single owner for the body. A header-only playlist is an empty master.
pub fn decode_playlist_cursor<'a, C: TextCursor<'a>>(c: &mut C) -> HlsFormatResult<HlsPlaylist> {
    let first = c
        .next_non_empty_trimmed_line()
        .ok_or(HlsFormatError::MissingHeader)?;
    let first = first.strip_prefix('\u{feff}').unwrap_or(first);
    c.try_map_str(HlsPlaylist::F.header, first, |s| {
        (s == "#EXTM3U")
            .then_some(s)
            .ok_or(HlsFormatError::MissingHeader)
    })?;

    let mut preamble = Preamble::default();
    let first = preamble.scan(c)?;
    match first {
        Some(Line {
            record: Record::Media(_),
            ..
        }) => {
            preamble.flush(
                c,
                MediaPlaylist::F.version,
                MediaPlaylist::F.independent_segments,
            );
            media::parse(c, preamble, first).map(HlsPlaylist::Media)
        }
        _ => {
            preamble.flush(
                c,
                MasterPlaylist::F.version,
                MasterPlaylist::F.independent_segments,
            );
            master::parse(c, preamble, first).map(HlsPlaylist::Master)
        }
    }
}

fn singleton<'a>(
    c: &mut impl TextCursor<'a>,
    raw: &'a str,
    tag: &'static str,
    seen: bool,
) -> HlsFormatResult<()> {
    if !seen {
        return Ok(());
    }
    reject(
        c,
        HlsPlaylist::F.tag,
        raw,
        HlsFormatError::InvalidTag {
            tag,
            detail: "duplicate tag in playlist",
            byte_offset: None,
        },
    )
}

fn next_line<'a>(c: &mut impl TextCursor<'a>) -> Option<Line<'a>> {
    c.next_non_empty_trimmed_line().map(classify_line)
}

fn classify_line<'a>(raw: &'a str) -> Line<'a> {
    use master::Tag as Master;
    use media::Tag as Media;

    let record = match raw {
        "#EXT-X-INDEPENDENT-SEGMENTS" => Record::IndependentSegments,
        "#EXT-X-ENDLIST" => Record::Media(Media::EndList),
        "#EXT-X-DISCONTINUITY" => Record::Media(Media::Discontinuity),
        "#EXT-X-GAP" => Record::Media(Media::Gap(None)),
        _ if !raw.starts_with('#') => Record::Uri,
        _ => match raw.split_once(':') {
            Some(("#EXT-X-VERSION", value)) => Record::Version(value.trim()),
            Some(("#EXT-X-SESSION-KEY", _)) => Record::Master(Master::SessionKey),
            Some(("#EXT-X-MEDIA", _)) => Record::Master(Master::Rendition),
            Some(("#EXT-X-STREAM-INF", attrs)) => Record::Master(Master::Variant(attrs)),
            Some(("#EXT-X-TARGETDURATION", value)) => {
                Record::Media(Media::TargetDuration(value.trim()))
            }
            Some(("#EXT-X-MEDIA-SEQUENCE", value)) => Record::Media(Media::Sequence(value.trim())),
            Some(("#EXT-X-DISCONTINUITY-SEQUENCE", value)) => {
                Record::Media(Media::DiscontinuitySequence(value.trim()))
            }
            Some(("#EXT-X-PLAYLIST-TYPE", value)) => {
                Record::Media(Media::PlaylistType(value.trim()))
            }
            Some(("#EXT-X-SERVER-CONTROL", _)) => Record::Media(Media::ServerControl),
            Some(("#EXT-X-PART-INF", _)) => Record::Media(Media::PartInf),
            Some(("#EXT-X-SKIP", _)) => Record::Media(Media::Skip),
            Some(("#EXT-X-KEY", _)) => Record::Media(Media::Key),
            Some(("#EXT-X-DATERANGE", _)) => Record::Media(Media::DateRange),
            Some(("#EXT-X-MAP", _)) => Record::Media(Media::Map),
            Some(("#EXT-X-GAP", value)) => Record::Media(Media::Gap(Some(value))),
            Some(("#EXT-X-PROGRAM-DATE-TIME", value)) => {
                Record::Media(Media::ProgramDateTime(value.trim()))
            }
            Some(("#EXT-X-BYTERANGE", value)) => Record::Media(Media::ByteRange(value.trim())),
            Some(("#EXT-X-PART", _)) => Record::Media(Media::Part),
            Some(("#EXTINF", value)) => Record::Media(Media::ExtInf(value)),
            Some(("#EXT-X-PRELOAD-HINT", _)) => Record::Media(Media::PreloadHint),
            Some(("#EXT-X-RENDITION-REPORT", _)) => Record::Media(Media::RenditionReport),
            _ => Record::Comment,
        },
    };
    Line { raw, record }
}

impl<'a> Preamble<'a> {
    fn comment(&mut self, c: &mut impl TextCursor<'a>, line: &'a str) {
        c.record_str_indexed(HlsPlaylist::F.comment, self.comments, line);
        self.comments += 1;
    }

    fn flush(
        &mut self,
        c: &mut impl TextCursor<'a>,
        version_field: FieldSpec,
        independent_field: FieldSpec,
    ) {
        for item in std::mem::take(&mut self.deferred) {
            match item {
                PreambleItem::Version(val) => {
                    let _ = attributes::uint::<u8>(c, version_field, val, "#EXT-X-VERSION");
                }
                PreambleItem::IndependentSegments(raw) => {
                    c.record_str(independent_field, raw);
                }
                PreambleItem::Comment(raw) => {
                    self.comment(c, raw);
                }
            }
        }
    }

    fn independent(
        &mut self,
        c: &mut impl TextCursor<'a>,
        raw: &'a str,
        field: Option<FieldSpec>,
    ) -> HlsFormatResult<()> {
        // Until the first playlist-specific tag, diagnostics use the same
        // default owner as a header-only playlist.
        if self.independent_segments && field.is_none() {
            self.flush(
                c,
                MasterPlaylist::F.version,
                MasterPlaylist::F.independent_segments,
            );
        }
        singleton(
            c,
            raw,
            "#EXT-X-INDEPENDENT-SEGMENTS",
            self.independent_segments,
        )?;
        self.independent_segments = true;
        match field {
            Some(field) => {
                c.record_str(field, raw);
            }
            None => self.deferred.push(PreambleItem::IndependentSegments(raw)),
        }
        Ok(())
    }

    fn scan(&mut self, c: &mut impl TextCursor<'a>) -> HlsFormatResult<Option<Line<'a>>> {
        while let Some(line) = next_line(c) {
            match line.record {
                Record::IndependentSegments => self.independent(c, line.raw, None)?,
                Record::Version(val) => {
                    if self.version.is_some() {
                        self.flush(
                            c,
                            MasterPlaylist::F.version,
                            MasterPlaylist::F.independent_segments,
                        );
                    }
                    singleton(c, line.raw, "#EXT-X-VERSION", self.version.is_some())?;
                    match attributes::parse_unsigned_uint::<u8>(val, "#EXT-X-VERSION") {
                        Ok(v) => {
                            self.version = Some(v);
                            self.deferred.push(PreambleItem::Version(val));
                        }
                        Err(error) => {
                            self.flush(
                                c,
                                MasterPlaylist::F.version,
                                MasterPlaylist::F.independent_segments,
                            );
                            return reject(c, MasterPlaylist::F.version, val, error);
                        }
                    }
                }
                Record::Comment => {
                    self.deferred.push(PreambleItem::Comment(line.raw));
                }
                _ => return Ok(Some(line)),
            }
        }
        Ok(None)
    }
}

/// The scope extends to the URI when present. A missing URI is reported on its
/// own declaration, even when comments or other tags intervene.
fn record_span<'a>(c: &impl TextCursor<'a>, start: &'a str, uri: Option<&'a str>) -> &'a str {
    let Some(end) = uri else { return start };
    let (Some(from), Some(to)) = (c.byte_offset_of(start), c.byte_offset_of(end)) else {
        return start;
    };
    c.root_str().get(from..to + end.len()).unwrap_or(start)
}

fn unexpected_uri<'a, T>(c: &mut impl TextCursor<'a>, uri: &'a str) -> HlsFormatResult<T> {
    reject(
        c,
        HlsPlaylist::F.tag,
        uri,
        HlsFormatError::InvalidTag {
            tag: "#EXTINF",
            detail: "standalone URI without preceding #EXTINF or #EXT-X-STREAM-INF",
            byte_offset: None,
        },
    )
}

fn reject<'a, T>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
    error: HlsFormatError,
) -> HlsFormatResult<T> {
    let error = error.at_byte(c.byte_offset_of(raw));
    c.try_map_str::<(), _, _>(field, raw, |_| Err(error))?;
    unreachable!("a rejected token cannot produce a value")
}
