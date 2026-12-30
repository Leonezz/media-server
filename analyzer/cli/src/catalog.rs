//! Host discovery uses the same provider lists as ingestion and capture.
use analyzer_core::{AnalysisSession, CodecKind, FrameKind, MediaFrame, MediaTrack, TrackKind};
use analyzer_inputs::{MatroskaSession, OggSession, analyzers, codecs, detect};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    ProbeError,
    output::{Format, Report},
    selection,
};

pub fn codec_name(codec: &CodecKind) -> Option<String> {
    codec.id().map(|id| id.0.as_str().to_ascii_lowercase())
}

pub fn presentation_available(s: &AnalysisSession, t: &MediaTrack) -> bool {
    // Some providers establish picture identity only for samples that
    // require it, such as AVC sequences with picture-adaptive fields.
    // The container may identify a codec but leave its sample framing
    // opaque. Installed views alone cannot supply an index for that track.
    let graph = s.presentation();
    t.codec
        .id()
        .filter(|_| {
            s.track_capabilities(t.id)
                .is_none_or(|c| c.syntax_inspectable)
        })
        .zip(s.queries().analyzers())
        .is_some_and(|(id, providers)| {
            providers
                .views(id)
                .iter()
                .any(|v| v.kind == analyzer_core::ViewKind::Presentation)
        })
        || (t.kind == TrackKind::Video
            && !graph.pictures().is_empty()
            && s.track_frames(t.id).iter().any(|&id| {
                graph.actions_for_record(id).any(|action| {
                    matches!(
                        action.kind,
                        analyzer_core::presentation::ActionKind::Reconstruct(_)
                    )
                })
            }))
}

/// Eligibility is a property of the provider and its input. Only an
/// actual decode (doctor --decode) can verify a specific media record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    NotApplicable,
    #[cfg(not(feature = "deep-analysis"))]
    NotBuilt,
    #[cfg(feature = "deep-analysis")]
    NotImplemented,
    MissingPrerequisite,
    UnsupportedConfiguration,
    #[cfg(feature = "deep-analysis")]
    BudgetExceeded,
    #[cfg(feature = "deep-analysis")]
    UnverifiedReconstruction,
    #[cfg(feature = "deep-analysis")]
    UnverifiedPictureHash,
    #[cfg(feature = "deep-analysis")]
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Decode,
    #[cfg(feature = "deep-analysis")]
    CheckActions,
    DeepSyntax,
}

fn provider(kind: TrackKind, codec: &CodecKind, operation: Operation) -> Availability {
    use Availability::*;
    if !matches!(kind, TrackKind::Video | TrackKind::Audio) {
        return NotApplicable;
    }
    #[cfg(not(feature = "deep-analysis"))]
    {
        let _ = (codec, operation);
        NotBuilt
    }
    #[cfg(feature = "deep-analysis")]
    {
        let Some(id) = codec.id() else {
            return NotImplemented;
        };
        let playback = analyzer_decode::playback();
        let inspector = match kind {
            TrackKind::Audio => playback
                .audio_provider(id)
                .map(|p| p.inspect_unit.is_some()),
            TrackKind::Video => playback
                .video_provider(id)
                .map(|p| p.inspect_unit.is_some()),
            _ => None,
        };
        match (inspector, operation) {
            (None, _) | (Some(false), Operation::DeepSyntax) => NotImplemented,
            _ => Available,
        }
    }
}

fn media_status(
    s: &AnalysisSession,
    t: &MediaTrack,
    record: Option<&MediaFrame>,
    operation: Operation,
) -> Availability {
    let status = provider(t.kind, &t.codec, operation);
    if status != Availability::Available {
        return status;
    }
    if s.indexed_samples(t.id) == 0 {
        return Availability::MissingPrerequisite;
    }
    if s.track_capabilities(t.id)
        .is_some_and(|capabilities| match operation {
            Operation::Decode => !record.map_or(capabilities.preview_compatible, |frame| {
                analyzer_inputs::record_preview_compatible(s, frame)
            }),
            #[cfg(feature = "deep-analysis")]
            Operation::CheckActions => {
                !record.is_some_and(|frame| analyzer_inputs::record_actions_compatible(s, frame))
            }
            Operation::DeepSyntax => !capabilities.syntax_inspectable,
        })
    {
        return Availability::UnsupportedConfiguration;
    }
    Availability::Available
}

