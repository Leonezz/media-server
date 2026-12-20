//! Resolve maps, byte ranges, and media requests in playback order.
use super::{HlsInit, HlsTrackRole, HlsTrackState, Step, resolve_hls_url};
use crate::errors::{HlsClientError, HlsClientResult, PlaylistError};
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
                    PlaylistError::EmptyMapRange,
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
        return Err(HlsClientError::InvalidPlaylist(PlaylistError::EmptyRange));
    }
    let start = match br.offset {
        Some(off) => off,
        None => match cursor {
            Some((prev_uri, next_off)) if prev_uri == uri => *next_off,
            _ => {
                return Err(HlsClientError::InvalidPlaylist(
                    PlaylistError::MissingRangeOffset,
                ));
            }
        },
    };
    let next_end = start
        .checked_add(br.length)
        .ok_or(HlsClientError::InvalidPlaylist(
            PlaylistError::RangeOverflow,
        ))?;
    *cursor = Some((uri.to_owned(), next_end));
    Ok(Some(ByteRange {
        length: br.length,
        offset: Some(start),
    }))
}

/// Initialization state is local to a single plan. Only completed requests
/// update the track's committed map.
pub(super) struct SegmentPlan<'a> {
    base_url: &'a Url,
    split: bool,
    active_map: Option<(u64, HlsInit)>,
    latest_observed_map: Option<(u64, HlsInit)>,
    planned_init: Option<HlsInit>,
    discontinuity_sequence: u64,
}

impl<'a> SegmentPlan<'a> {
    pub(super) fn new(
        base_url: &'a Url,
        media: &MediaPlaylist,
        track: &HlsTrackState,
        split: bool,
    ) -> HlsClientResult<Self> {
        let media_disc_seq = media.discontinuity_sequence.unwrap_or_default();
        let mut plan = Self {
            base_url,
            split,
            active_map: None,
            latest_observed_map: None,
            planned_init: track.committed_init.clone(),
            discontinuity_sequence: media_disc_seq,
        };
        plan.advance_map(media.init_map.as_ref(), false, media.media_sequence)?;
        if media.skip.as_ref().is_some_and(|s| s.skipped_segments > 0)
            && let (Some(committed), Some(committed_msn)) =
                (&track.committed_init, track.committed_init_msn)
            && committed.discontinuity_sequence == media_disc_seq
            && (plan.active_map.is_none() || committed_msn > media.media_sequence)
        {
            plan.active_map = Some((committed_msn, committed.clone()));
            plan.latest_observed_map = Some((committed_msn, committed.clone()));
        }
        Ok(plan)
    }

    /// Empty live snapshots may already declare the companion clock.
    /// Never move the final MAP ahead of earlier media in this plan.
    pub(super) fn plan_empty_init(&mut self, track: &HlsTrackState, out: &mut Vec<Step>) {
        if self.split
            && out.is_empty()
            && !track.end_list_seen
            && self.active_map.as_ref().is_some_and(|(_, init)| {
                track.timeline_epoch() != Some(init.discontinuity_sequence)
            })
        {
            Self::push_init(&mut self.planned_init, track.role, &self.active_map, out);
        }
    }

    // A GAP still occupies time on its companion's clock. Pair the MAP
    // at the first selected item, even when playable samples arrive later.
    fn needs_init(&self, gap: bool, disc: u64) -> bool {
        !gap || (self.split
            && self
                .planned_init
                .as_ref()
                .is_none_or(|init| init.discontinuity_sequence != disc))
    }

    pub(super) fn discontinuity_sequence(&self) -> u64 {
        self.discontinuity_sequence
    }

    pub(super) fn finish_map_tracking(self, track: &mut HlsTrackState) {
        if let Some(obs) = self.latest_observed_map {
            track.latest_observed_map = Some(obs);
        }
    }

    /// Count tags before filtering consumed, unavailable, or dependent media.
    fn advance_map(
        &mut self,
        map: Option<&InitMap>,
        discontinuity: bool,
        msn: u64,
    ) -> HlsClientResult<()> {
        if discontinuity {
            self.discontinuity_sequence = self.discontinuity_sequence.checked_add(1).ok_or(
                HlsClientError::InvalidPlaylist(PlaylistError::DiscontinuityOverflow),
            )?;
        }
        if let Some(map) = map {
            let (url, byte_range) = resolve_init_map(self.base_url, map)?;
            let init = HlsInit {
                url,
                byte_range,
                discontinuity_sequence: self.discontinuity_sequence,
            };
            self.active_map = Some((msn, init.clone()));
            self.latest_observed_map = Some((msn, init));
        } else if let Some((map_msn, init)) = &mut self.active_map {
            if discontinuity {
                *map_msn = msn;
            }
            init.discontinuity_sequence = self.discontinuity_sequence;
            self.latest_observed_map = Some((*map_msn, init.clone()));
        }
        Ok(())
    }

    fn push_init(
        planned: &mut Option<HlsInit>,
        role: HlsTrackRole,
        map: &Option<(u64, HlsInit)>,
        out: &mut Vec<Step>,
    ) {
        if let Some((map_msn, init)) = map
            && planned.as_ref() != Some(init)
        {
            out.push(Step::Init {
                role,
                init: init.clone(),
                map_msn: *map_msn,
            });
            *planned = Some(init.clone());
        }
    }

