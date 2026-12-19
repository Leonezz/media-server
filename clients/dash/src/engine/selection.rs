//! Choose the effective Representation and validate its template before building any requests.
use dash_formats::types::{AdaptationSet, ContentType, Period, Representation, SegmentTemplate};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::DashPullMode;
use crate::errors::{DashClientError, DashClientResult, ManifestError};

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
        preferred: Option<&str>,
    ) -> DashClientResult<Self> {
        let rep = pick_representation(aset, preferred);
        let template = SegmentTemplate::resolve_hierarchy(
            period.segment_template.as_ref(),
            aset.segment_template.as_ref(),
            rep.segment_template.as_ref(),
        )
        .ok_or(DashClientError::MissingSegmentTemplate)?;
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
                .find(|a| !a.representations.is_empty())
        })
        .ok_or(DashClientError::EmptyManifest)?;

    let primary = Selection::new(period, primary_aset, preferred_layer)?;

    let audio_pair = if !is_muxed_aset(primary_aset) && !is_pure_audio_aset(primary_aset) {
        period
            .adaptation_sets
            .iter()
            .find(|a| {
                !std::ptr::eq(*a, primary_aset) && !a.representations.is_empty() && is_audio_aset(a)
            })
            .map(|aset| Selection::new(period, aset, preferred_audio))
            .transpose()?
    } else {
        None
    };

    Ok((primary, audio_pair))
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

fn pick_representation<'a>(aset: &'a AdaptationSet, preferred: Option<&str>) -> &'a Representation {
    if let Some(wanted) = preferred {
        let needle = format!("layers/{wanted}/");
        aset.representations
            .iter()
            .find(|r| {
                r.id == wanted
                    || r.base_url
                        .as_deref()
                        .is_some_and(|u| u.contains(&needle) || u == wanted)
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