fn record_status(s: &AnalysisSession, frame: &MediaFrame, operation: Operation) -> Availability {
    if !matches!(
        frame.kind,
        FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
    ) {
        return Availability::NotApplicable;
    }
    let frame = match s.presentation().continuation_of(frame) {
        Some(_) if operation != Operation::DeepSyntax => return Availability::NotApplicable,
        Some(owner) => match s.frame(owner) {
            Some(first) => first,
            None => return Availability::MissingPrerequisite,
        },
        None => frame,
    };
    let Some(track) = s.track(frame.track_id) else {
        return Availability::MissingPrerequisite;
    };
    let status = media_status(s, track, Some(frame), operation);
    let status = if status == Availability::Available && frame.codec != track.codec {
        provider(track.kind, &frame.codec, operation)
    } else {
        status
    };
    #[cfg(feature = "deep-analysis")]
    if status == Availability::Available
        && let Some(check) = frame
            .codec
            .id()
            .and_then(|id| analyzer_decode::playback().video_provider(id))
            .and_then(|provider| provider.accepts_configuration)
        && !check(s, frame)
    {
        use analyzer_core::presentation::{ActionKind, MissingDependency};
        if s.presentation().actions_for_record(frame.id).any(|a| {
            matches!(
                a.kind,
                ActionKind::Unresolved(
                    MissingDependency::MissingPayload | MissingDependency::UnpairedField
                )
            )
        }) {
            return Availability::MissingPrerequisite;
        }
        return Availability::UnsupportedConfiguration;
    }
    status
}

#[cfg(feature = "deep-analysis")]
pub(super) fn action_decode_status(s: &AnalysisSession, frame: &MediaFrame) -> Availability {
    record_status(s, frame, Operation::CheckActions)
}

pub fn decode_status(s: &AnalysisSession, frame: &MediaFrame) -> Availability {
    record_status(s, frame, Operation::Decode)
}

pub fn track_row(s: &AnalysisSession, t: &MediaTrack, verbose: bool) -> Value {
    let mut row = json!({
        "track":t.id, "source_track_id":t.source_track_id, "kind":t.kind,
        "codec":codec_name(&t.codec), "presentation_index":presentation_available(s,t), "records":s.track_frames(t.id).len(),
        "indexed_samples":s.indexed_samples(t.id), "timescale":t.timescale,
        "width":t.width, "height":t.height, "sample_rate":t.sample_rate, "channels":t.channels,
    });
    if verbose {
        row["gop"] = json!(s.track_gop_stats(t.id));
        row["init_packet"] = json!(t.init_packet);
        if let Some(c) = s.track_capabilities(t.id) {
            row["capabilities"] = json!(c);
        }
        if let Some(stream) = s.ogg_stream(t.id) {
            row["ogg"] = json!({
                "serial":stream.serial, "link":stream.link, "codec":stream.codec,
                "bos_page":stream.beginning, "eos_page":stream.end
            });
        }
        if let Some(detail) = s.matroska_track(t.id) {
            row["matroska"] = json!({
                "number":detail.number,"uid":detail.uid,"track_type":detail.track_type,
                "codec_id":detail.codec_id,"language":detail.language,"name":detail.name,
                "codec_delay_ns":detail.codec_delay_ns,"seek_pre_roll_ns":detail.seek_pre_roll_ns,
                "content_encodings":detail.content_encodings.is_some(),
                "track_entry_packet":s.matroska_track_packet(t.id)
            });
        }
        if let Some(info) = &t.container_info {
            row["encrypted"] = info.encrypted.into();
            row["declared_samples"] = info.declared_sample_count.into();
        }
    }
    row
}

pub fn info(s: &AnalysisSession, track: Option<u32>, verbose: bool) -> Result<Report, ProbeError> {
    selection::require_track(s, track)?;
    let tracks: Vec<_> = s
        .tracks
        .iter()
        .filter(|t| track.is_none_or(|id| id == t.id.0))
        .map(|t| track_row(s, t, verbose))
        .collect();
    let graph = s.presentation();
    Ok(Report::new(
        "info",
        Some(s),
        json!({"track":track}),
        json!({
            "summary": s.summary, "tracks":tracks,
            "clocks":{"pts":s.frames.iter().any(|f| selection::Clock::Pts.read(s,f).is_some()),
                      "dts":s.has_decode_clock(), "arrival":s.has_packet_arrivals},
            "counts":{"records":s.frames.len(),"packets":s.packets.len(),
                "transport":s.transport.len(),"signaling":s.signaling.len(),
                "units":s.sub_units.len(),"pictures":graph.pictures().len(),
                "displays":graph.displays().len(),"issues":s.diagnostics.len()},
        }),
    ))
}

