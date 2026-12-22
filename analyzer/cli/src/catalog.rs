//! Host discovery uses the same provider lists as ingestion and capture.
use analyzer_core::{AnalysisSession, CodecKind, MediaTrack, TrackKind};
use analyzer_inputs::{analyzers, codecs, detect};
use serde_json::{Value, json};

use crate::{ProbeError, output::Report, selection};

pub fn codec_name(codec: &CodecKind) -> Option<String> {
    codec.id().map(|id| id.0.as_str().to_ascii_lowercase())
}

pub fn presentation_available(s: &AnalysisSession, t: &MediaTrack) -> bool {
    t.codec
        .id()
        .zip(s.queries().analyzers())
        .is_some_and(|(id, providers)| {
            providers
                .views(id)
                .iter()
                .any(|v| v.kind == analyzer_core::ViewKind::Presentation)
        })
}

fn provider(kind: TrackKind, codec: &CodecKind, inspect: bool) -> &'static str {
    if !matches!(kind, TrackKind::Video | TrackKind::Audio) {
        return "not_applicable";
    }
    #[cfg(not(feature = "deep-analysis"))]
    {
        let _ = (codec, inspect);
        "not_built"
    }
    #[cfg(feature = "deep-analysis")]
    {
        let Some(id) = codec.id() else {
            return "not_implemented";
        };
        let playback = analyzer_decode::playback();
        let supported = match kind {
            TrackKind::Audio => playback
                .audio_provider(id)
                .is_some_and(|p| !inspect || p.inspect_unit.is_some()),
            TrackKind::Video => playback
                .video_provider(id)
                .is_some_and(|p| !inspect || p.inspect_unit.is_some()),
            _ => false,
        };
        if supported {
            "available"
        } else {
            "not_implemented"
        }
    }
}

pub fn decode_status(s: &AnalysisSession, t: &MediaTrack) -> &'static str {
    let status = provider(t.kind, &t.codec, false);
    if status != "available" {
        return status;
    }
    if s.indexed_samples(t.id) == 0 {
        return "missing_prerequisite";
    }
    if t.container_info
        .as_ref()
        .is_some_and(|info| !info.capabilities.preview_compatible)
    {
        return "unsupported_configuration";
    }
    "available"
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
        if let Some(info) = &t.container_info {
            row["capabilities"] = json!(info.capabilities);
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

fn video_probes(codec: &CodecKind, candidates: bool) -> Value {
    let decode = provider(TrackKind::Video, codec, false);
    let mut probes = json!({"frame":decode,"histogram":decode,
        "candidate_lists":if candidates {"available"}else{"not_applicable"},
        "blocks":decode,"motion":decode,"verified_references":decode,"pixel":decode,"trace":decode});
    #[cfg(feature = "deep-analysis")]
    if let Some(video) = codec
        .id()
        .and_then(|id| analyzer_decode::playback().video_provider(id))
    {
        use analyzer_playback::VideoProbes;
        match video.probes {
            VideoProbes::PreviewOnly => {
                for op in ["blocks", "motion", "verified_references", "trace"] {
                    probes[op] = "not_implemented".into();
                }
            }
            VideoProbes::MotionGrid => {
                probes["motion_model"] = "reference_lists".into();
                probes["max_trace_depth"] = analyzer_playback::dependencies::MAX_DEPTH.into();
            }
            VideoProbes::Regions => {
                probes["motion_model"] = "picture_slots".into();
                probes["max_trace_depth"] = 0.into();
            }
        }
    }
    probes["coordinate_space"] = "visible_luma".into();
    probes
}

pub fn capabilities(
    session: Option<&AnalysisSession>,
    codec: Option<&str>,
    track: Option<u32>,
    record: Option<u32>,
) -> Result<Report, ProbeError> {
    let readers: Vec<_> = detect::readers()
        .formats()
        .map(|f| {
            json!({
                "id":f.id, "label":f.short_label(), "primary_extension":f.profile.extension
            })
        })
        .collect();
    let protocols: Vec<_> = analyzer_live::available_protocols().map(|p| json!({
        "id":p.id,"label":p.label(),"schemes":p.schemes,"strip_transport":p.supports_strip(),
        "format":p.input_format(),
    })).collect();
    let providers = analyzers();
    let codecs: Vec<_> = codecs::available()
        .filter(|(_, c)| matches_codec(c, codec))
        .map(|(kind, c)| {
            let views: Vec<_> = c
                .id()
                .into_iter()
                .flat_map(|id| providers.views(id))
                .map(|v| json!({"key":v.key, "title":v.title}))
                .collect();
            let mut entry=json!({"id":codec_name(c),"label":c.short_name(),"kind":kind,
                   "views":views, "decode":provider(kind,c,false), "deep_syntax":provider(kind,c,true)});
            if kind==TrackKind::Video {
                let lists=c.id().is_some_and(|id|providers.views(id).iter().any(|v|v.kind==analyzer_core::ViewKind::References));
                entry["video"]=video_probes(c,lists);
            } else if kind==TrackKind::Audio {
                let decode=provider(kind,c,false);
                entry["audio"]=json!({"frame":decode,"sample":decode,"waveform":decode,
                    "spectrum":decode,"spectrogram":decode,"wav":decode, "windows_s":[1,5,10,30],
                    "max_wav_seconds":30, "sample_index":"per_channel"});
            }
            entry
        })
        .collect();
    if codecs.is_empty() && codec.is_some() {
        return Err(ProbeError::Unavailable(
            "no registered analyzer for this codec",
        ));
    }

    let mut data = json!({
        "readers":readers,"local_manifests":analyzer_live::capture::RECORDING_MANIFESTS,
        "protocols":protocols, "codecs":codecs
    });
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
            row["decode"] = decode_status(s, t).into();
            row["deep_syntax"] = provider(t.kind, &t.codec, true).into();
            tracks.push(row);
        }
        if tracks.is_empty() && codec.is_some() {
            return Err(ProbeError::Unavailable("no matching track for this codec"));
        }
        data["tracks"] = Value::Array(tracks);
        if let Some(f) = frame {
            data["record"] = json!({"record": f.id, "kind":f.kind.filter_name(), "track":f.track_id,
                "corrupted":f.is_corrupted, "units":f.sub_units.len(), "packets": f.packet_ids.len(),
                "pictures":s.presentation().actions_for_record(f.id).filter(|a|
                    matches!(a.kind, analyzer_core::presentation::ActionKind::Reconstruct(_))).count(),
                "displays":s.presentation().displays_for_record(f.id).count()});
            #[cfg(feature = "deep-analysis")]
            {
                let playback = analyzer_decode::playback();
                let candidates = f
                    .sub_units
                    .iter()
                    .enumerate()
                    .filter_map(|(index, id)| playback.unit_inspector(s, *id).map(|_| index))
                    .collect::<Vec<_>>();
                data["record"]["contextual_candidates"] = json!(candidates);
            }
        }
    } else if track.is_some() || record.is_some() {
        return Err(ProbeError::Usage("--track and --record require an input"));
    }
    Ok(Report::new(
        "capabilities",
        session,
        json!({"codec":codec,"track":track,"record":record}),
        data,
    ))
}
