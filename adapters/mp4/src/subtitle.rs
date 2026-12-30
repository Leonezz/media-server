//! CMAF subtitle track segmentation for WebVTT (`.vtt` and `wvtt`) and IMSC1/TTML (`stpp`).

use std::{collections::VecDeque, num::NonZeroU32};

use bytes::{Bytes, BytesMut};
use media_core::{SubtitleFormat, TimedSubtitleSample};
use mp4_formats::{
    boxes::{
        ChunkOffsetBox, FileTypeBox, HandlerBox, HandlerType, MediaBox, MediaHeaderBox,
        MediaHeaderVariant, MediaInformationBox, MovieBox, MovieExtendsBox, MovieExtendsHeaderBox,
        MovieHeaderBox, SampleDescriptionBox, SampleEntry, SampleFlags, SampleSizeBox,
        SampleSizeMode, SampleTableBox, SampleToChunkBox, SubtitleMediaHeaderBox, TfhdFlags,
        TimeToSampleBox, TrackBox, TrackExtendsBox, TrackFragmentBox, TrackFragmentDecodeTimeBox,
        TrackFragmentHeaderBox, TrackHeaderBox, TrackRunBox, TrunSample,
        subtitle::{WebVttCueBox, WebVttSample},
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};
use webvtt_formats::{WebVttCue, WebVttDocument};
use wire_codec::{
    DisplayHint, FieldDescriptor, FieldRole, FieldSpec, PlainTextReader, Semantics, xml::XmlReader,
};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::{
        MOVIE_TIMESCALE,
        boxes::{PreparedTraf, encode_fmp4_fragment},
        encode_styp_box,
    },
};

pub const SUBTITLE_TIMESCALE: u32 = 1_000;
pub const SUBTITLE_TRACK_ID: u32 = 3;
pub const TTML_NAMESPACE: &str = "http://www.w3.org/ns/ttml";
pub const TTML_MIME_TYPES: &str = "application/ttml+xml";
pub const DEFAULT_MAX_SUBTITLE_CUES: usize = 1_024;
pub const DEFAULT_MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TTML_XML_DEPTH: usize = 32;

static TTML_XML_FIELD: FieldDescriptor = FieldDescriptor {
    name: "ttml",
    rust_name: "ttml",
    role: FieldRole::Transient,
    display: DisplayHint::Default,
    unit: None,
    key: "mp4.subtitle.ttml",
    semantics: &Semantics::NONE,
    owner: None,
};

