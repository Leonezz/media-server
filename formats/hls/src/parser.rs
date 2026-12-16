//! RFC 8216bis playlist dispatch. Plain and inspected parsing share one line cursor.
mod attributes;
mod master;
mod media;
mod tags;

use wire_codec::{FieldSpec, TextCursor, TextInspect, WireSchema};

use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    playlist::HlsPlaylist,
};

/// Parse an M3U8 playlist on the production path.
pub fn parse_playlist(input: &str) -> HlsFormatResult<HlsPlaylist> {
    HlsPlaylist::parse_text(input)
}

/// Shared tags can appear before the first tag that selects a playlist kind.
#[derive(Default, WireSchema)]
struct Preamble {
    version: Option<u8>,
    independent_segments: bool,
    #[wire(skip)]
    comments: u32,
}

enum Record<'a> {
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
    let first = preamble.next(c)?;
    match first {
        Some(Line {
            record: Record::Media(_),
            ..
        }) => media::parse(c, preamble, first).map(HlsPlaylist::Media),
        _ => master::parse(c, preamble, first).map(HlsPlaylist::Master),
    }
}

impl Preamble {
    fn comment<'a>(&mut self, c: &mut impl TextCursor<'a>, line: &'a str) {
        c.record_str_indexed(HlsPlaylist::F.comment, self.comments, line);
        self.comments += 1;
    }

    fn next<'a>(&mut self, c: &mut impl TextCursor<'a>) -> HlsFormatResult<Option<Line<'a>>> {
        use master::Tag as Master;
        use media::Tag as Media;

        while let Some(raw) = c.next_non_empty_trimmed_line() {
            let record = match raw {
                "#EXT-X-INDEPENDENT-SEGMENTS" => {
                    c.record_str(Self::F.independent_segments, raw);
                    self.independent_segments = true;
                    continue;
                }
                "#EXT-X-ENDLIST" => Record::Media(Media::EndList),
                "#EXT-X-DISCONTINUITY" => Record::Media(Media::Discontinuity),
                _ if !raw.starts_with('#') => Record::Uri,
                _ => match raw.split_once(':') {
                    Some(("#EXT-X-VERSION", value)) => {
                        self.version = Some(attributes::uint(
                            c,
                            Self::F.version,
                            value.trim(),
                            "#EXT-X-VERSION",
                        )?);
                        continue;
                    }
                    Some(("#EXT-X-MEDIA", _)) => Record::Master(Master::Rendition),
                    Some(("#EXT-X-STREAM-INF", attrs)) => Record::Master(Master::Variant(attrs)),
                    Some(("#EXT-X-TARGETDURATION", value)) => {
                        Record::Media(Media::TargetDuration(value.trim()))
                    }
                    Some(("#EXT-X-MEDIA-SEQUENCE", value)) => {
                        Record::Media(Media::Sequence(value.trim()))
                    }
                    Some(("#EXT-X-DISCONTINUITY-SEQUENCE", value)) => {
                        Record::Media(Media::DiscontinuitySequence(value.trim()))
                    }
                    Some(("#EXT-X-PLAYLIST-TYPE", value)) => {
                        Record::Media(Media::PlaylistType(value.trim()))
                    }
                    Some(("#EXT-X-SERVER-CONTROL", _)) => Record::Media(Media::ServerControl),
                    Some(("#EXT-X-PART-INF", _)) => Record::Media(Media::PartInf),
                    Some(("#EXT-X-SKIP", _)) => Record::Media(Media::Skip),
                    Some(("#EXT-X-MAP", _)) => Record::Media(Media::Map),
                    Some(("#EXT-X-PROGRAM-DATE-TIME", value)) => {
                        Record::Media(Media::ProgramDateTime(value.trim()))
                    }
                    Some(("#EXT-X-BYTERANGE", value)) => {
                        Record::Media(Media::ByteRange(value.trim()))
                    }
                    Some(("#EXT-X-PART", _)) => Record::Media(Media::Part),
                    Some(("#EXTINF", value)) => Record::Media(Media::ExtInf(value)),
                    Some(("#EXT-X-PRELOAD-HINT", _)) => Record::Media(Media::PreloadHint),
                    Some(("#EXT-X-RENDITION-REPORT", _)) => Record::Media(Media::RenditionReport),
                    _ => {
                        self.comment(c, raw);
                        continue;
                    }
                },
            };
            return Ok(Some(Line { raw, record }));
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
            detail: format!(
                "unexpected standalone URI line `{uri}` without preceding #EXTINF or #EXT-X-STREAM-INF"
            ),
        },
    )
}

fn reject<'a, T>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
    error: HlsFormatError,
) -> HlsFormatResult<T> {
    c.try_map_str::<(), _, _>(field, raw, |_| Err(error))?;
    unreachable!("a rejected token cannot produce a value")
}
