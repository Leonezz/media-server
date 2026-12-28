//! Single marker segment and its bounded payload. Only start-of-scan
//! and restart markers own the following entropy-coded bytes.
use std::{num::NonZeroU16, ops::Range};

use wire_codec::{ByteCursor, LengthPrefix, WireCodecError, WireSchema};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    Adobe, FrameHeader, HuffmanTable, Jfif, Marker, QuantizationTable, ScanHeader,
    error::{JpegError, JpegResult, invalid},
    marker::{PREFIX, STUFFING},
};

const LENGTH_BYTES: usize = 2;
const MARKER_BYTES: usize = 2;
pub(super) const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_TABLES: usize = 4096;

fn byte_limit() -> JpegError {
    JpegError::Limit {
        resource: "image bytes",
        limit: MAX_IMAGE_BYTES,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.4.4", semantics = "Table B.7")]
pub struct RestartInterval {
    /// Ri specifies the restart interval in MCUs. Zero disables restarts.
    pub mcus: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.5", semantics = "Table B.10")]
pub struct Lines {
    /// NL is the number of lines declared after the first scan.
    pub count: NonZeroU16,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.4.5", syntax = "Annex B.2.4.6")]
pub struct Payload {
    /// Bytes owned by the application or comment, excluding its length.
    pub range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.1.1.5", semantics = "Annex B.2.1")]
pub struct EntropySegment {
    /// Physical coded bytes, including any FF 00 stuffing pairs and end padding.
    pub range: Range<usize>,
}

impl EntropySegment {
    fn read(c: &mut impl ByteCursor, start: usize) -> JpegResult<Self> {
        let budget = MAX_IMAGE_BYTES.checked_sub(start).ok_or_else(byte_limit)?;
        let limit = c.remaining().min(budget);
        // Leave the first FF of a marker or fill run for the next segment.
        // A stuffed zero consumes the preceding FF even across Buf chunks.
        let mut prefix = false;
        let scanned = c.peek_prefix_len(limit, |byte| {
            if prefix && byte != STUFFING {
                return false;
            }
            prefix = byte == PREFIX;
            true
        });
        if scanned == budget {
            return Err(byte_limit());
        }
        let len = scanned - usize::from(prefix);
        if len == 0 && scanned < limit {
            return Err(c.field_error(Self::F.range, invalid("empty_entropy_segment", 0u8)));
        }
        if len > 0 {
            c.advance(Self::F.range, len)?;
        }
        Ok(Self {
            range: start..start + len,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentData {
    Boundary,
    Frame(FrameHeader),
    Quantization(Vec<QuantizationTable>),
    Huffman(Vec<HuffmanTable>),
    RestartInterval(RestartInterval),
    Lines(Lines),
    Scan {
        header: ScanHeader,
        entropy: EntropySegment,
    },
    Restart(EntropySegment),
    Jfif(Jfif),
    Adobe(Adobe),
    Application(Payload),
    Comment(Payload),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.1", semantics = "Table B.1")]
#[wire_transient(fill, doc = "Optional FF fill octets immediately before a marker.")]
#[wire_transient(prefix, doc = "Fixed FF marker prefix.")]
#[wire_transient(
    length,
    doc = "Declared marker segment length including the two length octets."
)]
#[wire_scope(
    body,
    doc = "Exactly the bytes delimited by the marker segment length."
)]
#[wire_scope(table, doc = "One complete table specification.")]
#[wire_scope(entropy, doc = "Physical entropy-coded segment following this marker.")]
pub struct Segment {
    /// Code following the FF prefix.
    #[wire(values = Marker)]
    pub marker: Marker,
    /// Full physical extent including fill and any entropy-coded bytes.
    #[wire(skip)]
    pub range: Range<usize>,
    #[wire(skip)]
    pub data: SegmentData,
}

impl Segment {
    pub(super) fn read(
        c: &mut impl ByteCursor,
        start: usize,
        frame: Option<(Marker, &FrameHeader)>,
        tables: &mut usize,
        check: impl FnOnce(Marker) -> JpegResult<()>,
    ) -> JpegResult<Self> {
        let f = Self::F;
        let remaining = c.remaining();
        let budget = MAX_IMAGE_BYTES.checked_sub(start).ok_or_else(byte_limit)?;
        let fill = c.peek_prefix_len(budget, |n| n == PREFIX).saturating_sub(1);
        if fill + MARKER_BYTES > budget {
            return Err(byte_limit());
        }
        if fill > 0 {
            c.advance(f.fill, fill)?;
        }
        c.try_map_u8(f.prefix, |byte| {
            if byte == PREFIX {
                Ok(())
            } else {
                Err(invalid("marker_prefix", byte))
            }
        })?;
        let marker = c.try_map_u8(f.marker, |byte| {
            let marker = Marker::try_from(byte)?;
            check(marker)?;
            Ok::<_, JpegError>(marker)
        })?;
        let offset = start + fill + MARKER_BYTES;
        let data = match marker {
            Marker::Soi | Marker::Eoi => SegmentData::Boundary,
            Marker::Restart(_) => {
                SegmentData::Restart(c.scope(f.entropy, |c| EntropySegment::read(c, offset))?)
            }
            _ => {
                let body_start = offset + LENGTH_BYTES;
                if body_start > MAX_IMAGE_BYTES {
                    return Err(byte_limit());
                }
                let body = c.try_length_prefixed(
                    f.length,
                    LengthPrefix::U16BeInclusive,
                    f.body,
                    |len| {
                        if len > MAX_IMAGE_BYTES - body_start {
                            Err(byte_limit())
                        } else {
                            Ok(())
                        }
                    },
                    |c| {
                        let parsed = Self::body(c, marker, frame, tables, body_start);
                        // An EOF inside an already complete length-delimited slice
                        // cannot be repaired by appending another marker.
                        let payload = match parsed {
                            Err(e) if e.is_eof() => {
                                return Err(e).ctx(JpegError::ShortSegment, |e| {
                                    frame!("jpeg.segment_body", marker = u8::from(marker))
                                        .with_reason(e.diagnostic())
                                });
                            }
                            value => value?,
                        };
                        if c.remaining() != 0 {
                            return Err(WireCodecError::TrailingBytes(c.remaining()).into());
                        }
                        Ok(payload)
                    },
                )?;
                match body {
                    Body::Complete(data) => data,
                    Body::Scan(header) => {
                        let at = start + (remaining - c.remaining());
                        let entropy = c.scope(f.entropy, |c| EntropySegment::read(c, at))?;
                        SegmentData::Scan { header, entropy }
                    }
                }
            }
        };
        Ok(Self {
            marker,
            range: start..start + (remaining - c.remaining()),
            data,
        })
    }

    fn body<C: ByteCursor>(
        c: &mut C,
        marker: Marker,
        frame: Option<(Marker, &FrameHeader)>,
        tables: &mut usize,
        start: usize,
    ) -> JpegResult<Body> {
        use SegmentData as Data;
        let data = match marker {
            Marker::Sof0 | Marker::Sof1 | Marker::Sof2 => {
                Data::Frame(FrameHeader::read(c, marker)?)
            }
            Marker::Sos => {
                let (process, header) = frame.ok_or(JpegError::Unexpected(marker))?;
                return Ok(Body::Scan(ScanHeader::read(c, process, header)?));
            }
            Marker::Dqt => Data::Quantization(read_tables(c, tables, QuantizationTable::read)?),
            Marker::Dht => Data::Huffman(read_tables(c, tables, HuffmanTable::read)?),
            Marker::Dri => Data::RestartInterval(RestartInterval {
                mcus: c.u16_be(RestartInterval::F.mcus)?,
            }),
            Marker::Dnl => Data::Lines(Lines {
                count: c.try_map_u16_be(Lines::F.count, |n| {
                    NonZeroU16::new(n).ok_or_else(|| invalid("number_of_lines", n))
                })?,
            }),
            Marker::Application(_)
                if marker.application_number() == Some(0) && Jfif::matches(c) =>
            {
                Data::Jfif(Jfif::read(c, start)?)
            }
            Marker::Application(_)
                if marker.application_number() == Some(Adobe::APP) && Adobe::matches(c) =>
            {
                Data::Adobe(Adobe::read(c, start)?)
            }
            Marker::Application(_) | Marker::Com => {
                let len = c.remaining();
                let raw = Payload {
                    range: start..start + len,
                };
                if len != 0 {
                    c.advance(Payload::F.range, len)?;
                }
                if marker == Marker::Com {
                    Data::Comment(raw)
                } else {
                    Data::Application(raw)
                }
            }
            _ => return Err(JpegError::Unsupported(marker)),
        };
        Ok(Body::Complete(data))
    }
}

// A scan header is length-delimited, its entropy data is not.
enum Body {
    Complete(SegmentData),
    Scan(ScanHeader),
}

fn read_tables<C: ByteCursor, T>(
    c: &mut C,
    total: &mut usize,
    read: impl Fn(&mut C) -> JpegResult<T>,
) -> JpegResult<Vec<T>> {
    if c.remaining() == 0 {
        return Err(invalid("table_count", 0u8));
    }
    let mut values = Vec::new();
    while c.remaining() != 0 {
        if *total >= MAX_TABLES {
            return Err(JpegError::Limit {
                resource: "tables",
                limit: MAX_TABLES,
            });
        }
        values.push(c.scope_indexed(Segment::F.table, values.len() as u32, &read)?);
        *total += 1;
    }
    Ok(values)
}