fn is_xml_ws(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn skip_xml_misc(mut s: &str) -> &str {
    loop {
        s = s.trim_start_matches(is_xml_ws);
        if let Some(rest) = s.strip_prefix("<!--") {
            let Some(end) = rest.find("-->") else {
                return s;
            };
            s = &rest[end + 3..];
        } else if let Some(rest) = s.strip_prefix("<?") {
            let Some(end) = rest.find("?>") else {
                return s;
            };
            s = &rest[end + 2..];
        } else {
            return s;
        }
    }
}

fn starts_with_tt_element(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("<tt") else {
        return false;
    };
    rest.starts_with(['>', '/', ' ', '\t', '\r', '\n'])
}

fn looks_like_ttml_document(text: &str) -> bool {
    let mut s = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Keep duplicate leading BOMs visible as TTML candidates so XmlReader rejects them.
    s = s.trim_start_matches(is_xml_ws);
    if text.starts_with('\u{feff}')
        && let Some(rest) = s.strip_prefix('\u{feff}')
    {
        s = rest.trim_start_matches(is_xml_ws);
    }
    if let Some(rest) = s.strip_prefix("<?xml")
        && rest.starts_with(is_xml_ws)
        && !rest.contains("?>")
    {
        return true;
    }
    s = skip_xml_misc(s);
    starts_with_tt_element(s)
}

fn trim_leading_raw_bytes(raw: &[u8]) -> &[u8] {
    let mut s = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    while let Some(&b) = s.first() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

fn validate_ttml_payload(raw: &[u8]) -> Mp4AdapterResult<Option<String>> {
    let leading = trim_leading_raw_bytes(raw);
    let candidate_prefix = leading.starts_with(b"<tt") || leading.starts_with(b"<?xml");
    let text = match std::str::from_utf8(raw) {
        Ok(text) => text,
        Err(err) if candidate_prefix => {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "TTML subtitle payload is not valid UTF-8: {err}"
            )));
        }
        Err(_) => return Ok(None),
    };
    if !looks_like_ttml_document(text) {
        return Ok(None);
    }
    // Preserve a duplicate BOM so XmlReader::new handles the single optional BOM
    // and rejects duplicate/misplaced BOMs instead of stripping twice.
    let candidate = match text.strip_prefix('\u{feff}') {
        Some(rest) if !rest.trim_start_matches(is_xml_ws).starts_with('\u{feff}') => {
            let trimmed = rest.trim_start_matches(is_xml_ws);
            if trimmed.len() == rest.len() {
                text
            } else {
                trimmed
            }
        }
        Some(_) => text,
        None => text.trim_start_matches(is_xml_ws),
    };
    let field = FieldSpec::from_static(&TTML_XML_FIELD);
    let mut cursor = PlainTextReader::new(candidate);
    let mut xml = XmlReader::new(candidate, MAX_TTML_XML_DEPTH, field, field);
    let Some(root) = xml
        .next_child(&mut cursor, field)
        .map_err(|err| Mp4AdapterError::InvalidFragment(format!("malformed TTML XML: {err}")))?
    else {
        return Err(Mp4AdapterError::InvalidFragment(
            "TTML subtitle document is missing root <tt> element".into(),
        ));
    };
    if root.local_name() != "tt" {
        return Err(Mp4AdapterError::InvalidFragment(format!(
            "TTML subtitle root element must be <tt>, got <{}>",
            root.name
        )));
    }
    if let Some(ns) = xml
        .element_namespace(&root)
        .map_err(|err| Mp4AdapterError::InvalidFragment(format!("malformed TTML XML: {err}")))?
        && ns != TTML_NAMESPACE
    {
        return Err(Mp4AdapterError::InvalidFragment(format!(
            "unexpected TTML root namespace '{ns}'"
        )));
    }
    xml.skip(&mut cursor, &root, field)
        .map_err(|err| Mp4AdapterError::InvalidFragment(format!("malformed TTML XML: {err}")))?;
    xml.finish(&mut cursor, field)
        .map_err(|err| Mp4AdapterError::InvalidFragment(format!("malformed TTML XML: {err}")))?;
    Ok(Some(candidate.to_owned()))
}

#[derive(Debug, Clone)]
struct QueuedCue {
    start_ms: u64,
    duration_ms: u64,
    cue_id: Option<String>,
    settings: Option<String>,
    payload: Bytes,
}

impl QueuedCue {
    fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }

    fn approx_bytes(&self) -> usize {
        self.payload.len()
            + self.cue_id.as_ref().map_or(0, String::len)
            + self.settings.as_ref().map_or(0, String::len)
    }
}

/// Escape XML text content for safe embedding in TTML/IMSC1 `<p>` elements.
pub fn escape_xml_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_ttml_time(ms: u64) -> String {
    let total_secs = ms / 1000;
    let millis = ms % 1000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    format!("{hours:02}:{mins:02}:{secs:02}.{millis:03}")
}

/// Pure Sans-I/O subtitle segmenter producing `.vtt` playlist segments and CMAF `wvtt`/`stpp` tracks.
#[derive(Debug, Clone)]
pub struct CmafSubtitleSegmenter {
    format: SubtitleFormat,
    language: Option<String>,
    cues: VecDeque<QueuedCue>,
    queued_bytes: usize,
    max_cues: usize,
    max_bytes: usize,
    styp: Bytes,
}

impl CmafSubtitleSegmenter {
    pub fn new(format: SubtitleFormat, language: Option<String>) -> Mp4AdapterResult<Self> {
        Ok(Self {
            format,
            language,
            cues: VecDeque::new(),
            queued_bytes: 0,
            max_cues: DEFAULT_MAX_SUBTITLE_CUES,
            max_bytes: DEFAULT_MAX_SUBTITLE_BYTES,
            styp: encode_styp_box()?,
        })
    }

    pub fn with_budgets(mut self, max_cues: usize, max_bytes: usize) -> Self {
        self.max_cues = max_cues.max(1);
        self.max_bytes = max_bytes.max(1);
        self
    }

