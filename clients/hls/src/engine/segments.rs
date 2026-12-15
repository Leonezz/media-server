//! Resolve maps, byte ranges, and media requests in playback order.
use super::{HlsAction, HlsTrackRole, HlsTrackState, resolve_hls_url};
use crate::errors::{HlsClientError, HlsClientResult};
use hls_formats::{
    playlist::MediaPlaylist,
    types::{ByteRange, InitMap},
};
use url::Url;

fn resolve_init_map(base_url: &Url, map: &InitMap) -> HlsClientResult<(Url, Option<ByteRange>)> {
    let url = resolve_hls_url(base_url, &map.uri)?;
    let byte_range = match map.byte_range {
        Some(br) => {
            if br.length == 0 {
                return Err(HlsClientError::InvalidPlaylist(
                    "EXT-X-MAP BYTERANGE length must be non-zero",
                ));
            }
            Some(ByteRange {
                length: br.length,
                offset: Some(br.offset.unwrap_or(0)),
            })
        }
        None => None,
    };
    Ok((url, byte_range))
}

fn resolve_subrange(
    uri: &str,
    raw: Option<ByteRange>,
    cursor: &mut Option<(String, u64)>,
) -> HlsClientResult<Option<ByteRange>> {
    let Some(br) = raw else {
        *cursor = None;
        return Ok(None);
    };
    if br.length == 0 {
        return Err(HlsClientError::InvalidPlaylist(
            "HLS BYTERANGE length must be non-zero",
        ));
    }
    let start = match br.offset {
        Some(off) => off,
        None => match cursor {
            Some((prev_uri, next_off)) if prev_uri == uri => *next_off,
            _ => {
                return Err(HlsClientError::InvalidPlaylist(
                    "HLS BYTERANGE missing explicit offset without preceding sub-range on same URI",
                ));
            }
        },
    };
    let next_end = start
        .checked_add(br.length)
        .ok_or(HlsClientError::InvalidPlaylist("HLS BYTERANGE overflow"))?;
    *cursor = Some((uri.to_owned(), next_end));
    Ok(Some(ByteRange {
        length: br.length,
        offset: Some(start),
    }))
}

fn maybe_push_init(
    role: HlsTrackRole,
    active_map: &Option<(Url, Option<ByteRange>)>,
    planned_init: &mut Option<(Url, Option<ByteRange>)>,
    out: &mut Vec<HlsAction>,
) {
    if let Some(target) = active_map
        && planned_init.as_ref() != Some(target)
    {
        out.push(HlsAction::FetchInit {
            role,
            url: target.0.clone(),
            byte_range: target.1,
        });
        *planned_init = Some(target.clone());
    }
}

type InitTarget = (Url, Option<ByteRange>);

/// Initialization state is local to a single plan. Only completed requests
/// update the track's committed map.
pub(super) struct SegmentPlan<'a> {
    base_url: &'a Url,
    active_map: Option<InitTarget>,
    planned_init: Option<InitTarget>,
}
impl<'a> SegmentPlan<'a> {
    pub(super) fn new(
        base_url: &'a Url,
        media: &MediaPlaylist,
        track: &HlsTrackState,
    ) -> HlsClientResult<Self> {
        Ok(Self {
            base_url,
            active_map: media
                .init_map
                .as_ref()
                .map(|map| resolve_init_map(base_url, map))
                .transpose()?,
            planned_init: track.committed_init.clone(),
        })
    }

