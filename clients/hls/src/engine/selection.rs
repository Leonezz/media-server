//! Master selection and URI resolution. A proposed preference must resolve
//! completely before the scheduler can replace the active rendition.
use std::collections::HashSet;

use hls_formats::{
    playlist::MasterPlaylist,
    types::{MediaRendition, MediaType, VariantStream},
};
use httpfmp4_client::segmented::SegmentPurpose;
use mp4_adapter::track::ManifestCodecs;
use url::Url;

use super::HlsPullEngine;
use crate::errors::{HlsClientError, HlsClientResult};

pub(super) struct MasterTargets {
    pub(super) primary: Url,
    pub(super) audio: Option<Url>,
    pub(super) codecs: ManifestCodecs,
    pub(super) subtitles: Option<SubtitleRendition>,
}

impl HlsPullEngine {
    pub(super) fn resolve_master_targets(
        &self,
        layer: Option<&str>,
        master_url: &Url,
        master: &MasterPlaylist,
    ) -> HlsClientResult<MasterTargets> {
        let variant = select_variant(master, layer)?;
        let codecs =
            if self.purpose == SegmentPurpose::Playback && self.demux_config.demux.include_video {
                ManifestCodecs::parse(variant.codecs.as_deref())?
            } else {
                ManifestCodecs::default()
            };
        let primary_url = resolve_hls_url(master_url, &variant.uri)?;
        let audio_url = if let Some(ref group_id) = variant.audio
            && let Some(rendition) = select_rendition(master, MediaType::Audio, group_id)
            && let Some(ref uri) = rendition.uri
        {
            let resolved = resolve_hls_url(master_url, uri)?;
            (resolved != primary_url).then_some(resolved)
        } else {
            None
        };
        let subtitles = if self.pull_subtitles {
            resolve_subtitle_rendition(variant.subtitles.as_deref(), master_url, master)?
        } else {
            None
        };
        Ok(MasterTargets {
            primary: primary_url,
            audio: audio_url,
            codecs,
            subtitles,
        })
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct SubtitleRendition {
    pub(super) url: Url,
    pub(super) language: Option<String>,
    group_id: String,
    name: String,
}

fn resolve_subtitle_rendition(
    group: Option<&str>,
    master_url: &Url,
    master: &MasterPlaylist,
) -> HlsClientResult<Option<SubtitleRendition>> {
    let rendition = group
        .and_then(|group_id| select_rendition(master, MediaType::Subtitles, group_id))
        .or_else(|| {
            // Never borrow a group referenced only by a different variant.
            if master.variants.iter().any(|v| v.subtitles.is_some()) {
                return None;
            }
            let mut candidates = master
                .media
                .iter()
                .filter(|r| r.media_type == MediaType::Subtitles && r.uri.is_some());
            let first = candidates.next()?;
            if first.default {
                return Some(first);
            }
            let mut auto = first.autoselect.then_some(first);
            for r in candidates {
                if r.default {
                    return Some(r);
                }
                if auto.is_none() && r.autoselect {
                    auto = Some(r);
                }
            }
            Some(auto.unwrap_or(first))
        });
    let Some(rendition) = rendition else {
        return Ok(None);
    };
    let Some(ref uri) = rendition.uri else {
        return Ok(None);
    };
    let resolved = resolve_hls_url(master_url, uri)?;
    Ok(Some(SubtitleRendition {
        url: resolved,
        language: rendition.language.clone(),
        group_id: rendition.group_id.clone(),
        name: rendition.name.clone(),
    }))
}

fn select_variant<'a>(
    master: &'a MasterPlaylist,
    layer: Option<&str>,
) -> HlsClientResult<&'a VariantStream> {
    if master.variants.is_empty() {
        return Err(HlsClientError::NoVariants);
    }
    if let Some(wanted) = layer {
        let needle = format!("layers/{wanted}/");
        if let Some(found) = master
            .variants
            .iter()
            .find(|v| v.uri.contains(&needle) || v.uri == wanted)
        {
            return Ok(found);
        }
    }
    Ok(master
        .variants
        .iter()
        .max_by_key(|v| v.bandwidth)
        .unwrap_or(&master.variants[0]))
}

fn select_rendition<'a>(
    master: &'a MasterPlaylist,
    media_type: MediaType,
    group_id: &str,
) -> Option<&'a MediaRendition> {
    let mut candidates = master
        .media
        .iter()
        .filter(|r| r.media_type == media_type && r.group_id == group_id);
    let first = candidates.next()?;
    if first.default {
        return Some(first);
    }
    let mut auto = first.autoselect.then_some(first);
    for r in candidates {
        if r.default {
            return Some(r);
        }
        if auto.is_none() && r.autoselect {
            auto = Some(r);
        }
    }
    Some(auto.unwrap_or(first))
}

/// Resolve a relative HLS URI against `base` while preserving non-`_HLS_*` query parameters
/// (e.g. `?token=...`, `?tracks=...`) on same-origin targets when not already present.
#[track_caller]
pub fn resolve_hls_url(base: &Url, uri_ref: &str) -> HlsClientResult<Url> {
    let mut resolved = base.join(uri_ref)?;
    if resolved.origin() == base.origin() && base.query().is_some() {
        let existing: HashSet<String> = resolved
            .query_pairs()
            .map(|(k, _)| k.into_owned())
            .collect();
        let inherited: Vec<(String, String)> = base
            .query_pairs()
            .filter(|(k, _)| !is_hls_directive_param(k) && !existing.contains(k.as_ref()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if !inherited.is_empty() {
            let mut pairs = resolved.query_pairs_mut();
            for (k, v) in inherited {
                pairs.append_pair(&k, &v);
            }
        }
    }
    Ok(resolved)
}

#[inline]
fn is_hls_directive_param(key: &str) -> bool {
    matches!(key, "_HLS_msn" | "_HLS_part" | "_HLS_skip") || key.starts_with("_HLS_")
}

#[inline]
pub fn has_ll_hls_blocking_query(url: &Url) -> bool {
    url.query_pairs()
        .any(|(k, _)| matches!(k.as_ref(), "_HLS_msn" | "_HLS_part"))
}

pub fn strip_hls_query(url: &Url) -> Url {
    let mut cleaned = url.clone();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_hls_directive_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        cleaned.set_query(None);
    } else {
        let mut pairs = cleaned.query_pairs_mut();
        pairs.clear();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    cleaned
}

pub(super) fn with_ll_hls_query(base: &Url, msn: u64, part: Option<u32>) -> Url {
    let mut url = strip_hls_query(base);
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("_HLS_msn", &msn.to_string());
        if let Some(p) = part {
            pairs.append_pair("_HLS_part", &p.to_string());
        }
    }
    url
}
