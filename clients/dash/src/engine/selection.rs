//! Choose the effective Representation and validate its template before building any requests.
use dash_formats::types::{
    AdaptationSet, ContentType, Period, Representation, SegmentBase, SegmentTemplate,
    TimingRequirements,
};
use iana_formats::media_types::{AUDIO_MP4, MediaTypeStatic};
use mp4_adapter::track::MpegAudioDeclaration;
use url::Url;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{DashPullEngine, DashPullMode, DashTrackRole, ManifestCodecs, SegmentPurpose};
use crate::errors::{DashClientError, DashClientResult, ManifestError};

pub(super) fn has_content_protection(aset: &AdaptationSet, rep: &Representation) -> bool {
    !aset.content_protections.is_empty() || !rep.content_protections.is_empty()
}

// RepresentationBase@codecs on the selected Representation overrides the
// inherited AdaptationSet value. Sibling representations are not fallbacks.
fn effective_codecs<'a>(aset: &'a AdaptationSet, rep: &'a Representation) -> Option<&'a str> {
    rep.codecs.as_deref().or(aset.codecs.as_deref())
}

impl DashPullEngine {
    pub(super) fn manifest_codecs(
        &self,
        role: DashTrackRole,
        aset: &AdaptationSet,
        rep: &Representation,
    ) -> DashClientResult<ManifestCodecs> {
        if self.purpose != SegmentPurpose::Playback || !self.demux_config.demux.include_video {
            return Ok(ManifestCodecs::default());
        }
        let codecs = ManifestCodecs::parse(effective_codecs(aset, rep))?;
        if codecs.declares_av2() {
            if role != DashTrackRole::Primary
                || matches!(
                    aset.content_type,
                    Some(ContentType::Audio | ContentType::Text)
                )
                || rep
                    .mime_type
                    .as_deref()
                    .or(aset.mime_type.as_deref())
                    .is_some_and(|mime| mime.starts_with("audio/") || mime.starts_with("text/"))
            {
                return Err(mp4_adapter::errors::Mp4AdapterError::UnsupportedCodec(
                    "AV2 declared on a non-video DASH track".into(),
                )
                .into());
            }
            if has_content_protection(aset, rep) {
                return Err(DashClientError::EncryptedStream);
            }
        }
        Ok(codecs)
    }
}

pub(super) struct SegmentBaseSelection<'a> {
    pub(super) aset: &'a AdaptationSet,
    pub(super) rep: &'a Representation,
    pub(super) base: SegmentBase,
}

impl<'a> SegmentBaseSelection<'a> {
    pub(super) fn try_from_aset(
        period: &'a Period,
        aset: &'a AdaptationSet,
        preferred: Option<&str>,
    ) -> Option<Self> {
        let rep = pick_representation(aset, preferred);
        if SegmentTemplate::resolve_hierarchy(
            period.segment_template.as_ref(),
            aset.segment_template.as_ref(),
            rep.segment_template.as_ref(),
        )
        .is_some()
        {
            return None;
        }
        let base = SegmentBase::resolve_hierarchy(
            period.segment_base.as_ref(),
            aset.segment_base.as_ref(),
            rep.segment_base.as_ref(),
        )?;
        base.index_range?;
        Some(Self { aset, rep, base })
    }
}

pub(super) fn select_segment_base_for<'a>(
    period: &'a Period,
    preferred_layer: Option<&str>,
) -> Option<(SegmentBaseSelection<'a>, Option<SegmentBaseSelection<'a>>)> {
    let primary_aset = period
        .adaptation_sets
        .iter()
        .find(|a| !a.representations.is_empty() && (is_muxed_aset(a) || is_video_aset(a)))
        .or_else(|| {
            period
                .adaptation_sets
                .iter()
                .find(|a| !a.representations.is_empty() && is_audio_aset(a))
        })
        .or_else(|| {
            period
                .adaptation_sets
                .iter()
                .find(|a| !a.representations.is_empty() && !is_text_aset(a))
        })?;
    let primary = SegmentBaseSelection::try_from_aset(period, primary_aset, preferred_layer)?;
    let audio = if !is_muxed_aset(primary_aset) && !is_pure_audio_aset(primary_aset) {
        period
            .adaptation_sets
            .iter()
            .find(|a| {
                !std::ptr::eq(*a, primary_aset) && !a.representations.is_empty() && is_audio_aset(a)
            })
            .and_then(|aset| SegmentBaseSelection::try_from_aset(period, aset, None))
    } else {
        None
    };
    Some((primary, audio))
}

