//! CMAF subtitle track segmentation for WebVTT (`.vtt` and `wvtt`) and IMSC1/TTML (`stpp`).

use std::num::NonZeroU32;

use bytes::{Bytes, BytesMut};
use media_core::{SubtitleFormat, TimedSubtitleSample};
use mp4_formats::{
    boxes::{
        ChunkOffsetBox, FileTypeBox, HandlerBox, HandlerType, MediaBox, MediaHeaderBox,
        MediaHeaderVariant, MediaInformationBox, MovieBox, MovieExtendsBox, MovieExtendsHeaderBox,
        MovieHeaderBox, SampleDescriptionBox, SampleEntry, SampleFlags, SampleSizeBox,
        SampleSizeMode, SampleTableBox, SampleToChunkBox, SubtitleMediaHeaderBox, TfhdFlags,
        TimeToSampleBox, TrackBox, TrackExtendsBox, TrackFragmentBox, TrackFragmentDecodeTimeBox,
        TrackFragmentHeaderBox, TrackHeaderBox, TrackRunBox, TrunSample, subtitle::WebVttSample,
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};
use webvtt_formats::{WebVttCue, WebVttDocument};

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

#[derive(Debug, Clone)]
struct QueuedCue {
    start_ms: u64,
    duration_ms: u64,
    cue_id: Option<String>,
    settings: Option<String>,
    payload: Bytes,
}

/// Pure Sans-I/O subtitle segmenter producing `.vtt` playlists segments and CMAF `wvtt`/`stpp` tracks.
#[derive(Debug, Clone)]
pub struct CmafSubtitleSegmenter {
    format: SubtitleFormat,
    language: Option<String>,
    cues: Vec<QueuedCue>,
    styp: Bytes,
}

impl CmafSubtitleSegmenter {
    pub fn new(format: SubtitleFormat, language: Option<String>) -> Mp4AdapterResult<Self> {
        Ok(Self {
            format,
            language,
            cues: Vec::new(),
            styp: encode_styp_box()?,
        })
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

    pub fn push_sample(&mut self, pts_ns: u64, sample: &TimedSubtitleSample) {
        self.cues.push(QueuedCue {
            start_ms: pts_ns / 1_000_000,
            duration_ms: (sample.duration_ns / 1_000_000).max(1),
            cue_id: sample.cue_id.clone(),
            settings: sample.settings.clone(),
            payload: sample.payload.clone(),
        });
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
        let tkhd = TrackHeaderBox::default_audio(SUBTITLE_TRACK_ID, 0);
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
            .filter(|c| {
                let c_end = c.start_ms.saturating_add(c.duration_ms);
                c.start_ms < end_ms && c_end > start_ms
            })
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
                    end_ms: c.start_ms.saturating_add(c.duration_ms),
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
        let sample_bytes = match self.format {
            SubtitleFormat::WebVtt => {
                if overlapping.is_empty() {
                    WebVttSample::empty_cue().encode_to_bytes()?
                } else {
                    let cue = overlapping[0];
                    let text = String::from_utf8_lossy(&cue.payload).into_owned();
                    WebVttSample::cue(cue.cue_id.clone(), cue.settings.clone(), text)
                        .encode_to_bytes()?
                }
            }
            SubtitleFormat::TtmlImsc1 => {
                let body = if let Some(cue) = overlapping.first() {
                    let text = String::from_utf8_lossy(&cue.payload);
                    if text.trim_start().starts_with("<tt") {
                        text.into_owned()
                    } else {
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><tt xmlns=\"{TTML_NAMESPACE}\"><body><div><p>{text}</p></div></body></tt>"
                        )
                    }
                } else {
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><tt xmlns=\"{TTML_NAMESPACE}\"><body><div/></body></tt>"
                    )
                };
                Bytes::from(body)
            }
        };
        let len = u32::try_from(sample_bytes.len())
            .map_err(|_| Mp4AdapterError::InvalidFragment("subtitle sample too large".into()))?;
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
                sample_count: 1,
                data_offset: Some(0),
                first_sample_flags: None,
                samples: vec![TrunSample {
                    duration: Some(seg_dur),
                    size: Some(len),
                    flags: Some(SampleFlags::keyframe()),
                    composition_time_offset: None,
                }],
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
                payload_len: sample_bytes.len(),
            }],
            &sample_bytes,
        )?;
        let mut out = BytesMut::with_capacity(self.styp.len() + frag.len());
        out.extend_from_slice(&self.styp);
        out.extend_from_slice(&frag);
        Ok(out.freeze())
    }
}
