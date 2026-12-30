//! Read-only ISO BMFF track inventory independent of playback track selection and decoders.

mod visual;
pub use visual::{
    SampleSapDescription, SampleSapGroup, SampleSapGroups, SampleVisualGroups, SapGroupError,
    VisualDescription, VisualGroupDefaults, VisualSampleGroups,
};

use std::ops::Range;

use bytes::Bytes;
use mp4_formats::{
    boxes::{
        Av2AlphaBinding, Av2AlphaRole, HandlerType, MovieBox, SampleEntry,
        SampleGroupDescriptionBox, TrackBox, TrackFragmentBox, TrackHeaderFlags,
        VisualSampleEntryHeader,
    },
    descriptors::ObjectTypeIndication,
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::{WireCodecError, WireDecode};
use yams_diagnostics::{Diagnostic, DiagnosticReport};

use crate::{
    demux::Mp4DemuxConfig,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{MAX_FILE_FRAGMENT_SAMPLES, decode_moof},
    track::{DecodedTrackConfig, decode_sample_entry},
};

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
            HandlerType::AuxiliaryVideo
            | HandlerType::Hint
            | HandlerType::Meta
            | HandlerType::Other(_) => Self::Unknown,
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
    ProRes,
    H264,
    Hevc,
    Vvc,
    Av1,
    Av2,
    Vp8,
    Vp9,
    Aac,
    Opus,
    /// MPEG-1 or MPEG-2 Audio. Only the elementary stream can confirm its layer.
    MpegAudio,
    Ac3,
    Eac3,
    Encrypted {
        original_format: FourCC,
    },
    Unknown(String),
}

/// Why a discovered MP4 track has no indexed media samples or cannot be played.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Mp4TrackCapabilityReason {
    /// The auxiliary video handler is intentionally non-presenting.
    AuxiliaryVideo,
    /// A single-track demuxer cannot present either member independently.
    Av2Alpha {
        role: Av2AlphaRole,
        valid: bool,
    },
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
    UnsupportedEssentialGroup {
        grouping_type: FourCC,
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

/// Container capabilities. A demuxable description may still lack a preview decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4TrackCapabilities {
    pub discovered: bool,
    pub indexed: bool,
    pub syntax_inspectable: bool,
    pub demux_supported: bool,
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
    /// Samples declared by the flat sample table and all associated fragment runs.
    pub sample_count: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub encrypted: bool,
    /// Structural linkage in MovieBox order, independent of decoder support.
    pub av2_alpha: Option<Av2AlphaBinding>,
    pub capabilities: Mp4TrackCapabilities,
    pub box_spans: Mp4TrackBoxSpans,
}

impl Mp4TrackInventory {
    pub(crate) fn add_fragment(&mut self, traf: &TrackFragmentBox) -> Mp4AdapterResult<()> {
        let count = declared_samples(traf);
        self.sample_count = self.sample_count.checked_add(count).ok_or_else(|| {
            Mp4AdapterError::InvalidFragment("track sample count overflow".into())
        })?;
        if let Some(grouping_type) = unsupported_essential_group(&traf.sgpd) {
            self.capabilities.demux_supported = false;
            self.capabilities.reason =
                Some(Mp4TrackCapabilityReason::UnsupportedEssentialGroup { grouping_type });
        }
        if self.sample_count > 0
            && matches!(
                self.capabilities.reason,
                Some(
                    Mp4TrackCapabilityReason::EmptyTrack
                        | Mp4TrackCapabilityReason::NoMediaFragmentsYet
                )
            )
        {
            self.capabilities.reason = None;
        }
        Ok(())
    }
}

/// Inventory of every declared track inside one `moov` box in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4MoovTrackInventory {
    pub init_box: usize,
    pub is_fragmented: bool,
    pub tracks: Vec<Mp4TrackInventory>,
}

impl Mp4MoovTrackInventory {
    /// Inventory a single complete captured moov, retaining absolute byte positions.
    pub fn from_moov_box(init_box: usize, start: u64, bytes: Bytes) -> Mp4AdapterResult<Self> {
        let (header, payload) = captured_payload(bytes, FourCC::MOOV)?;
        let payload_start = start
            .checked_add(header.header_size)
            .ok_or(Mp4FormatError::SizeOverflow("moov payload offset"))?;
        Self::from_moov_payload(init_box, payload_start, payload)
    }