pub(super) fn select_subtitle_for<'a>(period: &'a Period) -> Option<Selection<'a>> {
    let aset = period
        .adaptation_sets
        .iter()
        .find(|a| !a.representations.is_empty() && is_text_aset(a))?;
    select_track(period, std::iter::once(aset), None)
        .ok()
        .flatten()
}

#[derive(Clone)]
pub(super) struct Selection<'a> {
    pub(super) aset: &'a AdaptationSet,
    pub(super) rep: &'a Representation,
    pub(super) template: SegmentTemplate,
}

impl<'a> Selection<'a> {
    fn new(
        period: &'a Period,
        aset: &'a AdaptationSet,
        rep: &'a Representation,
    ) -> DashClientResult<Self> {
        let template = SegmentTemplate::resolve_hierarchy(
            period.segment_template.as_ref(),
            aset.segment_template.as_ref(),
            rep.segment_template.as_ref(),
        )
        .ok_or(DashClientError::MissingSegmentTemplate)?;
        template
            .validate_sequential_timing()
            .ctx(DashClientError::DashFormat, |e| {
                frame!("dash.select_timing", bandwidth = rep.bandwidth).with_reason(e.diagnostic())
            })?;
        if (template.duration.is_some() || !template.timeline.is_empty())
            && template
                .media
                .as_deref()
                .is_none_or(|media| media.trim().is_empty())
        {
            return Err(DashClientError::InvalidManifest(
                ManifestError::MissingMediaUrl,
            ));
        }
        Ok(Self {
            aset,
            rep,
            template,
        })
    }

    pub(super) fn audio_only(&self) -> bool {
        is_pure_audio_aset(self.aset)
    }

    pub(super) fn mpeg_audio(&self) -> Option<MpegAudioDeclaration> {
        if !self.audio_only()
            || self
                .rep
                .mime_type
                .as_deref()
                .or(self.aset.mime_type.as_deref())
                .is_some_and(|mime| !mime.eq_ignore_ascii_case(AUDIO_MP4::MIME_TYPE))
        {
            return None;
        }
        let token = self.rep.codecs.as_deref().or(self.aset.codecs.as_deref())?;
        MpegAudioDeclaration::from_codec_string(token.trim())
    }

    /// A low-latency, protected or additionally constrained presentation must
    /// not inherit the clear, complete-segment ISO BMFF playback exception.
    pub(super) fn isoff_mpeg_audio(&self, profiles: &str) -> Option<MpegAudioDeclaration> {
        if profiles.trim() == dash_formats::mpd::ISOFF_LIVE_PROFILE
            && self.template.availability_time_complete != Some(false)
            && !has_content_protection(self.aset, self.rep)
        {
            self.mpeg_audio()
        } else {
            None
        }
    }

    pub(super) fn estimated_segment_secs(&self) -> f64 {
        let tpl = &self.template;
        tpl.duration
            .or_else(|| tpl.timeline.last()?.d)
            .filter(|&d| d > 0)
            .map_or(2.0, |d| (d as f64 / tpl.timescale.max(1) as f64).max(0.1))
    }

    pub(super) fn chunked(&self, mode: DashPullMode, live: bool) -> bool {
        live && mode == DashPullMode::AutoLowLatency
            && self.template.availability_time_complete == Some(false)
    }

    pub(super) fn initialization(&self) -> DashClientResult<Option<String>> {
        self.template
            .resolve_initialization(&self.rep.id, Some(self.rep.bandwidth))
            .ctx(DashClientError::DashFormat, |e| {
                frame!("dash.initialization_url", bandwidth = self.rep.bandwidth)
                    .with_reason(e.diagnostic())
            })
    }