fn matches_codec(codec: &CodecKind, filter: Option<&str>) -> bool {
    filter.is_none_or(|requested| {
        codec.id().is_some_and(|id| {
            id.0.as_str().eq_ignore_ascii_case(requested)
                || codec.short_name().eq_ignore_ascii_case(requested)
        })
    })
}

fn video_probes(_codec: &CodecKind, decode: Availability, candidates: bool) -> Value {
    let mut probes = json!({"frame":decode,"histogram":decode,
        "candidate_lists":if candidates {Availability::Available}else{Availability::NotApplicable},
        "blocks":decode,"motion":decode,"verified_references":decode,"pixel":decode,"trace":decode});
    #[cfg(feature = "deep-analysis")]
    if let Some(video) = _codec
        .id()
        .and_then(|id| analyzer_decode::playback().video_provider(id))
    {
        use analyzer_playback::VideoProbes;
        match video.probes {
            VideoProbes::PreviewOnly => {
                for op in ["blocks", "motion", "verified_references", "trace"] {
                    probes[op] = json!(Availability::NotImplemented);
                }
            }
            VideoProbes::CodingUnits | VideoProbes::Av2Blocks => {
                use analyzer_playback::PlaneLayout;
                let (block, motion, denominator) = if video.probes == VideoProbes::Av2Blocks {
                    (
                        "av2_luma_blocks",
                        "av2_reference_slots",
                        analyzer_playback::model::Av2Translation::DENOMINATOR,
                    )
                } else {
                    ("luma_coding_units", "spatial_pre_dmvr", 16)
                };
                probes["block_model"] = block.into();
                probes["motion_model"] = motion.into();
                probes["motion_denominator"] = denominator.into();
                probes["trace_chroma_layouts"] = json!([
                    PlaneLayout::Yuv420,
                    PlaneLayout::Yuv422,
                    PlaneLayout::Yuv444
                ]);
                probes["trace_model"] = if video.probes == VideoProbes::Av2Blocks {
                    use analyzer_playback::dependencies::native::Av2Filter;
                    probes["trace_modes"] = json!([
                        "av2_inactive_copy",
                        "av2_integer_translation",
                        "av2_fractional_translation",
                        "av2_scaled_translation",
                        "av2_affine_prediction",
                        "av2_compound_affine",
                        "av2_compound_translation"
                    ]);
                    probes["trace_blends"] = json!([
                        "single_reference",
                        "equal_average",
                        "implicit_mask",
                        "cwp",
                        "difference_mask",
                        "wedge_mask"
                    ]);
                    probes["trace_difference_mask_components"] = json!(["y", "cb", "cr"]);
                    probes["trace_wedge_max_luma_leaf_side"] =
                        json!(analyzer_decode::AV2_TRACE_WEDGE_MAX_SIDE);
                    probes["trace_difference_mask_max_luma_leaf_side"] =
                        json!(analyzer_decode::AV2_TRACE_FRACTIONAL_MAX_SIDE);
                    probes["trace_compound_max_luma_leaf_side"] =
                        json!(analyzer_decode::AV2_TRACE_FRACTIONAL_MAX_SIDE);
                    probes["trace_fractional_filters"] = json!(Av2Filter::ALL);
                    probes["trace_fractional_max_luma_leaf_side"] =
                        json!(analyzer_decode::AV2_TRACE_FRACTIONAL_MAX_SIDE);
                    probes["trace_scaled_max_luma_leaf_side"] =
                        json!(analyzer_decode::AV2_TRACE_FRACTIONAL_MAX_SIDE);
                    probes["trace_scaled_blends"] = json!([
                        "single_reference",
                        "equal_average",
                        "cwp",
                        "difference_mask",
                        "wedge_mask"
                    ]);
                    probes["trace_translation_components"] = json!(["y", "cb", "cr"]);
                    probes["trace_translation_bit_depths"] = json!([8, 10]);
                    "av2_unfiltered_translation"
                } else {
                    probes["trace_weighted_bit_depths"] = json!([8, 10, 12]);
                    probes["trace_modes"] = json!(["vvc_skip", "vvc_amvp_no_residual"]);
                    probes["trace_blends"] = json!(["single_list", "bidirectional_average"]);
                    let (luma, chroma) = analyzer_decode::VVC_TRACE_DEBLOCKING_MARGINS;
                    probes["trace_deblocking"] = json!({
                        "scope": "outside_possible_writes",
                        "luma_margin": luma,
                        "chroma_margin": chroma,
                    });
                    "vvc_unfiltered_translation"
                }
                .into();
                probes["max_trace_depth"] = analyzer_playback::dependencies::MAX_DEPTH.into();
                if !video.probes.supports_reference_scan() {
                    probes["verified_references"] = json!(Availability::NotImplemented);
                }
            }
            VideoProbes::Intra => {
                for op in ["motion", "verified_references"] {
                    probes[op] = json!(Availability::NotApplicable);
                }
                probes["max_trace_depth"] = 0.into();
            }
            VideoProbes::MotionGrid => {
                probes["motion_model"] = "reference_lists".into();
                probes["max_trace_depth"] = analyzer_playback::dependencies::MAX_DEPTH.into();
            }
            VideoProbes::Regions => {
                probes["motion_model"] = "picture_slots".into();
                probes["max_trace_depth"] = analyzer_playback::dependencies::MAX_DEPTH.into();
            }
        }
    }
    probes["coordinate_space"] = "visible_luma".into();
    probes
}