    pub(super) fn schedule_ll_track(
        &mut self,
        track: &mut HlsTrackState,
        media: &MediaPlaylist,
        trailing_msn: u64,
        out: &mut Vec<Step>,
    ) -> HlsClientResult<()> {
        let base_url = self.base_url;
        #[derive(Clone)]
        enum LlItem {
            FullSegment {
                msn: u64,
                url: Url,
                byte_range: Option<ByteRange>,
                duration_secs: f64,
                gap: bool,
                map: Option<(u64, HlsInit)>,
                discontinuity_sequence: u64,
            },
            Part {
                msn: u64,
                part: u32,
                url: Url,
                byte_range: Option<ByteRange>,
                independent: bool,
                duration_secs: f64,
                gap: bool,
                map: Option<(u64, HlsInit)>,
                discontinuity_sequence: u64,
            },
        }

        let mut items: Vec<LlItem> = Vec::new();
        let mut seg_range_cursor: Option<(String, u64)> = None;
        let mut part_range_cursor: Option<(String, u64)> = None;

        for seg in &media.segments {
            self.advance_map(seg.init_map.as_ref(), seg.discontinuity, seg.sequence)?;
            let seg_br = resolve_subrange(&seg.uri, seg.byte_range, &mut seg_range_cursor)?;
            if seg.parts.is_empty() {
                items.push(LlItem::FullSegment {
                    msn: seg.sequence,
                    url: resolve_hls_url(base_url, &seg.uri)?,
                    byte_range: seg_br,
                    duration_secs: seg.duration,
                    gap: seg.gap,
                    map: self.active_map.clone(),
                    discontinuity_sequence: self.discontinuity_sequence,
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
                        duration_secs: p.duration,
                        gap: p.gap,
                        map: self.active_map.clone(),
                        discontinuity_sequence: self.discontinuity_sequence,
                    });
                }
            }
        }

        self.advance_map(
            media.trailing_init_map.as_ref(),
            media.trailing_discontinuity,
            trailing_msn,
        )?;
        for (idx, p) in media.trailing_parts.iter().enumerate() {
            let p_br = resolve_subrange(&p.uri, p.byte_range, &mut part_range_cursor)?;
            items.push(LlItem::Part {
                msn: trailing_msn,
                part: idx as u32,
                url: resolve_hls_url(base_url, &p.uri)?,
                byte_range: p_br,
                independent: p.independent,
                duration_secs: p.duration,
                gap: p.gap,
                map: self.active_map.clone(),
                discontinuity_sequence: self.discontinuity_sequence,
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
                    duration_secs,
                    gap,
                    map,
                    discontinuity_sequence,
                } => {
                    if !track.is_segment_fully_consumed(*msn) {
                        track.next_expected_msn.get_or_insert(*msn);
                        if self.needs_init(*gap, *discontinuity_sequence) {
                            Self::push_init(&mut self.planned_init, track.role, map, out);
                        }
                        out.push(Step::Segment {
                            role: track.role,
                            url: url.clone(),
                            msn: *msn,
                            byte_range: *byte_range,
                            duration_secs: *duration_secs,
                            gap: *gap,
                            discontinuity_sequence: *discontinuity_sequence,
                        });
                    }
                }
                LlItem::Part {
                    msn,
                    part,
                    url,
                    byte_range,
                    independent,
                    duration_secs,
                    gap,
                    map,
                    discontinuity_sequence,
                } => {
                    let is_newer = !track.is_segment_fully_consumed(*msn)
                        && track
                            .last_consumed_part
                            .is_none_or(|last| (*msn, *part) > last);
                    if !is_newer || track.consumed_parts.contains(&(*msn, *part)) {
                        continue;
                    }
                    // Parts later in this plan must not move the playback cursor
                    // past an earlier full segment that has not been delivered.
                    if *track.next_expected_msn.get_or_insert(*msn) == *msn {
                        track.next_expected_part.get_or_insert((*msn, *part));
                    }
                    if self.needs_init(*gap, *discontinuity_sequence) {
                        Self::push_init(&mut self.planned_init, track.role, map, out);
                    }
                    out.push(Step::Part {
                        role: track.role,
                        url: url.clone(),
                        msn: *msn,
                        part: *part,
                        byte_range: *byte_range,
                        independent: *independent,
                        duration_secs: *duration_secs,
                        gap: *gap,
                        discontinuity_sequence: *discontinuity_sequence,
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
        out: &mut Vec<Step>,
    ) -> HlsClientResult<()> {
        let base_url = self.base_url;
        let start_idx = if !track.initial_sync_done && !media.end_list && media.segments.len() > 2 {
            media.segments.len() - 2
        } else {
            0
        };

        let mut seg_range_cursor: Option<(String, u64)> = None;
        for (idx, seg) in media.segments.iter().enumerate() {
            self.advance_map(seg.init_map.as_ref(), seg.discontinuity, seg.sequence)?;
            let seg_br = resolve_subrange(&seg.uri, seg.byte_range, &mut seg_range_cursor)?;
            if idx < start_idx {
                continue;
            }
            if !track.is_segment_fully_consumed(seg.sequence) {
                track.next_expected_msn.get_or_insert(seg.sequence);
                if self.needs_init(seg.gap, self.discontinuity_sequence) {
                    Self::push_init(&mut self.planned_init, track.role, &self.active_map, out);
                }
                out.push(Step::Segment {
                    role: track.role,
                    url: resolve_hls_url(base_url, &seg.uri)?,
                    msn: seg.sequence,
                    byte_range: seg_br,
                    duration_secs: seg.duration,
                    gap: seg.gap,
                    discontinuity_sequence: self.discontinuity_sequence,
                });
            }
        }
        let trailing_msn = super::playlist::compute_trailing_msn(media);
        self.advance_map(
            media.trailing_init_map.as_ref(),
            media.trailing_discontinuity,
            trailing_msn,
        )?;
        Ok(())
    }
}