    pub(crate) fn from_moov_payload(
        init_box: usize,
        payload_start: u64,
        payload: Bytes,
    ) -> Mp4AdapterResult<Self> {
        // Use the same MOV syntax as the tolerant inventory, retaining this
        // entry point's strict validation contract.
        let inventory = mp4_formats::boxes::moov::MovieInventory::read(payload)?;
        let absolute = |range: Range<usize>| -> Mp4FormatResult<Range<u64>> {
            let offset = |n: usize| {
                payload_start
                    .checked_add(n as u64)
                    .ok_or(Mp4FormatError::SizeOverflow("child box offset"))
            };
            Ok(offset(range.start)?..offset(range.end)?)
        };
        let mut spans = Vec::with_capacity(inventory.tracks.len());
        for item in inventory.tracks {
            if let Some(error) = item
                .entries
                .into_iter()
                .find_map(|entry| entry.error)
                .or(item.reference_error)
                .or(item.error)
            {
                return Err(error.into());
            }
            spans.push(Mp4TrackBoxSpans {
                trak_range: Some(absolute(item.range)?),
                stsd_range: item.stsd_range.map(absolute).transpose()?,
            });
        }
        let moov = inventory.movie;
        Ok(Self {
            init_box,
            is_fragmented: moov.has_mvex(),
            tracks: inventory_moov_tracks_with(&moov, &spans),
        })
    }

    /// Only populated tracks can play in flat files. Fragmented initializations may
    /// have no sample counts yet. Preserve file order within each enabled group.
    /// An absent candidate must disable the kind to prevent automatic selection of an
    /// incompatible description by the playback demuxer.
    pub fn demux_config(&self) -> Mp4DemuxConfig {
        let select = |kind| {
            self.tracks
                .iter()
                .filter(|track| {
                    track.kind == kind
                        && track.capabilities.demux_supported
                        && (self.is_fragmented || track.sample_count != 0)
                })
                .min_by_key(|track| !track.flags.enabled)
                .map(|track| track.track_id)
        };
        let video_track_id = select(Mp4TrackKind::Video);
        let audio_track_id = select(Mp4TrackKind::Audio);
        Mp4DemuxConfig {
            video_track_id,
            audio_track_id,
            include_video: video_track_id.is_some(),
            include_audio: audio_track_id.is_some(),
            cenc_keys: crate::cenc::CencKeyRing::default(),
            fallback_constant_iv: None,
            include_subtitles: false,
        }
    }
}

fn captured_payload(bytes: Bytes, expected: FourCC) -> Mp4FormatResult<(BoxHeader, Bytes)> {
    let (header, payload) = BoxHeader::decode_prefix(bytes)?;
    if header.box_type != expected {
        return Err(Mp4FormatError::UnexpectedBoxType {
            expected,
            actual: header.box_type,
        });
    }
    if let Some(size) = header.payload_size {
        let actual = payload.len() as u64;
        if actual < size {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: expected,
                expected: size,
                actual,
            });
        }
        if actual > size {
            return Err(WireCodecError::TrailingBytes((actual - size) as usize).into());
        }
    }
    Ok((header, payload))
}

/// Return one (source track ID, declared samples) pair per traf of a complete moof.
/// A track can have multiple trafs. The caller owns the initialization association.
pub fn fragment_sample_counts(bytes: Bytes) -> Mp4AdapterResult<Vec<(u32, u64)>> {
    let (_, payload) = captured_payload(bytes, FourCC::MOOF)?;
    let moof = decode_moof(payload, MAX_FILE_FRAGMENT_SAMPLES)?;
    Ok(counts_from_moof(&moof))
}

fn declared_samples(traf: &TrackFragmentBox) -> u64 {
    // The shared preflight limits the sum across *all* runs in this moof.
    traf.truns
        .iter()
        .map(|run| u64::from(run.sample_count))
        .sum()
}

pub(crate) fn counts_from_moof(moof: &mp4_formats::boxes::MovieFragmentBox) -> Vec<(u32, u64)> {
    moof.trafs
        .iter()
        .map(|traf| (traf.tfhd.track_id, declared_samples(traf)))
        .collect()
}

// Parsing the hierarchy does not implement its restricted sample transformations.
// Prefer reporting the actual group over its hierarchy when both are present.
pub(crate) fn unsupported_essential_group(groups: &[SampleGroupDescriptionBox]) -> Option<FourCC> {
    groups
        .iter()
        .filter(|group| group.is_essential())
        .map(|group| group.grouping_type)
        .min_by_key(|kind| *kind == FourCC::ESGH)
}