fn installed_codecs(filter: Option<&str>) -> Vec<Value> {
    let providers = analyzers();
    codecs::available()
        .filter(|(_, codec)| matches_codec(codec, filter))
        .map(|(kind, codec)| {
            let descriptions = codec.id().map(|id| providers.views(id)).unwrap_or_default();
            let views: Vec<_> = descriptions
                .iter()
                .map(|v| json!({"key":v.key, "title":v.title}))
                .collect();
            let decode = provider(kind, codec, Operation::Decode);
            let mut entry = json!({
                "id": codec_name(codec), "label": codec.short_name(), "kind": kind,
                "views": views, "decode": decode,
                "deep_syntax": provider(kind, codec, Operation::DeepSyntax)
            });
            if kind == TrackKind::Video {
                let lists = descriptions
                    .iter()
                    .any(|v| v.kind == analyzer_core::ViewKind::References);
                entry["video"] = video_probes(codec, decode, lists);
            } else if kind == TrackKind::Audio {
                entry["audio"] = json!({
                    "frame": decode, "sample": decode, "waveform": decode, "spectrum": decode,
                    "spectrogram": decode, "wav": decode, "windows_s": [1,5,10,30],
                    "max_wav_seconds": 30, "sample_index": "per_channel"
                });
            }
            entry
        })
        .collect()
}

/// A producer's own scan and the last display it releases may use
/// different decoder histories, even on opposite sides of a restart.
fn preview_status(
    s: &AnalysisSession,
    target: crate::video::Target,
    decode: Availability,
) -> Availability {
    if target.display.is_none() {
        return if !s.presentation().allows_record_preview(target.record) {
            Availability::NotApplicable
        } else {
            decode
        };
    }
    #[cfg(feature = "deep-analysis")]
    if target.picture.is_none() {
        Availability::MissingPrerequisite
    } else if analyzer_decode::playback()
        .video()
        .supports_thumbnail(s, target.record)
    {
        Availability::Available
    } else {
        Availability::UnsupportedConfiguration
    }
    #[cfg(not(feature = "deep-analysis"))]
    Availability::NotBuilt
}

