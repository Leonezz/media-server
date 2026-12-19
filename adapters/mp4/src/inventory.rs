//! Read-only ISO BMFF track inventory independent of playback track selection and decoders.

use std::ops::Range;

use mp4_formats::{
    boxes::{
        HandlerType, MovieBox, SampleEntry, TrackBox, TrackHeaderFlags, VisualSampleEntryHeader,
    },
    descriptors::ObjectTypeIndication,
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::{ByteReader, WireDecode};
use yams_diagnostics::{Diagnostic, DiagnosticReport};

use crate::track::{DecodedTrackConfig, decode_sample_entry};

const MAX_SCAN_CHILD_BOXES: usize = 65_536;

/// Coarse handler classification used by the inventory without misclassifying unknown handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mp4TrackKind {
    Video,
    Audio,
    Unknown,
}

impl From<HandlerType> for Mp4TrackKind {
    #[inline]
    fn from(handler: HandlerType) -> Self {
        match handler {
            HandlerType::Video => Self::Video,
            HandlerType::Audio => Self::Audio,
            HandlerType::Hint | HandlerType::Meta | HandlerType::Other(_) => Self::Unknown,
        }
    }
}

/// Decoded `tkhd.flags` bits (ISO/IEC 14496-12 §8.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mp4TrackFlags {
    pub raw: u32,
    pub enabled: bool,
    pub in_movie: bool,
    pub in_preview: bool,
}

impl Mp4TrackFlags {
    #[inline]
    pub const fn from_raw(raw: u32) -> Self {
        Self {
            raw,
            enabled: (raw & TrackHeaderFlags::ENABLED) != 0,
            in_movie: (raw & TrackHeaderFlags::IN_MOVIE) != 0,
            in_preview: (raw & TrackHeaderFlags::IN_PREVIEW) != 0,
        }
    }
}

/// Identified codec or sample entry classification without falsely inferring AAC from `mp4a`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Mp4TrackCodec {
    H264,
    Hevc,
    Av1,
    Vp8,
    Vp9,
    Aac,
    Opus,
    Mp3,
    Ac3,
    Eac3,
    Encrypted { original_format: FourCC },
    Unknown(String),
}

/// Why a discovered MP4 track has no indexed media samples or cannot be played.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Mp4TrackCapabilityReason {
    Encrypted {
        sample_entry: FourCC,
        original_format: Option<FourCC>,
    },
    UnknownHandler {
        handler: FourCC,
    },
    EmptySampleDescription,
    UnsupportedEsdsObjectType {
        object_type_indication: u8,
    },
    UnsupportedSampleEntry {
        fourcc: FourCC,
    },
    HandlerSampleEntryMismatch {
        handler: FourCC,
        sample_entry: FourCC,
    },
    InvalidDecoderConfig {
        code: String,
    },
    SkippedByPlaybackSelection,
    EmptyTrack,
    NoMediaFragmentsYet,
}

/// Capability summary separating discovery, sample indexing, syntax inspection, and playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4TrackCapabilities {
    pub discovered: bool,
    pub indexed: bool,
    pub syntax_inspectable: bool,
    pub playback_supported: bool,
    pub reason: Option<Mp4TrackCapabilityReason>,
}

/// Absolute byte spans for a `trak` box and its `stsd` sample description box inside the source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mp4TrackBoxSpans {
    pub trak_range: Option<Range<u64>>,
    pub stsd_range: Option<Range<u64>>,
}

/// Trustworthy container metadata extracted for a single `moov/trak` in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4TrackInventory {
    pub track_id: u32,
    pub flags: Mp4TrackFlags,
    pub alternate_group: i16,
    pub kind: Mp4TrackKind,
    pub handler_fourcc: [u8; 4],
    pub handler_name: Option<String>,
    pub sample_entry_fourcc: Option<[u8; 4]>,
    pub esds_object_type_indication: Option<u8>,
    pub codec: Mp4TrackCodec,
    pub language: Option<String>,
    pub timescale: u32,
    pub duration_ticks: Option<u64>,
    pub duration_ms: Option<u64>,
    pub sample_count: u32,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub encrypted: bool,
    pub capabilities: Mp4TrackCapabilities,
    pub box_spans: Mp4TrackBoxSpans,
}

/// Inventory of every declared track inside one `moov` box in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4MoovTrackInventory {
    pub init_box: usize,
    pub is_fragmented: bool,
    pub tracks: Vec<Mp4TrackInventory>,
}