/// Enumerate every `moov/trak` in file order independently of playback selection and decoders.
pub fn inventory_moov_tracks(moov: &MovieBox) -> Vec<Mp4TrackInventory> {
    inventory_moov_tracks_with(moov, &[])
}

fn inventory_moov_tracks_with(
    moov: &MovieBox,
    spans: &[Mp4TrackBoxSpans],
) -> Vec<Mp4TrackInventory> {
    let alpha = moov.av2_alpha();
    moov.tracks
        .iter()
        .enumerate()
        .map(|(index, trak)| {
            let box_spans = spans.get(index).cloned().unwrap_or_default();
            inventory_single_track(moov, trak, box_spans, alpha.get(index).cloned())
        })
        .collect()
}

/// Missing dinf is common in otherwise self-contained MP4 files. Only
/// the implicit first entry can refer to this file in that case.
pub(crate) fn local_data(track: &TrackBox, entry: &SampleEntry) -> bool {
    let index = entry.data_reference_index();
    let Some(slot) = index.checked_sub(1) else {
        return false;
    };
    match &track.mdia.minf.dinf {
        None => index == 1,
        Some(dinf) => dinf
            .dref
            .entries
            .get(usize::from(slot))
            .is_some_and(|entry| entry.is_self_contained()),
    }
}

