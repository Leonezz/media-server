//! A variant owns its STREAM-INF declaration and exactly one URI.
use wire_codec::{TextCursor, TextInspect};

use super::{
    Line, Preamble, Record,
    attributes::{Attributes, positive_float, uint},
    next_line, record_span, reject, singleton, unexpected_uri,
};
use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    playlist::{HlsPlaylist, MasterPlaylist},
    types::{EncryptionKey, KeyMethod, MediaRendition, Resolution, VariantStream},
};

pub(super) enum Tag<'a> {
    SessionKey,
    Rendition,
    Variant(&'a str),
}

pub(super) fn parse<'a>(
    c: &mut impl TextCursor<'a>,
    mut preamble: Preamble<'a>,
    mut next: Option<Line<'a>>,
) -> HlsFormatResult<MasterPlaylist> {
    let mut session_keys = Vec::new();
    let mut media = Vec::new();
    let mut variants = Vec::new();
    let f = MasterPlaylist::F;
    while let Some(Line { raw, record }) = next {
        match record {
            Record::Comment => preamble.comment(c, raw),
            Record::IndependentSegments => {
                preamble.independent(c, raw, Some(f.independent_segments))?
            }
            Record::Version(val) => {
                singleton(c, raw, "#EXT-X-VERSION", preamble.version.is_some())?;
                preamble.version = Some(uint(c, f.version, val, "#EXT-X-VERSION")?);
            }
            Record::Master(Tag::SessionKey) => {
                let key = c.scope_str_indexed(
                    f.session_keys,
                    session_keys.len() as u32,
                    raw,
                    EncryptionKey::decode_text,
                )?;
                if key.method == KeyMethod::None {
                    return reject(
                        c,
                        HlsPlaylist::F.tag,
                        raw,
                        HlsFormatError::InvalidAttribute {
                            name: "METHOD",
                            detail: "#EXT-X-SESSION-KEY METHOD must not be NONE",
                            byte_offset: None,
                        },
                    );
                }
                session_keys.push(key);
            }
            Record::Master(Tag::Rendition) => {
                media.push(c.scope_str_indexed(
                    f.media,
                    media.len() as u32,
                    raw,
                    MediaRendition::decode_text,
                )?);
            }
            Record::Master(Tag::Variant(attrs)) => {
                let mut comments = Vec::new();
                let mut lookahead = None;
                let uri = loop {
                    let Some(line) = next_line(c) else {
                        break None;
                    };
                    match line.record {
                        Record::Comment => comments.push(line.raw),
                        Record::Uri => break Some(line.raw),
                        _ => {
                            lookahead = Some(line);
                            break None;
                        }
                    }
                };
                let span = record_span(c, raw, uri);
                variants.push(c.scope_str_indexed(
                    f.variants,
                    variants.len() as u32,
                    span,
                    |sc| variant(sc, &mut preamble, attrs, &comments, uri),
                )?);
                next = lookahead.or_else(|| next_line(c));
                continue;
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
        next = next_line(c);
    }
    Ok(MasterPlaylist {
        version: preamble.version,
        independent_segments: preamble.independent_segments,
        session_keys,
        media,
        variants,
    })
}

fn variant<'a, C: TextCursor<'a>>(
    c: &mut C,
    preamble: &mut Preamble<'a>,
    raw: &'a str,
    comments: &[&'a str],
    uri: Option<&'a str>,
) -> HlsFormatResult<VariantStream> {
    let f = &VariantStream::F;
    let mut bandwidth = None;
    let mut average_bandwidth = None;
    let mut codecs = None;
    let mut resolution = None;
    let mut frame_rate = None;
    let mut audio = None;
    let mut subtitles = None;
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
            "SUBTITLES" => subtitles = Some(attr.quoted(c, f.subtitles)?),
            _ => {
                attrs.unknown(c, attr);
            }
        }
    }

    let bandwidth = bandwidth.ok_or(HlsFormatError::MissingAttribute {
        tag: "#EXT-X-STREAM-INF",
        name: "BANDWIDTH",
    })?;
    let uri = uri.ok_or(HlsFormatError::UnexpectedEof {
        tag: "#EXT-X-STREAM-INF",
    })?;
    for &comment in comments {
        preamble.comment(c, comment);
    }
    let uri = c.record_str(f.uri, uri).to_owned();

    Ok(VariantStream {
        bandwidth,
        average_bandwidth,
        codecs,
        resolution,
        frame_rate,
        audio,
        subtitles,
        uri,
    })
}