fn record_capabilities(s: &AnalysisSession, f: &MediaFrame) -> Value {
    let decode = decode_status(s, f);
    let deep = record_status(s, f, Operation::DeepSyntax);
    let mut record = json!({
        "record": f.id, "kind": f.kind.filter_name(), "track": f.track_id,
        "codec": codec_name(&f.codec), "corrupted": f.is_corrupted,
        "error_propagated": f.is_error_propagated,
        "decode": decode, "deep_syntax": deep,
        "units": f.sub_units.len(), "packets": f.packet_ids.len(),
        "pictures": s.presentation().actions_for_record(f.id).filter(|a|
            matches!(a.kind, analyzer_core::presentation::ActionKind::Reconstruct(_))).count(),
        "displays": s.presentation().displays_for_record(f.id).count()
    });
    crate::output::visual_fields(&mut record, s, f.id);
    if (f.codec == codecs::VVC || f.codec == codecs::AV2)
        && let Ok(target) = crate::video::Target::resolve(
            s,
            Some(f.id.0),
            None,
            None,
            None,
            None,
            selection::Clock::default(),
        )
    {
        let mut preview = target.selection(s);
        preview["pts_us"] = json!(target.pts_us(s));
        preview["status"] = json!(preview_status(s, target, decode));
        record["preview"] = preview;
    }
    #[cfg(feature = "deep-analysis")]
    {
        let playback = analyzer_decode::playback();
        let candidates = f
            .sub_units
            .iter()
            .enumerate()
            .filter_map(|(index, id)| playback.unit_inspector(s, *id).map(|_| index))
            .collect::<Vec<_>>();
        if candidates.is_empty() && deep == Availability::Available {
            record["deep_syntax"] = json!(Availability::MissingPrerequisite);
        }
        record["contextual_candidates"] = json!(candidates);
    }
    if let Some(owner) = s.presentation().continuation_of(f) {
        record["continuation_of"] = json!(owner);
    }
    record["has_candidate_lists"] = s.picture_references(f.id).is_some().into();
    record
}

pub fn capabilities(
    session: Option<&AnalysisSession>,
    codec: Option<&str>,
    track: Option<u32>,
    record: Option<u32>,
    format: Format,
) -> Result<Report, ProbeError> {
    let focused = format == Format::Text && (session.is_some() || codec.is_some());
    let mut data = json!({});
    if !focused {
        let readers: Vec<_> = detect::readers()
            .formats()
            .map(|f| {
                json!({
                    "id":f.id, "label":f.short_label(), "primary_extension":f.profile.extension
                })
            })
            .collect();
        let protocols = analyzer_live::available_protocols()
            .map(|p| {
                json!({
                    "id": p.id, "label": p.label(), "schemes": p.schemes,
                    "strip_transport": p.supports_strip(), "format": p.input_format(),
                    "live_delivery": p.live_delivery, "request_keyframe": p.request_keyframe,
                    "cert_sha256": analyzer_live::capture::supports_certificate_pins(p),
                })
            })
            .collect();
        data["readers"] = Value::Array(readers);
        data["protocols"] = Value::Array(protocols);
        data["local_manifests"] =
            json!(analyzer_live::capture::recording_manifest_extensions().collect::<Vec<_>>());
    }
    let mut codecs = installed_codecs(codec);
    if codecs.is_empty() && codec.is_some() {
        return Err(ProbeError::Unavailable(
            "no registered analyzer for this codec",
        ));
    }

    if let Some(s) = session {
        data["export"] = format!("{:?}", s.export_capability()).into();
        selection::require_track(s, track)?;
        let frame = record
            .map(|id| selection::record(s, id, track))
            .transpose()?;
        let selected = track.or_else(|| frame.map(|f| f.track_id.0));
        let mut tracks = Vec::new();
        for t in s
            .tracks
            .iter()
            .filter(|t| selected.is_none_or(|id| id == t.id.0) && matches_codec(&t.codec, codec))
        {
            let mut row = track_row(s, t, true);
            row["decode"] = json!(media_status(s, t, None, Operation::Decode));
            row["deep_syntax"] = json!(media_status(s, t, None, Operation::DeepSyntax));
            tracks.push(row);
        }
        if tracks.is_empty() && codec.is_some() {
            return Err(ProbeError::Unavailable("no matching track for this codec"));
        }
        if focused {
            codecs.retain(|c| tracks.iter().any(|t| t["codec"] == c["id"]));
        }
        data["tracks"] = Value::Array(tracks);
        if let Some(f) = frame {
            data["record"] = record_capabilities(s, f);
        }
    } else if track.is_some() || record.is_some() {
        return Err(ProbeError::Usage("--track and --record require an input"));
    }
    data["codecs"] = Value::Array(codecs);
    Ok(Report::new(
        "capabilities",
        session,
        json!({"codec":codec,"track":track,"record":record}),
        data,
    ))
}