    pub(super) fn media(&self, number: u64, time: u64) -> DashClientResult<String> {
        self.template
            .resolve_media(&self.rep.id, Some(self.rep.bandwidth), number, Some(time))
            .ctx(DashClientError::DashFormat, |e| {
                frame!(
                    "dash.media_url",
                    bandwidth = self.rep.bandwidth,
                    number,
                    time
                )
                .with_reason(e.diagnostic())
            })?
            .filter(|url| !url.trim().is_empty())
            .ok_or(DashClientError::InvalidManifest(
                ManifestError::MissingMediaUrl,
            ))
    }
}

pub(super) fn select_representations_for<'a>(
    period: &'a Period,
    preferred_layer: Option<&str>,
) -> DashClientResult<(Selection<'a>, Option<Selection<'a>>)> {
    select_representations_with_audio_for(period, preferred_layer, None)
}

pub(super) fn select_representations_with_audio_for<'a>(
    period: &'a Period,
    preferred_layer: Option<&str>,
    preferred_audio: Option<&str>,
) -> DashClientResult<(Selection<'a>, Option<Selection<'a>>)> {
    let sets = period
        .adaptation_sets
        .iter()
        .filter(|a| !a.representations.is_empty());
    // An unsupported video track must never turn Ordered playback into
    // successful audio-only delivery.
    let primary_kind = sets
        .clone()
        .map(primary_priority)
        .max()
        .ok_or(DashClientError::EmptyManifest)?;
    let primary = select_track(
        period,
        sets.clone().filter(|a| primary_priority(a) == primary_kind),
        preferred_layer,
    )?
    .ok_or(DashClientError::EmptyManifest)?;
    let primary_aset = primary.aset;

    let audio_pair = if !is_muxed_aset(primary_aset) && !is_pure_audio_aset(primary_aset) {
        select_track(
            period,
            sets.filter(|a| !std::ptr::eq(*a, primary_aset) && is_audio_aset(a)),
            preferred_audio,
        )?
    } else {
        None
    };

    Ok((primary, audio_pair))
}

fn primary_priority(aset: &AdaptationSet) -> u8 {
    if is_muxed_aset(aset) || is_video_aset(aset) {
        3
    } else if is_audio_aset(aset) {
        2
    } else {
        u8::from(!is_text_aset(aset))
    }
}

fn is_muxed_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Muxed))
}

fn is_video_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Video))
        || a.frame_rate.is_some()
        || a.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("video/"))
        || a.representations.iter().any(|r| {
            r.mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("video/"))
                || r.width.is_some()
                || r.height.is_some()
                || r.frame_rate.is_some()
                || (a.content_type.is_none()
                    && ManifestCodecs::mentions_av2(effective_codecs(a, r)))
        })
}

fn is_audio_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Audio))
        || a.audio_sampling_rate.is_some()
        || !a.audio_channel_configurations.is_empty()
        || a.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("audio/"))
        || a.representations.iter().any(|r| {
            r.mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("audio/"))
                || r.audio_sampling_rate.is_some()
                || !r.audio_channel_configurations.is_empty()
        })
}

fn is_pure_audio_aset(a: &AdaptationSet) -> bool {
    is_audio_aset(a) && !is_video_aset(a) && !is_muxed_aset(a)
}

/// Check the inherited fields needed by this scheduler without copying a
/// shared timeline or expanding repeats for every Representation.
#[derive(Clone, Copy, Default)]
struct TemplateSupport {
    timing: TimingRequirements,
    has_media: bool,
    duration: Option<u64>,
    has_timeline: bool,
}

impl TemplateSupport {
    fn with_template(mut self, template: Option<&SegmentTemplate>) -> Self {
        if let Some(tpl) = template {
            self.timing = self.timing.with_template(Some(tpl));
            if let Some(media) = &tpl.media {
                self.has_media = !media.trim().is_empty();
            }
            self.duration = tpl.duration.or(self.duration);
            self.has_timeline |= !tpl.timeline.is_empty();
        }
        self
    }
}