fn inventory_single_track(
    moov: &MovieBox,
    trak: &TrackBox,
    box_spans: Mp4TrackBoxSpans,
    av2_alpha: Option<Av2AlphaBinding>,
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
    let primary_decoded = primary.map(decode_sample_entry);
    let codec = primary.map_or_else(
        || Mp4TrackCodec::Unknown("Unknown".to_owned()),
        |entry| classify_sample_entry_codec(entry, primary_decoded.as_ref()),
    );

    let encrypted_entry = stbl
        .stsd
        .entries
        .iter()
        .find(|entry| is_encrypted_entry(entry));
    let encrypted = encrypted_entry.is_some();

    let (width, height) = extract_dimensions(kind, trak, primary, primary_decoded.as_ref());
    let (sample_rate, channels) = extract_audio_properties(primary, primary_decoded.as_ref());

    let essential = unsupported_essential_group(&stbl.sgpd);
    let (demux_supported, reason) = if let Some(grouping_type) = essential {
        (
            false,
            Some(Mp4TrackCapabilityReason::UnsupportedEssentialGroup { grouping_type }),
        )
    } else if stbl
        .stsd
        .entries
        .iter()
        .any(|entry| !local_data(trak, entry))
    {
        (
            false,
            Some(Mp4TrackCapabilityReason::InvalidDecoderConfig {
                code: "mp4.non_local_data".into(),
            }),
        )
    } else if let Some(binding) = &av2_alpha
        && !encrypted
    {
        (
            false,
            Some(Mp4TrackCapabilityReason::Av2Alpha {
                role: binding.role,
                valid: binding.issue.is_none(),
            }),
        )
    } else {
        classify_capability(
            kind,
            handler,
            handler_cc,
            stbl.stsd.entries.as_slice(),
            primary,
            primary_decoded.as_ref(),
            encrypted_entry,
            sample_count,
            moov.has_mvex(),
        )
    };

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
        sample_count: u64::from(sample_count),
        width,
        height,
        sample_rate,
        channels,
        encrypted,
        av2_alpha,
        capabilities: Mp4TrackCapabilities {
            discovered: true,
            indexed: false,
            // A registered VVC entry identifies the track, but the opaque
            // configuration does not establish length-prefixed NAL boundaries.
            syntax_inspectable: !matches!(primary, Some(SampleEntry::Vvc { .. })),
            demux_supported,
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

fn classify_sample_entry_codec(
    entry: &SampleEntry,
    decoded: Option<&crate::errors::Mp4AdapterResult<DecodedTrackConfig>>,
) -> Mp4TrackCodec {
    match entry {
        SampleEntry::ProRes { .. } => Mp4TrackCodec::ProRes,
        SampleEntry::Eac3 { .. } => Mp4TrackCodec::Eac3,
        SampleEntry::Avc { .. } => Mp4TrackCodec::H264,
        SampleEntry::Hevc { .. } => Mp4TrackCodec::Hevc,
        SampleEntry::Vvc { .. } => Mp4TrackCodec::Vvc,
        SampleEntry::Av1 { .. } => Mp4TrackCodec::Av1,
        SampleEntry::Av2 { .. } | SampleEntry::PreservedAv2(_) => Mp4TrackCodec::Av2,
        SampleEntry::Vp8 { .. } => Mp4TrackCodec::Vp8,
        SampleEntry::Vp9 { .. } => Mp4TrackCodec::Vp9,
        SampleEntry::Opus { .. } => Mp4TrackCodec::Opus,
        SampleEntry::Ac3 { .. } => Mp4TrackCodec::Ac3,
        SampleEntry::Mp4a { esds, .. } => match esds
            .es_descriptor
            .decoder_config
            .as_ref()
            .map(|dc| dc.object_type_indication)
        {
            Some(ObjectTypeIndication::Mpeg2Audio | ObjectTypeIndication::Mpeg1Audio) => {
                Mp4TrackCodec::MpegAudio
            }
            Some(oti) if oti.may_contain_aac() => match decoded {
                Some(Ok(_)) => Mp4TrackCodec::Aac,
                Some(Err(Mp4AdapterError::UnsupportedAudioObjectType { aot })) => {
                    Mp4TrackCodec::Unknown(format!("MPEG-4 Audio (AOT {aot})"))
                }
                _ if oti == ObjectTypeIndication::Mpeg4Audio => {
                    Mp4TrackCodec::Unknown("MPEG-4 Audio".to_owned())
                }
                // The MPEG-2 AAC profile OTIs themselves identify AAC.
                _ => Mp4TrackCodec::Aac,
            },
            Some(other) => Mp4TrackCodec::Unknown(format!("mp4a (OTI 0x{:02X})", u8::from(other))),
            None => Mp4TrackCodec::Unknown("mp4a".to_owned()),
        },
        SampleEntry::Wvtt { .. } => Mp4TrackCodec::Unknown("wvtt".to_owned()),
        SampleEntry::Stpp { .. } => Mp4TrackCodec::Unknown("stpp".to_owned()),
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
        SampleEntry::PreservedAv2(source) => visual_header(source.entry()),
        SampleEntry::ProRes { visual, .. }
        | SampleEntry::Avc { visual, .. }
        | SampleEntry::Hevc { visual, .. }
        | SampleEntry::Vvc { visual, .. }
        | SampleEntry::Av2 { visual, .. }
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
            .is_some_and(|dc| dc.object_type_indication.may_contain_aac());
        // Never use AudioSampleEntry rate as a fallback for undecoded AAC, and never treat
        // the version 0 AudioSampleEntry.channel_count (often placeholder 2) as trustworthy.
        let sample_rate = (!is_aac_oti && audio.sample_rate_hz > 0).then_some(audio.sample_rate_hz);
        let channels = if (audio.version == 2 || audio.is_iso_v1()) && audio.channel_count > 0 {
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
    if let Mp4AdapterError::UnsupportedEsdsObjectType { oti } = err {
        return Mp4TrackCapabilityReason::UnsupportedEsdsObjectType {
            object_type_indication: *oti,
        };
    }
    match entry {
        SampleEntry::Encrypted { sinf, .. } => Mp4TrackCapabilityReason::Encrypted {
            sample_entry: entry.format(),
            original_format: Some(sinf.frma.data_format),
        },
        SampleEntry::Mp4a { .. }
            if matches!(err, Mp4AdapterError::UnsupportedAudioObjectType { .. }) =>
        {
            Mp4TrackCapabilityReason::UnsupportedSampleEntry {
                fourcc: entry.format(),
            }
        }
        SampleEntry::ProRes { .. }
        | SampleEntry::Vvc { .. }
        | SampleEntry::Av2 { .. }
        | SampleEntry::PreservedAv2(_)
        | SampleEntry::Unknown { .. } => Mp4TrackCapabilityReason::UnsupportedSampleEntry {
            fourcc: entry.format(),
        },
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
    if handler == HandlerType::AuxiliaryVideo {
        return (false, Some(Mp4TrackCapabilityReason::AuxiliaryVideo));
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
                if !decoded.matches_handler(handler) {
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
    } else if sample_count == 0 {
        Some(Mp4TrackCapabilityReason::NoMediaFragmentsYet)
    } else {
        None
    };
    (true, reason)
}
