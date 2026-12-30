//! Pure Sans-I/O W3C WebVTT parser, serializer, and single-cursor `TextInspect`.

pub mod errors;

use std::fmt;

use bytes::Buf;
use wire_codec::{
    ByteReader, ByteWriter, PlainTextReader, StructSchema, TextCursor, TextInspect, WireDecode,
    WireEncode, WireSchema,
};

pub use errors::{WebVttError, WebVttResult};

/// Non-cue metadata block (`NOTE`, `STYLE`, or `REGION`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebVttBlock {
    Note(String),
    Style(String),
    Region(String),
}

/// Single WebVTT timed subtitle cue.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "webvtt_cue", spec = media_standards::W3C_WEBVTT_2019, syntax = "4.1")]
#[wire_transient(
    arrow,
    domain = Fixed,
    doc = "Cue timing separator token (`-->`) between start and end timestamps."
)]
pub struct WebVttCue {
    /// Optional cue identifier line preceding the cue timing line.
    #[wire(domain = Identifier)]
    pub id: Option<String>,
    /// Cue start timestamp relative to the media timeline.
    #[wire(domain = Numeric, unit = "ms")]
    pub start_ms: u64,
    /// Cue end timestamp relative to the media timeline, not earlier than start_ms.
    #[wire(domain = Numeric, unit = "ms")]
    pub end_ms: u64,
    /// Optional cue settings list following the end timestamp.
    #[wire(domain = Text)]
    pub settings: Option<String>,
    /// Cue text payload lines displayed during the cue interval.
    #[wire(domain = Text)]
    pub payload: String,
}

/// Complete W3C WebVTT subtitle document.
#[derive(Debug, Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "webvtt_document", spec = media_standards::W3C_WEBVTT_2019, syntax = "4.1")]
#[wire_transient(
    magic,
    domain = Fixed,
    doc = "Leading `WEBVTT` signature token identifying a WebVTT document."
)]
#[wire_transient(block, domain = Text, doc = "Raw non-cue NOTE, STYLE, or REGION block text.")]
pub struct WebVttDocument {
    /// Optional header description text trailing the `WEBVTT` signature on the first line.
    #[wire(domain = Text)]
    pub header: Option<String>,
    /// Non-cue metadata blocks (`NOTE`, `STYLE`, or `REGION`) appearing in document order.
    #[wire(domain = Structure)]
    pub blocks: Vec<WebVttBlock>,
    /// Timed subtitle cues carried by the document.
    #[wire(domain = Structure, rename = "cue")]
    pub cues: Vec<WebVttCue>,
}

/// Format milliseconds as `HH:MM:SS.mmm`.
pub fn format_timestamp_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let millis = ms % 1000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    format!("{hours:02}:{mins:02}:{secs:02}.{millis:03}")
}

/// Parse `MM:SS.mmm` or `HH:MM:SS.mmm` into milliseconds.
pub fn parse_timestamp_ms(raw: &str) -> WebVttResult<u64> {
    let s = raw.trim();
    let (time_part, ms_str) = s.split_once('.').ok_or(WebVttError::InvalidTimestamp {
        detail: "missing millisecond separator '.'",
        byte_offset: None,
    })?;
    if ms_str.len() != 3 || !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WebVttError::InvalidTimestamp {
            detail: "milliseconds must be exactly 3 digits",
            byte_offset: None,
        });
    }
    let millis: u64 = ms_str.parse().map_err(|_| WebVttError::InvalidTimestamp {
        detail: "invalid milliseconds",
        byte_offset: None,
    })?;
    let parts: Vec<&str> = time_part.split(':').collect();
    let (hours, mins, secs) = match parts.as_slice() {
        [m, sec] => {
            if m.len() != 2 || sec.len() != 2 {
                return Err(WebVttError::InvalidTimestamp {
                    detail: "minutes and seconds must be 2 digits",
                    byte_offset: None,
                });
            }
            (0u64, parse_2digit(m)?, parse_2digit(sec)?)
        }
        [h, m, sec] => {
            if h.len() < 2 || !h.bytes().all(|b| b.is_ascii_digit()) {
                return Err(WebVttError::InvalidTimestamp {
                    detail: "hours must be at least 2 digits",
                    byte_offset: None,
                });
            }
            if m.len() != 2 || sec.len() != 2 {
                return Err(WebVttError::InvalidTimestamp {
                    detail: "minutes and seconds must be 2 digits",
                    byte_offset: None,
                });
            }
            let h_val: u64 = h.parse().map_err(|_| WebVttError::InvalidTimestamp {
                detail: "invalid hours",
                byte_offset: None,
            })?;
            (h_val, parse_2digit(m)?, parse_2digit(sec)?)
        }
        _ => {
            return Err(WebVttError::InvalidTimestamp {
                detail: "expected MM:SS.mmm or HH:MM:SS.mmm",
                byte_offset: None,
            });
        }
    };
    if mins >= 60 || secs >= 60 {
        return Err(WebVttError::InvalidTimestamp {
            detail: "minutes and seconds must be < 60",
            byte_offset: None,
        });
    }
    hours
        .checked_mul(3_600_000)
        .and_then(|v| v.checked_add(mins * 60_000))
        .and_then(|v| v.checked_add(secs * 1_000))
        .and_then(|v| v.checked_add(millis))
        .ok_or(WebVttError::InvalidTimestamp {
            detail: "timestamp overflow",
            byte_offset: None,
        })
}

