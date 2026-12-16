//! A variant owns its STREAM-INF declaration and exactly one URI.
use wire_codec::{TextCursor, TextInspect};

use super::{
    Line, Preamble, Record,
    attributes::{Attributes, positive_float, uint},
    record_span, reject, unexpected_uri,
};
use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    playlist::{HlsPlaylist, MasterPlaylist},
    types::{MediaRendition, Resolution, VariantStream},
};

pub(super) enum Tag<'a> {
    Rendition,
    Variant(&'a str),
}

pub(super) fn parse<'a>(
    c: &mut impl TextCursor<'a>,
    mut preamble: Preamble,
    mut next: Option<Line<'a>>,
) -> HlsFormatResult<MasterPlaylist> {
    let mut media = Vec::new();
    let mut variants = Vec::new();
    let f = MasterPlaylist::F;
    while let Some(Line { raw, record }) = next {
        match record {
            Record::Master(Tag::Rendition) => {
                media.push(c.scope_str_indexed(
                    f.media,
                    media.len() as u32,
                    raw,
                    MediaRendition::decode_text,
                )?);
            }
            Record::Master(Tag::Variant(attrs)) => {
                let uri = loop {
                    match c.next_non_empty_trimmed_line() {
                        None => break None,
                        Some(line) if line.starts_with("#EXT") => break None,
                        Some(line) if line.starts_with('#') => preamble.comment(c, line),
                        Some(line) => break Some(line),
                    }
                };
                let span = record_span(c, raw, uri);
                variants.push(c.scope_str_indexed(
                    f.variants,
                    variants.len() as u32,
                    span,
                    |sc| variant(sc, attrs, uri),
                )?);
            }
            Record::Media(_) => {
                return reject(
                    c,
                    HlsPlaylist::F.tag,
                    raw,
                    HlsFormatError::MixedPlaylistType,
                );
            }
            Record::Uri => return unexpected_uri(c, raw),
        }
        next = preamble.next(c)?;
    }
    Ok(MasterPlaylist {
        version: preamble.version,
        independent_segments: preamble.independent_segments,
        media,
        variants,
    })
}

fn variant<'a>(
    c: &mut impl TextCursor<'a>,
    raw: &'a str,
    uri: Option<&'a str>,
) -> HlsFormatResult<VariantStream> {
    let f = &VariantStream::F;
    let mut bandwidth = None;
    let mut average_bandwidth = None;
    let mut codecs = None;
    let mut resolution = None;
    let mut frame_rate = None;
    let mut audio = None;
    let mut attrs = Attributes::new(raw, f.unknown_attribute);

    while let Some(attr) = attrs.next(c)? {
        match attr.name {
            "BANDWIDTH" => bandwidth = Some(uint(c, f.bandwidth, attr.value, "BANDWIDTH")?),
            "AVERAGE-BANDWIDTH" => {
                average_bandwidth = Some(uint(
                    c,
                    f.average_bandwidth,
                    attr.value,
                    "AVERAGE-BANDWIDTH",
                )?);
            }
            "CODECS" => codecs = Some(attr.quoted(c, f.codecs)?),
            "RESOLUTION" => {
                resolution = Some(c.scope_str(f.resolution, attr.value, |sc| {
                    Resolution::decode_from_cursor(sc, attr.value)
                })?);
            }
            "FRAME-RATE" => {
                frame_rate = Some(positive_float(c, f.frame_rate, attr.value, "FRAME-RATE")?);
            }
            "AUDIO" => audio = Some(attr.quoted(c, f.audio)?),
            _ => {
                attrs.unknown(c, attr);
            }
        }
    }

    Ok(VariantStream {
        bandwidth: bandwidth.ok_or(HlsFormatError::MissingAttribute {
            tag: "#EXT-X-STREAM-INF",
            name: "BANDWIDTH",
        })?,
        average_bandwidth,
        codecs,
        resolution,
        frame_rate,
        audio,
        uri: c
            .record_str(
                f.uri,
                uri.ok_or(HlsFormatError::UnexpectedEof {
                    tag: "#EXT-X-STREAM-INF",
                })?,
            )
            .to_owned(),
    })
}