/// Enumerate every `moov/trak` in file order independently of playback selection and decoders.
pub fn inventory_moov_tracks(moov: &MovieBox) -> Vec<Mp4TrackInventory> {
    inventory_moov_tracks_with(moov, moov.has_mvex(), false, &[])
}

pub(crate) fn inventory_moov_tracks_with(
    moov: &MovieBox,
    is_fragmented: bool,
    has_fragments: bool,
    spans: &[Mp4TrackBoxSpans],
) -> Vec<Mp4TrackInventory> {
    moov.tracks
        .iter()
        .enumerate()
        .map(|(index, trak)| {
            let box_spans = spans.get(index).cloned().unwrap_or_default();
            inventory_single_track(moov, trak, is_fragmented, has_fragments, box_spans)
        })
        .collect()
}

fn inventory_single_track(
    moov: &MovieBox,
    trak: &TrackBox,
    is_fragmented: bool,
    has_fragments: bool,
    box_spans: Mp4TrackBoxSpans,
) -> Mp4TrackInventory {
    let track_id = trak.tkhd.track_id;
    let flags = Mp4TrackFlags::from_raw(trak.tkhd.full_header.flags);
    let alternate_group = trak.tkhd.alternate_group;
    let handler = trak.mdia.hdlr.handler_type;
    let handler_cc: FourCC = handler.into();
    let handler_fourcc = *handler_cc.as_bytes();
    let handler_name = Some(trak.mdia.hdlr.name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let kind = Mp4TrackKind::from(handler);

    let stbl = &trak.mdia.minf.stbl;
    let sample_count = stbl.stsz.sample_count();
    let timescale = trak.mdia.mdhd.timescale.get();
    let duration_ticks = declared_track_duration_ticks(trak, sample_count);
    let duration_ms = duration_ticks.and_then(|ticks| {
        u64::try_from(u128::from(ticks).saturating_mul(1000) / u128::from(timescale)).ok()
    });
    let language = extract_language(trak.mdia.mdhd.language);

    let primary = primary_sample_entry(moov, trak);
    let sample_entry_fourcc = primary.map(|entry| *entry.format().as_bytes());
    let esds_object_type_indication = primary.and_then(extract_esds_oti);
    let codec = primary.map_or_else(
        || Mp4TrackCodec::Unknown("Unknown".to_owned()),
        classify_sample_entry_codec,
    );

    let encrypted_entry = stbl
        .stsd
        .entries
        .iter()
        .find(|entry| is_encrypted_entry(entry));
    let encrypted = encrypted_entry.is_some();

    let primary_decoded = primary.map(decode_sample_entry);
    let (width, height) = extract_dimensions(kind, trak, primary, primary_decoded.as_ref());
    let (sample_rate, channels) = extract_audio_properties(primary, primary_decoded.as_ref());

    let (playback_supported, reason) = classify_capability(
        kind,
        handler,
        handler_cc,
        stbl.stsd.entries.as_slice(),
        primary,
        primary_decoded.as_ref(),
        encrypted_entry,
        sample_count,
        is_fragmented,
        has_fragments,
    );

    Mp4TrackInventory {
        track_id,
        flags,
        alternate_group,
        kind,
        handler_fourcc,
        handler_name,
        sample_entry_fourcc,
        esds_object_type_indication,
        codec,
        language,
        timescale,
        duration_ticks,
        duration_ms,
        sample_count,
        width,
        height,
        sample_rate,
        channels,
        encrypted,
        capabilities: Mp4TrackCapabilities {
            discovered: true,
            indexed: false,
            syntax_inspectable: true,
            playback_supported,
            reason,
        },
        box_spans,
    }
}

fn primary_sample_entry<'a>(moov: &MovieBox, trak: &'a TrackBox) -> Option<&'a SampleEntry> {
    let stbl = &trak.mdia.minf.stbl;
    let trex = moov
        .mvex
        .as_ref()
        .and_then(|mvex| mvex.trex_for_track(trak.tkhd.track_id));
    let desc_index = stbl
        .stsc
        .entries
        .first()
        .filter(|_| stbl.stsz.sample_count() != 0)
        .map(|entry| entry.sample_description_index.get())
        .or_else(|| trex.map(|t| t.default_sample_description_index))
        .unwrap_or(1);
    usize::try_from(desc_index.checked_sub(1)?)
        .ok()
        .and_then(|idx| stbl.stsd.entries.get(idx))
        .or_else(|| stbl.stsd.entries.first())
}

fn is_encrypted_entry(entry: &SampleEntry) -> bool {
    matches!(entry, SampleEntry::Encrypted { .. })
        || matches!(
            entry.format().as_bytes(),
            b"encv" | b"enca" | b"encs" | b"enct"
        )
}