fn parse_2digit(s: &str) -> WebVttResult<u64> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WebVttError::InvalidTimestamp {
            detail: "expected ASCII digits",
            byte_offset: None,
        });
    }
    s.parse().map_err(|_| WebVttError::InvalidTimestamp {
        detail: "invalid digits",
        byte_offset: None,
    })
}

impl WebVttDocument {
    pub fn parse(input: &str) -> WebVttResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }

    /// Validate structural invariants before serializing to WebVTT text.
    pub fn validate(&self) -> WebVttResult<()> {
        if let Some(hdr) = &self.header
            && (hdr.contains(['\r', '\n', '\0']) || hdr.contains("-->"))
        {
            return Err(WebVttError::InvalidField {
                field: "header",
                detail: "header must not contain newlines, NUL, or '-->'",
            });
        }
        for block in &self.blocks {
            let (field, body) = match block {
                WebVttBlock::Note(t) => ("note", t.as_str()),
                WebVttBlock::Style(t) => ("style", t.as_str()),
                WebVttBlock::Region(t) => ("region", t.as_str()),
            };
            if body.contains('\0') || has_blank_line(body) {
                return Err(WebVttError::InvalidField {
                    field,
                    detail: "block must not contain NUL or blank lines",
                });
            }
        }
        for cue in &self.cues {
            if cue.end_ms < cue.start_ms {
                return Err(WebVttError::ReversedCueTimes {
                    start_ms: cue.start_ms,
                    end_ms: cue.end_ms,
                });
            }
            if let Some(id) = &cue.id
                && (id.contains(['\r', '\n', '\0']) || id.contains("-->"))
            {
                return Err(WebVttError::InvalidField {
                    field: "id",
                    detail: "cue id must not contain newlines, NUL, or '-->'",
                });
            }
            if let Some(settings) = &cue.settings
                && (settings.contains(['\r', '\n', '\0']) || settings.contains("-->"))
            {
                return Err(WebVttError::InvalidField {
                    field: "settings",
                    detail: "cue settings must not contain newlines, NUL, or '-->'",
                });
            }
            if cue.payload.contains('\0') || has_blank_line(&cue.payload) {
                return Err(WebVttError::InvalidField {
                    field: "payload",
                    detail: "cue payload must not contain NUL or blank lines",
                });
            }
        }
        Ok(())
    }

    pub fn try_to_vtt(&self) -> WebVttResult<String> {
        self.validate()?;
        Ok(self.to_string())
    }

    pub fn to_vtt(&self) -> String {
        self.to_string()
    }
}

fn has_blank_line(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    text.split('\n')
        .any(|line| line.strip_suffix('\r').unwrap_or(line).is_empty())
}

impl fmt::Display for WebVttDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WEBVTT")?;
        if let Some(hdr) = &self.header
            && !hdr.is_empty()
        {
            write!(f, " {hdr}")?;
        }
        f.write_str("\n\n")?;
        for block in &self.blocks {
            match block {
                WebVttBlock::Note(t) if t.is_empty() => f.write_str("NOTE\n\n")?,
                WebVttBlock::Note(t) => write!(f, "NOTE {t}\n\n")?,
                WebVttBlock::Style(t) => write!(f, "STYLE\n{t}\n\n")?,
                WebVttBlock::Region(t) => write!(f, "REGION\n{t}\n\n")?,
            }
        }
        for cue in &self.cues {
            if let Some(id) = &cue.id {
                writeln!(f, "{id}")?;
            }
            write!(
                f,
                "{} --> {}",
                format_timestamp_ms(cue.start_ms),
                format_timestamp_ms(cue.end_ms)
            )?;
            if let Some(settings) = &cue.settings
                && !settings.is_empty()
            {
                write!(f, " {settings}")?;
            }
            write!(f, "\n{}\n\n", cue.payload)?;
        }
        Ok(())
    }
}