fn is_text_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Text))
        || a.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("text/") || m.starts_with("application/ttml+xml"))
        || a.codecs
            .as_deref()
            .is_some_and(|c| c.contains("wvtt") || c.contains("stpp"))
        || a.representations.iter().any(|r| {
            r.mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("text/") || m.starts_with("application/ttml+xml"))
                || r.codecs
                    .as_deref()
                    .is_some_and(|c| c.contains("wvtt") || c.contains("stpp"))
        })
}

fn pick_representation<'a>(aset: &'a AdaptationSet, preferred: Option<&str>) -> &'a Representation {
    if let Some(wanted) = preferred {
        let root = Url::parse("https://dash.invalid/").ok();
        aset.representations
            .iter()
            .find(|r| {
                r.id == wanted
                    || r.base_url.as_deref().is_some_and(|base| {
                        base == wanted
                            || root
                                .as_ref()
                                .is_some_and(|r| matches_layer_path(r, base, wanted))
                    })
            })
            .or_else(|| aset.representations.iter().max_by_key(|r| r.bandwidth))
            .unwrap_or(&aset.representations[0])
    } else {
        aset.representations
            .iter()
            .max_by_key(|r| r.bandwidth)
            .unwrap_or(&aset.representations[0])
    }
}

fn matches_layer_path(root: &Url, reference: &str, wanted: &str) -> bool {
    let Ok(url) = root.join(reference) else {
        return false;
    };
    let Some(segments) = url.path_segments() else {
        return false;
    };
    segments
        .clone()
        .zip(segments.skip(1))
        .any(|(scope, id)| scope == "layers" && id == wanted)
}

fn select_track<'a>(
    period: &'a Period,
    sets: impl Iterator<Item = &'a AdaptationSet> + Clone,
    preferred: Option<&str>,
) -> DashClientResult<Option<Selection<'a>>> {
    // A known explicit request must report its own error. A preference absent
    // in this Period continues to use the normal automatic selection policy.
    if let Some(wanted) = preferred {
        let mut candidates = sets
            .clone()
            .flat_map(|aset| aset.representations.iter().map(move |rep| (aset, rep)));
        if let Some((aset, rep)) = candidates.clone().find(|(_, rep)| rep.id == wanted) {
            return Selection::new(period, aset, rep).map(Some);
        }
        // Parse relative references against an empty path so only BaseURL's
        // own path segments participate, never the host, query or fragment.
        let root = Url::parse("https://dash.invalid/")?;
        if let Some((aset, rep)) = candidates.find(|(_, rep)| {
            rep.base_url
                .as_deref()
                .is_some_and(|base| base == wanted || matches_layer_path(&root, base, wanted))
        }) {
            return Selection::new(period, aset, rep).map(Some);
        }
    }

    // Preserve AdaptationSet order and rank usable renditions by bandwidth
    // within each set. Resolve and clone only the selected timeline.
    let inherited = TemplateSupport::default().with_template(period.segment_template.as_ref());
    let mut untimed = None;
    let mut rejected = None;
    for aset in sets {
        let support = inherited.with_template(aset.segment_template.as_ref());
        let best = aset
            .representations
            .iter()
            .filter_map(|rep| {
                let candidate = support.with_template(rep.segment_template.as_ref());
                if !candidate.has_media
                    || !candidate.timing.is_sequential()
                    || candidate.duration == Some(0)
                {
                    return None;
                }
                Some((candidate.duration.is_some() || candidate.has_timeline, rep))
            })
            .max_by_key(|(timed, rep)| (*timed, rep.bandwidth));
        if let Some((timed, rep)) = best {
            if timed {
                return Selection::new(period, aset, rep).map(Some);
            }
            // A live announcement may have no published timeline yet. Keep
            // it only if no set has a schedulable alternative.
            untimed.get_or_insert((aset, rep));
        }
        if rejected.is_none() {
            rejected = aset
                .representations
                .iter()
                .max_by_key(|rep| rep.bandwidth)
                .map(|rep| (aset, rep));
        }
    }
    // Surface a typed cause if none of the advertised choices can be scheduled.
    untimed
        .or(rejected)
        .map(|(aset, rep)| Selection::new(period, aset, rep))
        .transpose()
}