fn extract_esds_oti(entry: &SampleEntry) -> Option<u8> {
    match entry {
        SampleEntry::Mp4a { esds, .. } => esds
            .es_descriptor
            .decoder_config
            .as_ref()
            .map(|dc| u8::from(dc.object_type_indication)),
        _ => None,
    }
}

fn classify_sample_entry_codec(entry: &SampleEntry) -> Mp4TrackCodec {
    match entry {
        SampleEntry::Avc { .. } => Mp4TrackCodec::H264,
        SampleEntry::Hevc { .. } => Mp4TrackCodec::Hevc,
        SampleEntry::Av1 { .. } => Mp4TrackCodec::Av1,
        SampleEntry::Vp8 { .. } => Mp4TrackCodec::Vp8,
        SampleEntry::Vp9 { .. } => Mp4TrackCodec::Vp9,
        SampleEntry::Opus { .. } => Mp4TrackCodec::Opus,
        SampleEntry::Mp4a { esds, .. } => match esds
            .es_descriptor
            .decoder_config
            .as_ref()
            .map(|dc| dc.object_type_indication)
        {
            Some(oti) if oti.is_aac() => Mp4TrackCodec::Aac,
            Some(ObjectTypeIndication::Mp3 | ObjectTypeIndication::Mp3Mpeg1) => Mp4TrackCodec::Mp3,
            Some(other) => Mp4TrackCodec::Unknown(format!("mp4a (OTI 0x{:02X})", u8::from(other))),
            None => Mp4TrackCodec::Unknown("mp4a".to_owned()),
        },
        SampleEntry::Encrypted { sinf, .. } => Mp4TrackCodec::Encrypted {
            original_format: sinf.frma.data_format,
        },
        SampleEntry::Unknown { format, .. } => match format.as_bytes() {
            b"ac-3" => Mp4TrackCodec::Ac3,
            b"ec-3" => Mp4TrackCodec::Eac3,
            _ => Mp4TrackCodec::Unknown(format.to_string()),
        },
    }
}

fn extract_language(lang: [u8; 3]) -> Option<String> {
    if lang.iter().all(u8::is_ascii_lowercase) && lang != *b"und" {
        String::from_utf8(lang.to_vec()).ok()
    } else {
        None
    }
}

fn declared_track_duration_ticks(trak: &TrackBox, sample_count: u32) -> Option<u64> {
    let mdhd = &trak.mdia.mdhd;
    let unknown_sentinel = match mdhd.full_header.version {
        0 => u64::from(u32::MAX),
        1 => u64::MAX,
        _ => u64::MAX,
    };
    if mdhd.duration != 0 && mdhd.duration != unknown_sentinel {
        return Some(mdhd.duration);
    }
    if sample_count > 0 {
        let sum = trak
            .mdia
            .minf
            .stbl
            .stts
            .entries
            .iter()
            .fold(0u64, |acc, entry| {
                acc.saturating_add(
                    u64::from(entry.sample_count).saturating_mul(u64::from(entry.sample_delta)),
                )
            });
        if sum > 0 {
            return Some(sum);
        }
    }
    None
}

fn visual_header(entry: &SampleEntry) -> Option<&VisualSampleEntryHeader> {
    match entry {
        SampleEntry::Avc { visual, .. }
        | SampleEntry::Hevc { visual, .. }
        | SampleEntry::Av1 { visual, .. }
        | SampleEntry::Vp8 { visual, .. }
        | SampleEntry::Vp9 { visual, .. } => Some(visual),
        SampleEntry::Encrypted {
            visual: Some(visual),
            ..
        } => Some(visual),
        _ => None,
    }
}

fn extract_dimensions(
    kind: Mp4TrackKind,
    trak: &TrackBox,
    primary: Option<&SampleEntry>,
    primary_decoded: Option<&crate::errors::Mp4AdapterResult<DecodedTrackConfig>>,
) -> (Option<u32>, Option<u32>) {
    if let Some(Ok(DecodedTrackConfig::Video { width, height, .. })) = primary_decoded
        && (width.is_some() || height.is_some())
    {
        return (*width, *height);
    }
    if let Some(visual) = primary.and_then(visual_header)
        && visual.width > 0
        && visual.height > 0
    {
        return (
            Some(u32::from(visual.width)),
            Some(u32::from(visual.height)),
        );
    }
    if kind == Mp4TrackKind::Video && trak.tkhd.width_px() > 0 && trak.tkhd.height_px() > 0 {
        return (
            Some(u32::from(trak.tkhd.width_px())),
            Some(u32::from(trak.tkhd.height_px())),
        );
    }
    (None, None)
}