fn next_line(s: &str) -> (&str, &str) {
    if let Some(pos) = s.find('\n') {
        let line = s[..pos].strip_suffix('\r').unwrap_or(&s[..pos]);
        (line, &s[pos + 1..])
    } else {
        let line = s.strip_suffix('\r').unwrap_or(s);
        (line, "")
    }
}

fn decode_webvtt_cursor<'a, C: TextCursor<'a>>(c: &mut C) -> WebVttResult<WebVttDocument> {
    let f = &WebVttDocument::F;
    let cf = &WebVttCue::F;
    let full = c.remaining_str();
    let mut rest = full.strip_prefix('\u{FEFF}').unwrap_or(full);
    let (first_line, after_first) = next_line(rest);
    if !first_line.starts_with("WEBVTT") {
        c.try_map_str::<(), _, _>(f.magic, first_line, |_| Err(WebVttError::MissingHeader))?;
        unreachable!()
    }
    let after_sig = &first_line[6..];
    if !after_sig.is_empty() && !matches!(after_sig.as_bytes()[0], b' ' | b'\t') {
        c.try_map_str::<(), _, _>(f.magic, first_line, |_| Err(WebVttError::MissingHeader))?;
        unreachable!()
    }
    c.record_str(f.magic, &first_line[..6]);
    let header = if !after_sig.trim().is_empty() {
        let trimmed = after_sig.trim();
        c.record_str(f.header, trimmed);
        Some(trimmed.to_owned())
    } else {
        None
    };

    rest = after_first;
    let mut blocks = Vec::new();
    let mut cues = Vec::new();
    let mut cue_idx = 0u32;
    let mut block_idx = 0u32;

    while !rest.is_empty() {
        // Skip blank separator lines.
        let line = loop {
            if rest.is_empty() {
                let consumed = full.len().saturating_sub(rest.len());
                c.take_bytes(consumed)?;
                return Ok(WebVttDocument {
                    header,
                    blocks,
                    cues,
                });
            }
            let (l, next) = next_line(rest);
            rest = next;
            if !l.is_empty() {
                break l;
            }
        };
        let mut lines = vec![line];
        while !rest.is_empty() {
            let (l, next) = next_line(rest);
            rest = next;
            if l.is_empty() {
                break;
            }
            lines.push(l);
        }

        let first = lines[0];
        let last_line = *lines.last().expect("non-empty block");
        let block_start = first.as_ptr() as usize - full.as_ptr() as usize;
        let block_end = last_line.as_ptr() as usize + last_line.len() - full.as_ptr() as usize;
        let block_slice = &full[block_start..block_end];
        if first == "NOTE" || first.starts_with("NOTE ") || first.starts_with("NOTE\t") {
            // Consume the separator only. Leading whitespace on the first
            // comment line and all continuation lines belong to the comment.
            let inline = first
                .strip_prefix("NOTE")
                .and_then(|s| s.strip_prefix([' ', '\t']));
            let body = match inline {
                Some(text) if !text.is_empty() => {
                    lines[0] = text;
                    lines.join("\n")
                }
                _ => lines[1..].join("\n"),
            };
            c.record_str_indexed(f.block, block_idx, block_slice);
            block_idx += 1;
            blocks.push(WebVttBlock::Note(body));
            continue;
        }
        if first == "STYLE" {
            c.record_str_indexed(f.block, block_idx, block_slice);
            block_idx += 1;
            blocks.push(WebVttBlock::Style(lines[1..].join("\n")));
            continue;
        }
        if first == "REGION" {
            c.record_str_indexed(f.block, block_idx, block_slice);
            block_idx += 1;
            blocks.push(WebVttBlock::Region(lines[1..].join("\n")));
            continue;
        }

        let (id_line, timing_line, payload_lines) = if first.contains("-->") {
            (None, first, &lines[1..])
        } else if lines.len() >= 2 && lines[1].contains("-->") {
            (Some(first), lines[1], &lines[2..])
        } else {
            let offset = c.byte_offset_of(first);
            c.try_map_str::<(), _, _>(cf.arrow, first, |_| {
                Err(WebVttError::InvalidTimingLine {
                    detail: "missing '-->' cue timing separator",
                    byte_offset: offset,
                })
            })?;
            unreachable!()
        };

        let arrow_pos = timing_line.find("-->").expect("checked above");
        let start_raw = timing_line[..arrow_pos].trim();
        let arrow_raw = &timing_line[arrow_pos..arrow_pos + 3];
        let rhs = timing_line[arrow_pos + 3..].trim_start();
        let (end_raw, settings_raw) = match rhs.find([' ', '\t']) {
            Some(sp) => (&rhs[..sp], rhs[sp..].trim()),
            None => (rhs, ""),
        };

        let cue = c.scope_str_indexed(f.cues, cue_idx, block_slice, |sc| {
            let id = id_line.map(|s| {
                sc.record_str(cf.id, s);
                s.to_owned()
            });
            let start_off = sc.byte_offset_of(start_raw);
            let start_ms = sc.try_map_str(cf.start_ms, start_raw, |s| {
                parse_timestamp_ms(s).map_err(|e| match e {
                    WebVttError::InvalidTimestamp { detail, .. } => WebVttError::InvalidTimestamp {
                        detail,
                        byte_offset: start_off,
                    },
                    other => other,
                })
            })?;
            sc.record_str(cf.arrow, arrow_raw);
            let end_off = sc.byte_offset_of(end_raw);
            let end_ms = sc.try_map_str(cf.end_ms, end_raw, |s| {
                parse_timestamp_ms(s).map_err(|e| match e {
                    WebVttError::InvalidTimestamp { detail, .. } => WebVttError::InvalidTimestamp {
                        detail,
                        byte_offset: end_off,
                    },
                    other => other,
                })
            })?;
            if end_ms < start_ms {
                return Err(WebVttError::ReversedCueTimes { start_ms, end_ms });
            }
            let settings = if !settings_raw.is_empty() {
                sc.record_str(cf.settings, settings_raw);
                Some(settings_raw.to_owned())
            } else {
                None
            };
            let payload = if payload_lines.is_empty() {
                String::new()
            } else {
                for pl in payload_lines {
                    sc.record_str(cf.payload, pl);
                }
                payload_lines.join("\n")
            };
            Ok::<_, WebVttError>(WebVttCue {
                id,
                start_ms,
                end_ms,
                settings,
                payload,
            })
        })?;
        cue_idx += 1;
        cues.push(cue);
    }

    let consumed = full.len().saturating_sub(rest.len());
    c.take_bytes(consumed)?;
    Ok(WebVttDocument {
        header,
        blocks,
        cues,
    })
}