    pub fn format(&self) -> SubtitleFormat {
        self.format
    }

    pub fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    pub fn rfc6381_codec(&self) -> &'static str {
        match self.format {
            SubtitleFormat::WebVtt => "wvtt",
            SubtitleFormat::TtmlImsc1 => "stpp",
        }
    }

    pub fn dash_mime_type(&self) -> &'static str {
        "application/mp4"
    }

    pub fn cue_count(&self) -> usize {
        self.cues.len()
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    /// Drop cues that end at or before `min_start_ns` to keep live sliding-window memory bounded.
    pub fn evict_before(&mut self, min_start_ns: u64) {
        let floor_ms = min_start_ns / 1_000_000;
        let mut retained_bytes = 0usize;
        self.cues.retain(|cue| {
            let keep = cue.end_ms() > floor_ms;
            if keep {
                retained_bytes = retained_bytes.saturating_add(cue.approx_bytes());
            }
            keep
        });
        self.queued_bytes = retained_bytes;
    }

    pub fn push_sample(&mut self, pts_ns: u64, sample: &TimedSubtitleSample) {
        let cue = QueuedCue {
            start_ms: pts_ns / 1_000_000,
            duration_ms: (sample.duration_ns / 1_000_000).max(1),
            cue_id: sample.cue_id.clone(),
            settings: sample.settings.clone(),
            payload: sample.payload.clone(),
        };
        let entry_bytes = cue.approx_bytes();
        if entry_bytes > self.max_bytes {
            return;
        }
        while self.cues.len() >= self.max_cues
            || self.queued_bytes.saturating_add(entry_bytes) > self.max_bytes
        {
            let Some(dropped) = self.cues.pop_front() else {
                break;
            };
            self.queued_bytes = self.queued_bytes.saturating_sub(dropped.approx_bytes());
        }
        self.queued_bytes = self.queued_bytes.saturating_add(entry_bytes);
        self.cues.push_back(cue);
    }

    /// Build a CMAF `ftyp + moov` initialization segment for `wvtt` or `stpp`.
    pub fn init_segment(&self) -> Mp4AdapterResult<Bytes> {
        let entry = match self.format {
            SubtitleFormat::WebVtt => SampleEntry::Wvtt {
                data_reference_index: 1,
                config: "WEBVTT".to_owned(),
                btrt: None,
            },
            SubtitleFormat::TtmlImsc1 => SampleEntry::Stpp {
                data_reference_index: 1,
                namespace: TTML_NAMESPACE.to_owned(),
                schema_location: String::new(),
                auxiliary_mime_types: TTML_MIME_TYPES.to_owned(),
                btrt: None,
            },
        };
        let mut lang = *b"und";
        if let Some(code) = self.language.as_deref()
            && code.len() == 3
            && code.bytes().all(|b| b.is_ascii_lowercase())
        {
            lang.copy_from_slice(code.as_bytes());
        }
        let tkhd = TrackHeaderBox::default_subtitle(SUBTITLE_TRACK_ID, 0);
        let moov = MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(MOVIE_TIMESCALE).expect("non-zero"),
                duration: 0,
                next_track_id: SUBTITLE_TRACK_ID + 1,
                ..MovieHeaderBox::default()
            },
            tracks: vec![TrackBox {
                tkhd,
                tref: None,
                trgr: None,
                edts: None,
                mdia: MediaBox {
                    mdhd: MediaHeaderBox {
                        full_header: FullBoxHeader::new(0, 0),
                        timescale: NonZeroU32::new(SUBTITLE_TIMESCALE).expect("non-zero"),
                        duration: 0,
                        language: lang,
                        ..MediaHeaderBox::default()
                    },
                    hdlr: HandlerBox {
                        full_header: FullBoxHeader::new(0, 0),
                        handler_type: HandlerType::Other(FourCC::SBTL),
                        name: "SubtitleHandler".to_owned(),
                    },
                    minf: MediaInformationBox {
                        media_header: Some(MediaHeaderVariant::Subtitle(
                            SubtitleMediaHeaderBox::default(),
                        )),
                        dinf: None,
                        stbl: SampleTableBox {
                            stsd: SampleDescriptionBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![entry],
                            },
                            stts: TimeToSampleBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: Vec::new(),
                            },
                            ctts: None,
                            stsc: SampleToChunkBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: Vec::new(),
                            },
                            stsz: SampleSizeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                mode: SampleSizeMode::Variable(Vec::new()),
                            },
                            stco: ChunkOffsetBox {
                                full_header: FullBoxHeader::new(0, 0),
                                offsets: Vec::new(),
                            },
                            stss: None,
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                            saiz: Vec::new(),
                            saio: Vec::new(),
                            senc: None,
                        },
                    },
                },
                udta: None,
                meta: None,
            }],
            mvex: Some(MovieExtendsBox {
                mehd: Some(MovieExtendsHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    fragment_duration: 0,
                }),
                trexs: vec![TrackExtendsBox {
                    full_header: FullBoxHeader::new(0, 0),
                    track_id: SUBTITLE_TRACK_ID,
                    default_sample_description_index: 1,
                    default_sample_duration: 1_000,
                    default_sample_size: 0,
                    default_sample_flags: SampleFlags::keyframe(),
                }],
                leva: None,
                treps: Vec::new(),
            }),
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let ftyp = FileTypeBox {
            major_brand: FourCC::ISO5,
            minor_version: 0x200,
            compatible_brands: vec![FourCC::ISO5, FourCC::ISO6, FourCC::CMFC, FourCC::MP41],
        };
        let ftyp_bytes = encode_box(FourCC::FTYP, &ftyp)?;
        let moov_bytes = encode_box(FourCC::MOOV, &moov)?;
        let mut out = BytesMut::with_capacity(ftyp_bytes.len() + moov_bytes.len());
        out.extend_from_slice(&ftyp_bytes);
        out.extend_from_slice(&moov_bytes);
        Ok(out.freeze())
    }

    fn take_overlapping(&self, start_ms: u64, end_ms: u64) -> Vec<&QueuedCue> {
        self.cues
            .iter()
            .filter(|c| c.start_ms < end_ms && c.end_ms() > start_ms)
            .collect()
    }

    /// Render a standalone WebVTT text segment covering `[start_ns, end_ns)`.
    pub fn render_webvtt_segment(&self, start_ns: u64, end_ns: u64) -> Bytes {
        let start_ms = start_ns / 1_000_000;
        let end_ms = (end_ns / 1_000_000).max(start_ms + 1);
        let cues = self
            .take_overlapping(start_ms, end_ms)
            .into_iter()
            .map(|c| {
                let text = String::from_utf8_lossy(&c.payload).into_owned();
                WebVttCue {
                    id: c.cue_id.clone(),
                    start_ms: c.start_ms,
                    end_ms: c.end_ms(),
                    settings: c.settings.clone(),
                    payload: text,
                }
            })
            .collect();
        let doc = WebVttDocument {
            header: None,
            blocks: Vec::new(),
            cues,
        };
        Bytes::from(doc.to_vtt())
    }

    /// Render a CMAF `[styp][moof][mdat]` subtitle segment covering `[start_ns, end_ns)`.
    ///
    /// For `wvtt`, partitions the segment at every overlapping cue boundary, emitting `vtte` for
    /// silent intervals and multiple `vttc` boxes inside a single sample for simultaneous cues.
    /// For `stpp`, emits XML-escaped `<p begin="..." end="...">` elements for every overlapping cue.
    pub fn render_cmaf_segment(
        &self,
        sequence_number: u32,
        start_ns: u64,
        end_ns: u64,
    ) -> Mp4AdapterResult<Bytes> {
        let start_ms = start_ns / 1_000_000;
        let end_ms = (end_ns / 1_000_000).max(start_ms + 1);
        let seg_dur = (end_ms - start_ms) as u32;
        let overlapping = self.take_overlapping(start_ms, end_ms);

        let mut payload = BytesMut::new();
        let mut trun_samples = Vec::new();

        match self.format {
            SubtitleFormat::WebVtt => {
                if overlapping.is_empty() {
                    let sample_bytes = WebVttSample::empty_cue().encode_to_bytes()?;
                    let len = u32::try_from(sample_bytes.len()).map_err(|_| {
                        Mp4AdapterError::InvalidFragment("subtitle sample too large".into())
                    })?;
                    payload.extend_from_slice(&sample_bytes);
                    trun_samples.push(TrunSample {
                        duration: Some(seg_dur),
                        size: Some(len),
                        flags: Some(SampleFlags::keyframe()),
                        composition_time_offset: None,
                    });
                } else {
                    let mut points = Vec::with_capacity(overlapping.len() * 2 + 2);
                    points.push(start_ms);
                    points.push(end_ms);
                    for c in &overlapping {
                        points.push(c.start_ms.max(start_ms));
                        points.push(c.end_ms().min(end_ms));
                    }
                    points.sort_unstable();
                    points.dedup();
                    for win in points.windows(2) {
                        let (t0, t1) = (win[0], win[1]);
                        if t1 <= t0 {
                            continue;
                        }
                        let active: Vec<WebVttCueBox> = overlapping
                            .iter()
                            .filter(|c| c.start_ms < t1 && c.end_ms() > t0)
                            .map(|c| WebVttCueBox {
                                id: c.cue_id.clone(),
                                settings: c.settings.clone(),
                                payload: String::from_utf8_lossy(&c.payload).into_owned(),
                                cue_time: None,
                            })
                            .collect();
                        let wvtt_sample = if active.is_empty() {
                            WebVttSample::empty_cue()
                        } else {
                            WebVttSample {
                                cues: active,
                                empty: false,
                            }
                        };
                        let sample_bytes = wvtt_sample.encode_to_bytes()?;
                        let len = u32::try_from(sample_bytes.len()).map_err(|_| {
                            Mp4AdapterError::InvalidFragment("subtitle sample too large".into())
                        })?;
                        payload.extend_from_slice(&sample_bytes);
                        trun_samples.push(TrunSample {
                            duration: Some((t1 - t0) as u32),
                            size: Some(len),
                            flags: Some(SampleFlags::keyframe()),
                            composition_time_offset: None,
                        });
                    }
                }
            }
            SubtitleFormat::TtmlImsc1 => {
                let body = if overlapping.is_empty() {
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><tt xmlns=\"{TTML_NAMESPACE}\"><body><div/></body></tt>"
                    )
                } else if overlapping.len() == 1
                    && let Some(doc) = validate_ttml_payload(&overlapping[0].payload)?
                {
                    doc
                } else {
                    let mut paragraphs = String::new();
                    for cue in &overlapping {
                        let text = String::from_utf8_lossy(&cue.payload);
                        let escaped = escape_xml_text(&text);
                        paragraphs.push_str("<p begin=\"");
                        paragraphs.push_str(&format_ttml_time(cue.start_ms));
                        paragraphs.push_str("\" end=\"");
                        paragraphs.push_str(&format_ttml_time(cue.end_ms()));
                        paragraphs.push_str("\">");
                        paragraphs.push_str(&escaped);
                        paragraphs.push_str("</p>");
                    }
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><tt xmlns=\"{TTML_NAMESPACE}\"><body><div>{paragraphs}</div></body></tt>"
                    )
                };
                let sample_bytes = Bytes::from(body);
                let len = u32::try_from(sample_bytes.len()).map_err(|_| {
                    Mp4AdapterError::InvalidFragment("subtitle sample too large".into())
                })?;
                payload.extend_from_slice(&sample_bytes);
                trun_samples.push(TrunSample {
                    duration: Some(seg_dur),
                    size: Some(len),
                    flags: Some(SampleFlags::keyframe()),
                    composition_time_offset: None,
                });
            }
        }

        let traf = TrackFragmentBox {
            tfhd: TrackFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                track_id: SUBTITLE_TRACK_ID,
                base_data_offset: None,
                sample_description_index: None,
                default_sample_duration: None,
                default_sample_size: None,
                default_sample_flags: None,
            },
            tfdt: Some(TrackFragmentDecodeTimeBox {
                full_header: FullBoxHeader::new(1, 0),
                base_media_decode_time: start_ms,
            }),
            truns: vec![TrackRunBox {
                full_header: FullBoxHeader::new(0, 0),
                sample_count: trun_samples.len() as u32,
                data_offset: Some(0),
                first_sample_flags: None,
                samples: trun_samples,
            }],
            sdtp: None,
            sbgp: Vec::new(),
            sgpd: Vec::new(),
            saiz: Vec::new(),
            saio: Vec::new(),
            senc: None,
        };
        let frag = encode_fmp4_fragment(
            sequence_number,
            vec![PreparedTraf {
                traf,
                payload_len: payload.len(),
            }],
            &payload,
        )?;
        let mut out = BytesMut::with_capacity(self.styp.len() + frag.len());
        out.extend_from_slice(&self.styp);
        out.extend_from_slice(&frag);
        Ok(out.freeze())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_single_ttml(payload: &[u8]) -> Mp4AdapterResult<String> {
        let mut seg = CmafSubtitleSegmenter::new(SubtitleFormat::TtmlImsc1, None)?;
        seg.push_sample(
            0,
            &TimedSubtitleSample {
                format: SubtitleFormat::TtmlImsc1,
                duration_ns: 1_000_000_000,
                cue_id: None,
                settings: None,
                language: None,
                payload: Bytes::copy_from_slice(payload),
            },
        );
        let bytes = seg.render_cmaf_segment(1, 0, 1_000_000_000)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn ttml_accepts_valid_xml_decl_and_bom_and_rejects_malformed_injection() {
        let with_decl = format!(
            "\u{feff}  <?xml version=\"1.0\" encoding=\"UTF-8\"?><tt xmlns=\"{TTML_NAMESPACE}\"><body><div><p>Hello &amp; world</p></div></body></tt>"
        );
        let rendered = render_single_ttml(with_decl.as_bytes()).unwrap();
        let expected_doc = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><tt xmlns=\"{TTML_NAMESPACE}\"><body><div><p>Hello &amp; world</p></div></body></tt>"
        );
        assert!(rendered.contains(&expected_doc), "{rendered}");
        assert!(!rendered.contains("&lt;?xml"), "{rendered}");

        let bare_tt = b"<tt><body><div><p>Raw ok</p></div></body></tt>";
        let bare_rendered = render_single_ttml(bare_tt).unwrap();
        assert!(
            bare_rendered.contains("<tt><body><div><p>Raw ok</p></div></body></tt>"),
            "{bare_rendered}"
        );

        let with_comment_and_pi = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!-- note --><?xml-stylesheet type=\"text/xsl\" href=\"s.xsl\"?><tt xmlns=\"{TTML_NAMESPACE}\"><body><div><p>With misc</p></div></body></tt>"
        );
        let misc_rendered = render_single_ttml(with_comment_and_pi.as_bytes()).unwrap();
        assert!(
            misc_rendered.contains(&with_comment_and_pi),
            "{misc_rendered}"
        );
        assert!(!misc_rendered.contains("&lt;!--"), "{misc_rendered}");

        for malformed in [
            b"<tt><unclosed>".as_slice(),
            b"<tt xmlns=\"http://www.w3.org/ns/ttml\"/> <evil/>",
            b"<tt><p>bad & text</p></tt>",
            b"<tt><!DOCTYPE x></tt>",
            b"<tt xmlns=\"http://evil.example/ns\"><body/></tt>",
            b"<?xml version=\"1.0\"",
            b"<tt\xff\xfe",
            "\u{feff}\u{feff}<tt/>".as_bytes(),
            "\u{feff} \u{feff}<tt/>".as_bytes(),
            "\u{feff}\u{feff}<?xml version=\"1.0\"?><tt/>".as_bytes(),
            b"<!-- note --><?xml version=\"1.0\"?><tt/>",
        ] {
            let err = render_single_ttml(malformed).unwrap_err();
            assert!(
                matches!(err, Mp4AdapterError::InvalidFragment(_)),
                "expected InvalidFragment for {malformed:?}, got {err:?}"
            );
        }

        // Non-TTML cue text (including `<ttfoo>` and `<?xml ...?><p>`) is safely escaped in `<p>`.
        let ttfoo = render_single_ttml(b"<ttfoo>not ttml</ttfoo>").unwrap();
        assert!(
            ttfoo.contains("&lt;ttfoo&gt;not ttml&lt;/ttfoo&gt;"),
            "{ttfoo}"
        );
        let xml_p = render_single_ttml(b"<?xml version=\"1.0\"?><p>hi</p>").unwrap();
        assert!(
            xml_p.contains("&lt;?xml version=&quot;1.0&quot;?&gt;&lt;p&gt;hi&lt;/p&gt;"),
            "{xml_p}"
        );
    }
}