fn extract_audio_properties(
    primary: Option<&SampleEntry>,
    primary_decoded: Option<&crate::errors::Mp4AdapterResult<DecodedTrackConfig>>,
) -> (Option<u32>, Option<u16>) {
    if let Some(Ok(DecodedTrackConfig::Audio { format, .. })) = primary_decoded {
        return (
            Some(format.sample_rate.as_hz()),
            Some(u16::from(format.channels.count())),
        );
    }
    if let Some(SampleEntry::Mp4a {
        audio, esds, chnl, ..
    }) = primary
    {
        let is_aac_oti = esds
            .es_descriptor
            .decoder_config
            .as_ref()
            .is_some_and(|dc| dc.object_type_indication.is_aac());
        // Never use AudioSampleEntry rate as a fallback for undecoded AAC, and never treat
        // ISO 14496-14 v0/v1 AudioSampleEntry.channel_count (often placeholder 2) as trustworthy.
        let sample_rate = (!is_aac_oti && audio.sample_rate_hz > 0).then_some(audio.sample_rate_hz);
        let channels = if audio.version == 2 && audio.channel_count > 0 {
            Some(audio.channel_count)
        } else {
            chnl.as_ref().and_then(|layout| {
                if (layout.stream_structure & 0x01) != 0
                    && layout.defined_layout == Some(0)
                    && !layout.positions.is_empty()
                {
                    u16::try_from(layout.positions.len()).ok()
                } else {
                    None
                }
            })
        };
        return (sample_rate, channels);
    }
    (None, None)
}