impl TextInspect for WebVttDocument {
    type Error = WebVttError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> WebVttResult<Self> {
        decode_webvtt_cursor(cursor)
    }
}

impl WireDecode for WebVttDocument {
    type Error = WebVttError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> WebVttResult<Self> {
        let text = reader.fork().read_utf8(reader.remaining())?;
        let mut cursor = PlainTextReader::new(&text);
        let result = Self::decode_text(&mut cursor);
        reader.advance(cursor.current_offset())?;
        result
    }
}

impl WireEncode for WebVttDocument {
    type Error = WebVttError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> WebVttResult<()> {
        let text = self.try_to_vtt()?;
        writer.write_slice(text.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_preserves_inline_text_and_continuations_across_line_endings() {
        for (source, comment) in [
            ("NOTE line1\nline2", "line1\nline2"),
            ("NOTE\t  first  \r\nsecond", "  first  \nsecond"),
            ("NOTE\nplain\nnext", "plain\nnext"),
            ("NOTE", ""),
        ] {
            let input = format!("WEBVTT\n\n{source}\n\n");
            let doc = WebVttDocument::inspect_text(&input).parsed.unwrap();
            assert_eq!(doc.blocks, [WebVttBlock::Note(comment.to_owned())]);
            let rendered = doc.to_vtt();
            assert_eq!(WebVttDocument::parse(&rendered).unwrap().blocks, doc.blocks);
        }
    }

    #[test]
    fn webvtt_roundtrip_and_text_inspect_spans() {
        use wire_codec::ValueDomain;

        let src = "\u{FEFF}WEBVTT - Demo\n\nNOTE comment block\n\ncue-1\n00:01.250 --> 00:03.500 align:middle\nHello\nWorld\n\n00:00:04.000 --> 00:00:06.000\nSecond\n";
        let rep = WebVttDocument::inspect_text(src);
        let doc = rep.parsed.unwrap();
        assert_eq!(doc.header.as_deref(), Some("- Demo"));
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.cues.len(), 2);
        assert_eq!(doc.cues[0].id.as_deref(), Some("cue-1"));
        assert_eq!(doc.cues[0].start_ms, 1250);
        assert_eq!(doc.cues[0].end_ms, 3500);
        assert_eq!(doc.cues[0].settings.as_deref(), Some("align:middle"));
        assert_eq!(doc.cues[0].payload, "Hello\nWorld");
        assert_eq!(doc.cues[1].start_ms, 4000);
        assert_eq!(doc.cues[1].end_ms, 6000);
        for (path, raw, domain) in [
            ("magic", "WEBVTT", ValueDomain::Fixed),
            ("block[0]", "NOTE comment block", ValueDomain::Text),
            ("cue[0].id", "cue-1", ValueDomain::Identifier),
            ("cue[0].start_ms", "00:01.250", ValueDomain::Numeric),
            ("cue[0].arrow", "-->", ValueDomain::Fixed),
            ("cue[0].settings", "align:middle", ValueDomain::Text),
            ("cue[1].payload", "Second", ValueDomain::Text),
        ] {
            let node = rep.tree.find_by_path(path).unwrap();
            assert_eq!(&src[node.span.byte_range()], raw);
            assert_eq!(node.desc.semantics.domain, Some(domain), "{path}");
        }
        assert_eq!(rep.tree.coverage().opaque_ranges, 0);
        let rendered = doc.to_vtt();
        let reparsed = WebVttDocument::parse(&rendered).unwrap();
        assert_eq!(reparsed.cues, doc.cues);
    }

    #[test]
    fn webvtt_rejects_bad_header_timing_and_reversed_times() {
        assert!(matches!(
            WebVttDocument::parse("NOPE\n"),
            Err(WebVttError::MissingHeader)
        ));
        let bad_ts = WebVttDocument::parse("WEBVTT\n\n00:65.000 --> 01:06.000\nhi\n").unwrap_err();
        assert!(matches!(
            bad_ts,
            WebVttError::InvalidTimestamp {
                byte_offset: Some(8),
                ..
            }
        ));
        assert!(matches!(
            WebVttDocument::parse("WEBVTT\n\n00:05.000 --> 00:02.000\nhi\n"),
            Err(WebVttError::ReversedCueTimes { .. })
        ));
    }

    #[test]
    fn webvtt_parent_spans_contain_all_children_and_validate_rejects_injection() {
        let src = "WEBVTT\n\nNOTE line1\nline2\n\ncue-1\n00:01.000 --> 00:03.000 align:start\nHello\nWorld\n";
        let rep = WebVttDocument::inspect_text(src);
        assert!(rep.parsed.is_ok());
        let note = rep
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "block")
            .expect("NOTE block node");
        assert_eq!(&src[note.span.byte_range()], "NOTE line1\nline2");
        let cue = rep.tree.find_by_path("cue[0]").expect("cue[0] scope");
        let cue_range = cue.span.byte_range();
        assert_eq!(
            &src[cue_range.clone()],
            "cue-1\n00:01.000 --> 00:03.000 align:start\nHello\nWorld"
        );
        for child_path in [
            "cue[0].id",
            "cue[0].start_ms",
            "cue[0].arrow",
            "cue[0].end_ms",
            "cue[0].settings",
        ] {
            let child = rep.tree.find_by_path(child_path).expect(child_path);
            let cr = child.span.byte_range();
            assert!(
                cr.start >= cue_range.start && cr.end <= cue_range.end,
                "{child_path} ({cr:?}) escaped parent cue ({cue_range:?})"
            );
        }

        // validate() catches reversed times, newline/arrow in id, and blank line in payload.
        let mut bad = WebVttDocument {
            header: None,
            blocks: Vec::new(),
            cues: vec![WebVttCue {
                id: Some("bad\nid".to_owned()),
                start_ms: 0,
                end_ms: 1000,
                settings: None,
                payload: "ok".to_owned(),
            }],
        };
        assert!(bad.validate().is_err());
        bad.cues[0].id = Some("a --> b".to_owned());
        assert!(bad.validate().is_err());
        bad.cues[0].id = Some("ok".to_owned());
        bad.cues[0].payload = "line1\n\nline2".to_owned();
        assert!(bad.validate().is_err());
        bad.cues[0].payload = "line1".to_owned();
        bad.cues[0].end_ms = 0;
        bad.cues[0].start_ms = 500;
        assert!(matches!(
            bad.validate(),
            Err(WebVttError::ReversedCueTimes { .. })
        ));
    }
}