    pub(super) fn schedule_ll_track(
        &mut self,
        track: &mut HlsTrackState,
        media: &MediaPlaylist,
        trailing_msn: u64,
        skipped_dependent_parts: &mut u64,
        out: &mut Vec<HlsAction>,
    ) -> HlsClientResult<()> {
        let Self {
            base_url,
            active_map,
            planned_init,
        } = self;
        #[derive(Clone)]
        enum LlItem {
            FullSegment {
                msn: u64,
                url: Url,
                byte_range: Option<ByteRange>,
                map: Option<InitTarget>,
                discontinuity: bool,
            },
            Part {
                msn: u64,
                part: u32,
                url: Url,
                byte_range: Option<ByteRange>,
                independent: bool,
                gap: bool,
                map: Option<InitTarget>,
                discontinuity: bool,
            },
        }

        let mut items: Vec<LlItem> = Vec::new();
        let mut seg_range_cursor: Option<(String, u64)> = None;
        let mut part_range_cursor: Option<(String, u64)> = None;

        for seg in &media.segments {
            if let Some(ref m) = seg.init_map {
                *active_map = Some(resolve_init_map(base_url, m)?);
            }
            let seg_br = resolve_subrange(&seg.uri, seg.byte_range, &mut seg_range_cursor)?;
            if seg.parts.is_empty() {
                items.push(LlItem::FullSegment {
                    msn: seg.sequence,
                    url: resolve_hls_url(base_url, &seg.uri)?,
                    byte_range: seg_br,
                    map: active_map.clone(),
                    discontinuity: seg.discontinuity,
                });
            } else {
                for (idx, p) in seg.parts.iter().enumerate() {
                    let p_br = resolve_subrange(&p.uri, p.byte_range, &mut part_range_cursor)?;
                    items.push(LlItem::Part {
                        msn: seg.sequence,
                        part: idx as u32,
                        url: resolve_hls_url(base_url, &p.uri)?,
                        byte_range: p_br,
                        independent: p.independent,
                        gap: p.gap,
                        map: active_map.clone(),
                        discontinuity: seg.discontinuity && idx == 0,
                    });
                }
            }
        }

        if let Some(ref m) = media.trailing_init_map {
            *active_map = Some(resolve_init_map(base_url, m)?);
        }
        for (idx, p) in media.trailing_parts.iter().enumerate() {
            let p_br = resolve_subrange(&p.uri, p.byte_range, &mut part_range_cursor)?;
            items.push(LlItem::Part {
                msn: trailing_msn,
                part: idx as u32,
                url: resolve_hls_url(base_url, &p.uri)?,
                byte_range: p_br,
                independent: p.independent,
                gap: p.gap,
                map: active_map.clone(),
                discontinuity: media.trailing_discontinuity && idx == 0,
            });
        }

        if items.is_empty() {
            return Ok(());
        }

        let start_pos = if !track.initial_sync_done && !media.end_list {
            // On live join, start from the newest independent partial segment (IDR) for immediate decode,
            // falling back to the latest item if none is marked independent.
            items
                .iter()
                .rposition(|it| match it {
                    LlItem::Part {
                        independent, gap, ..
                    } => *independent && !*gap,
                    LlItem::FullSegment { .. } => false,
                })
                .unwrap_or_else(|| items.len().saturating_sub(1))
        } else {
            0
        };

        for item in &items[start_pos..] {
            match item {
                LlItem::FullSegment {
                    msn,
                    url,
                    byte_range,
                    map,
                    discontinuity,
                } => {
                    if !track.is_segment_fully_consumed(*msn)
                        && !track.has_consumed_any_part_of(*msn)
                    {
                        track.next_expected_msn.get_or_insert(*msn);
                        track.awaiting_independent_part = false;
                        if *discontinuity {
                            *planned_init = None;
                        }
                        maybe_push_init(track.role, map, planned_init, out);
                        out.push(HlsAction::FetchSegment {
                            role: track.role,
                            url: url.clone(),
                            msn: *msn,
                            byte_range: *byte_range,
                        });
                    }
                }
                LlItem::Part {
                    msn,
                    part,
                    url,
                    byte_range,
                    independent,
                    gap,
                    map,
                    discontinuity,
                } => {
                    let is_newer = !track.is_segment_fully_consumed(*msn)
                        && track
                            .last_consumed_part
                            .is_none_or(|last| (*msn, *part) > last);
                    if !is_newer || track.consumed_parts.contains(&(*msn, *part)) {
                        continue;
                    }
                    if *discontinuity {
                        *planned_init = None;
                    }
                    if *gap {
                        track.mark_part_consumed(*msn, *part);
                        track.awaiting_independent_part = true;
                        continue;
                    }
                    if track.awaiting_independent_part && !*independent {
                        track.mark_part_consumed(*msn, *part);
                        *skipped_dependent_parts += 1;
                        continue;
                    }
                    track.next_expected_msn.get_or_insert(*msn);
                    track.next_expected_part.get_or_insert((*msn, *part));
                    track.awaiting_independent_part = false;
                    maybe_push_init(track.role, map, planned_init, out);
                    out.push(HlsAction::FetchPart {
                        role: track.role,
                        url: url.clone(),
                        msn: *msn,
                        part: *part,
                        byte_range: *byte_range,
                    });
                }
            }
        }

        Ok(())
    }

    pub(super) fn schedule_standard_track(
        &mut self,
        track: &mut HlsTrackState,
        media: &MediaPlaylist,
        out: &mut Vec<HlsAction>,
    ) -> HlsClientResult<()> {
        let Self {
            base_url,
            active_map,
            planned_init,
        } = self;
        let start_idx = if !track.initial_sync_done && !media.end_list && media.segments.len() > 2 {
            media.segments.len() - 2
        } else {
            0
        };

        let mut seg_range_cursor: Option<(String, u64)> = None;
        for (idx, seg) in media.segments.iter().enumerate() {
            if let Some(ref m) = seg.init_map {
                *active_map = Some(resolve_init_map(base_url, m)?);
            }
            let seg_br = resolve_subrange(&seg.uri, seg.byte_range, &mut seg_range_cursor)?;
            if idx < start_idx {
                continue;
            }
            if !track.is_segment_fully_consumed(seg.sequence)
                && !track.has_consumed_any_part_of(seg.sequence)
            {
                track.next_expected_msn.get_or_insert(seg.sequence);
                if seg.discontinuity {
                    *planned_init = None;
                }
                maybe_push_init(track.role, active_map, planned_init, out);
                out.push(HlsAction::FetchSegment {
                    role: track.role,
                    url: resolve_hls_url(base_url, &seg.uri)?,
                    msn: seg.sequence,
                    byte_range: seg_br,
                });
            }
        }
        Ok(())
    }
}