fn reason_for_entry_error(
    entry: &SampleEntry,
    err: &crate::errors::Mp4AdapterError,
) -> Mp4TrackCapabilityReason {
    match entry {
        SampleEntry::Encrypted { sinf, .. } => Mp4TrackCapabilityReason::Encrypted {
            sample_entry: entry.format(),
            original_format: Some(sinf.frma.data_format),
        },
        SampleEntry::Mp4a { esds, .. }
            if esds
                .es_descriptor
                .decoder_config
                .as_ref()
                .is_some_and(|dc| !dc.object_type_indication.is_aac()) =>
        {
            let oti = esds
                .es_descriptor
                .decoder_config
                .as_ref()
                .expect("checked above")
                .object_type_indication;
            Mp4TrackCapabilityReason::UnsupportedEsdsObjectType {
                object_type_indication: u8::from(oti),
            }
        }
        SampleEntry::Unknown { format, .. } => {
            Mp4TrackCapabilityReason::UnsupportedSampleEntry { fourcc: *format }
        }
        _ => {
            let code = DiagnosticReport::capture(err)
                .with_fallback(err.diagnostic_or("mp4.decode_description"))
                .code()
                .to_owned();
            Mp4TrackCapabilityReason::InvalidDecoderConfig { code }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_capability(
    kind: Mp4TrackKind,
    handler: HandlerType,
    handler_cc: FourCC,
    entries: &[SampleEntry],
    primary: Option<&SampleEntry>,
    primary_decoded: Option<&crate::errors::Mp4AdapterResult<DecodedTrackConfig>>,
    encrypted_entry: Option<&SampleEntry>,
    sample_count: u32,
    is_fragmented: bool,
    has_fragments: bool,
) -> (bool, Option<Mp4TrackCapabilityReason>) {
    if let Some(entry) = encrypted_entry {
        let original_format = match entry {
            SampleEntry::Encrypted { sinf, .. } => Some(sinf.frma.data_format),
            _ => None,
        };
        return (
            false,
            Some(Mp4TrackCapabilityReason::Encrypted {
                sample_entry: entry.format(),
                original_format,
            }),
        );
    }
    if kind == Mp4TrackKind::Unknown {
        return (
            false,
            Some(Mp4TrackCapabilityReason::UnknownHandler {
                handler: handler_cc,
            }),
        );
    }
    let Some(primary_entry) = primary else {
        return (
            false,
            Some(Mp4TrackCapabilityReason::EmptySampleDescription),
        );
    };
    if let Some(oti) = extract_esds_oti(primary_entry)
        && !ObjectTypeIndication::from(oti).is_aac()
    {
        return (
            false,
            Some(Mp4TrackCapabilityReason::UnsupportedEsdsObjectType {
                object_type_indication: oti,
            }),
        );
    }
    if let SampleEntry::Unknown { format, .. } = primary_entry {
        return (
            false,
            Some(Mp4TrackCapabilityReason::UnsupportedSampleEntry { fourcc: *format }),
        );
    }

    for entry in entries {
        let owned;
        let result = if std::ptr::eq(entry, primary_entry) {
            match primary_decoded {
                Some(res) => res,
                None => {
                    owned = decode_sample_entry(entry);
                    &owned
                }
            }
        } else {
            owned = decode_sample_entry(entry);
            &owned
        };
        match result {
            Ok(decoded) => {
                let matches_handler = matches!(
                    (handler, decoded),
                    (HandlerType::Video, DecodedTrackConfig::Video { .. })
                        | (HandlerType::Audio, DecodedTrackConfig::Audio { .. })
                );
                if !matches_handler {
                    return (
                        false,
                        Some(Mp4TrackCapabilityReason::HandlerSampleEntryMismatch {
                            handler: handler_cc,
                            sample_entry: entry.format(),
                        }),
                    );
                }
            }
            Err(err) => return (false, Some(reason_for_entry_error(entry, err))),
        }
    }

    let reason = if sample_count == 0 && !is_fragmented {
        Some(Mp4TrackCapabilityReason::EmptyTrack)
    } else if sample_count == 0 && is_fragmented && !has_fragments {
        Some(Mp4TrackCapabilityReason::NoMediaFragmentsYet)
    } else {
        None
    };
    (true, reason)
}

/// Header-only scan locating every `moov/trak` and its `mdia/minf/stbl/stsd` byte range.
/// Never builds a syntax tree or reads sample tables.
pub(crate) fn scan_moov_track_spans(
    moov_payload: &[u8],
    moov_payload_start: u64,
) -> Vec<Mp4TrackBoxSpans> {
    let mut out = Vec::new();
    for_each_child_box(moov_payload, |box_type, box_range, payload_range| {
        if box_type != FourCC::TRAK {
            return;
        }
        let abs_start = moov_payload_start.checked_add(box_range.start as u64);
        let abs_end = moov_payload_start.checked_add(box_range.end as u64);
        let trak_range = abs_start.zip(abs_end).map(|(s, e)| s..e);
        let trak_payload_start = moov_payload_start.checked_add(payload_range.start as u64);
        let trak_payload = &moov_payload[payload_range];
        let stsd_range = trak_payload_start.and_then(|base| {
            find_nested_box_range(
                trak_payload,
                base,
                &[FourCC::MDIA, FourCC::MINF, FourCC::STBL, FourCC::STSD],
            )
        });
        out.push(Mp4TrackBoxSpans {
            trak_range,
            stsd_range,
        });
    });
    out
}

fn find_nested_box_range(
    parent_payload: &[u8],
    parent_payload_start: u64,
    path: &[FourCC],
) -> Option<Range<u64>> {
    let (&target, rest) = path.split_first()?;
    let mut found = None;
    for_each_child_box(parent_payload, |box_type, box_range, payload_range| {
        if found.is_some() || box_type != target {
            return;
        }
        if rest.is_empty() {
            if let (Some(start), Some(end)) = (
                parent_payload_start.checked_add(box_range.start as u64),
                parent_payload_start.checked_add(box_range.end as u64),
            ) {
                found = Some(start..end);
            }
        } else if let Some(child_base) =
            parent_payload_start.checked_add(payload_range.start as u64)
        {
            found = find_nested_box_range(&parent_payload[payload_range], child_base, rest);
        }
    });
    found
}

fn for_each_child_box(bytes: &[u8], mut f: impl FnMut(FourCC, Range<usize>, Range<usize>)) {
    let mut offset = 0usize;
    let mut count = 0usize;
    while offset < bytes.len() && count < MAX_SCAN_CHILD_BOXES {
        let slice = &bytes[offset..];
        let mut reader = ByteReader::from_slice(slice);
        let Ok(hdr) = BoxHeader::decode(&mut reader) else {
            break;
        };
        let Ok(header_size) = usize::try_from(hdr.header_size) else {
            break;
        };
        if header_size == 0 || header_size > slice.len() {
            break;
        }
        let payload_len = match hdr.payload_size {
            Some(sz) => {
                let Ok(len) = usize::try_from(sz) else {
                    break;
                };
                len
            }
            None => slice.len() - header_size,
        };
        let Some(total) = header_size.checked_add(payload_len) else {
            break;
        };
        let Some(box_end) = offset.checked_add(total) else {
            break;
        };
        if box_end > bytes.len() {
            break;
        }
        let payload_start = offset + header_size;
        f(hdr.box_type, offset..box_end, payload_start..box_end);
        offset = box_end;
        count += 1;
        if hdr.payload_size.is_none() {
            break;
        }
    }
}
