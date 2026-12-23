//! A syntax tree always owns local coordinates. The inspector can independently
//! scroll the whole media or HTTP stream without changing any syntax spans.
use std::borrow::Cow;
use std::{ops::Range, sync::Arc};

use analyzer_core::{
    ByteBacking, ByteSource, EntityAnchor, InspectView, TransportId, WireDirection,
};
use rust_i18n::t;
use serde::{Deserialize, Serialize};

use crate::{AppEffect, SessionState, TransportView};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ByteDomain {
    Media,
    Received,
    Sent,
    Local,
}

impl ByteDomain {
    pub fn label(self) -> Cow<'static, str> {
        match self {
            Self::Media => t!("bitstream_media"),
            Self::Received => "Wire Rx".into(),
            Self::Sent => "Wire Tx".into(),
            Self::Local => t!("records_local"),
        }
    }

    pub fn direction(self) -> Option<WireDirection> {
        match self {
            Self::Received => Some(WireDirection::Rx),
            Self::Sent => Some(WireDirection::Tx),
            _ => None,
        }
    }
}

impl From<WireDirection> for ByteDomain {
    fn from(dir: WireDirection) -> Self {
        match dir {
            WireDirection::Rx => Self::Received,
            WireDirection::Tx => Self::Sent,
        }
    }
}

#[derive(Clone)]
struct Segment {
    local: Range<usize>,
    display: Range<usize>,
}

#[derive(Clone)]
pub struct ByteProjection {
    pub domain: ByteDomain,
    pub alternative: Option<ByteDomain>,
    pub source: ByteSource,
    segments: Arc<[Segment]>,
}

impl ByteProjection {
    fn contiguous(domain: ByteDomain, source: ByteSource, display: Range<usize>) -> Self {
        Self {
            domain,
            alternative: None,
            source,
            segments: Arc::new([Segment {
                local: 0..display.len(),
                display,
            }]),
        }
    }

    pub fn to_local(&self, byte: usize) -> Option<usize> {
        let part = self
            .segments
            .get(self.segments.partition_point(|p| p.display.end <= byte))?;
        Some(part.local.start + byte.checked_sub(part.display.start)?)
    }

    pub fn to_display(&self, local: usize) -> Option<usize> {
        let part = self
            .segments
            .get(self.segments.partition_point(|p| p.local.end <= local))?;
        Some(part.display.start + local.checked_sub(part.local.start)?)
    }

    pub fn display_ranges(&self, field: Range<usize>) -> Vec<Range<usize>> {
        let first = self
            .segments
            .partition_point(|p| p.local.end <= field.start);
        self.segments[first..]
            .iter()
            .take_while(|s| s.local.start < field.end)
            .filter_map(|s| {
                let part = s.local.start.max(field.start)..s.local.end.min(field.end);
                if part.is_empty() {
                    return None;
                }
                let start = s.display.start + (part.start - s.local.start);
                Some(start..start + part.len())
            })
            .collect()
    }

    /// A gap in a field never absorbs framing. Preserve even a one-byte split.
    pub fn describe_field(&self, field: Range<usize>) -> String {
        if field.is_empty() {
            return t!("bytes_none").into();
        }
        let ranges = self.display_ranges(field.clone());
        if ranges.is_empty() {
            return t!("bytes_no_mapping", target = self.domain.label()).into_owned();
        }
        let mapped: usize = ranges.iter().map(Range::len).sum();
        let mut label = if mapped < field.len() {
            t!("bytes_mapped", mapped = mapped, total = field.len()).into_owned()
        } else {
            format!("{mapped} B")
        };
        if ranges.len() > 1 {
            label += &t!("bytes_segments", count = ranges.len());
        }
        for part in ranges.iter().take(3) {
            label += &if part.len() == 1 {
                format!(" · 0x{:X}", part.start)
            } else {
                format!(" · 0x{:X}–{:X}", part.start, part.end - 1)
            };
        }
        if ranges.len() > 3 {
            label += " …";
        }
        label
    }
}

impl SessionState {
    /// An uncovered clock position has no local tree, but the recorded
    /// media source remains addressable through Go to.
    pub fn navigation_bytes(&self) -> ByteProjection {
        match &self.inspect_view {
            Some(view) => self.byte_projection(view),
            None => ByteProjection {
                domain: ByteDomain::Media,
                alternative: None,
                source: self.session.source.clone(),
                segments: Arc::from([]),
            },
        }
    }

    /// A split tag stays mounted under the HTTP record where it was
    /// expanded. The actual byte may come from a different record. Resolve
    /// only this position, even if the displayed domain is currently FLV.
    pub fn mounted_byte_record(&self) -> Option<TransportId> {
        if self.packet_branch.is_none() || self.transport_view != TransportView::Full {
            return None;
        }
        let view = self.inspect_view.as_ref()?;
        let ByteBacking::StreamSlice { layer_range, .. } = &view.backing else {
            return None;
        };
        let local = self.selection.selected_byte_offset.or_else(|| {
            let node = view.tree.get(self.selection.selected_node_id?)?;
            node.parent?;
            (node.span.effective_bits > 0).then(|| node.span.byte_range().start)
        })?;
        let byte = layer_range.start.checked_add(local)?;
        if byte >= layer_range.end {
            return None;
        }
        self.session
            .wire_media_spans(byte..byte + 1)
            .first()
            .map(|s| s.record)
    }

    pub fn byte_projection(&self, view: &InspectView) -> ByteProjection {
        self.project_bytes(view, self.byte_domain)
    }

    pub(super) fn project_bytes(
        &self,
        view: &InspectView,
        requested: Option<ByteDomain>,
    ) -> ByteProjection {
        let session = &self.session;
        match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => {
                let mut projection = ByteProjection::contiguous(
                    ByteDomain::Media,
                    session.source.clone(),
                    layer_range.clone(),
                );
                if self.transport_view == TransportView::Full
                    && let Some(rx) = session.wire_stream(WireDirection::Rx)
                {
                    if requested == Some(ByteDomain::Received) {
                        let segments = session
                            .wire_media_spans(layer_range.clone())
                            .into_iter()
                            .map(|s| Segment {
                                local: s.media.start - layer_range.start
                                    ..s.media.end - layer_range.start,
                                display: s.wire,
                            })
                            .collect();
                        return ByteProjection {
                            domain: ByteDomain::Received,
                            alternative: Some(ByteDomain::Media),
                            source: rx,
                            segments,
                        };
                    }
                    projection.alternative = Some(ByteDomain::Received);
                }
                projection
            }
            ByteBacking::Transport { transport_id, .. }
                if let Some((dir, range)) = session.wire_record_span(*transport_id)
                    && let Some(source) = session.wire_stream(dir) =>
            {
                let mut projection = ByteProjection::contiguous(dir.into(), source, range.clone());
                if let Some(media) = session
                    .transport_event(*transport_id)
                    .and_then(|e| e.wire.as_ref())
                    .and_then(|h| h.media_range())
                {
                    if requested == Some(ByteDomain::Media) {
                        let segments = session
                            .wire_media_spans(media)
                            .into_iter()
                            .filter(|s| s.record == *transport_id)
                            .map(|s| Segment {
                                local: s.wire.start - range.start..s.wire.end - range.start,
                                display: s.media,
                            })
                            .collect();
                        return ByteProjection {
                            domain: ByteDomain::Media,
                            alternative: Some(dir.into()),
                            source: session.source.clone(),
                            segments,
                        };
                    }
                    projection.alternative = Some(ByteDomain::Media);
                }
                projection
            }
            _ => ByteProjection::contiguous(
                ByteDomain::Local,
                ByteSource::from_bytes("Local", view.raw_bytes.clone()),
                0..view.raw_bytes.len(),
            ),
        }
    }

    /// Arrow keys traverse the displayed stream, including HTTP framing
    /// between fragments. Never use a syntax-local offset as a wire address.
    pub fn adjacent_display_byte(&self, delta: isize) -> Option<usize> {
        let view = self.inspect_view.as_ref()?;
        let projection = self.byte_projection(view);
        let selected = self
            .selection
            .selected_node_id
            .and_then(|id| view.tree.get(id));
        let start = self
            .selection
            .selected_byte_offset
            .and_then(|b| projection.to_display(b))
            .or_else(|| {
                projection
                    .display_ranges(selected?.span.byte_range())
                    .first()
                    .map(|r| r.start)
            })
            .or_else(|| projection.segments.first().map(|s| s.display.start))?;
        let next = start.checked_add_signed(delta)?;
        (next < projection.source.len()).then_some(next)
    }

    pub(crate) fn select_display_byte(&mut self, offset: usize) -> Vec<AppEffect> {
        self.select_display_position(offset, None, true)
    }

    pub(crate) fn select_display_position(
        &mut self,
        offset: usize,
        bit: Option<u8>,
        record_history: bool,
    ) -> Vec<AppEffect> {
        let projection = self.navigation_bytes();
        if offset >= projection.source.len() {
            return vec![];
        }
        if let Some(local) = projection.to_local(offset) {
            self.inspect_payload_position(local, bit);
            return vec![];
        }
        if let Some((id, local)) = projection
            .domain
            .direction()
            .and_then(|dir| self.session.wire_record_at(dir, offset))
        {
            // A split packet has its own byte mapping. Returning to its
            // enclosing chunk can change trees without changing the anchor.
            let anchor = EntityAnchor::Transport(id);
            let before = (record_history && self.selection.anchor == anchor)
                .then(|| self.current_position());
            let effects = self.select_anchor(anchor, record_history);
            self.byte_domain = Some(projection.domain);
            self.inspect_payload_position(local, bit);
            if let Some(before) = before
                && before != self.current_position()
            {
                self.navigation.history.push(before);
            }
            return effects;
        }
        if projection.domain == ByteDomain::Media
            && let Some(anchor) = self.session.media_byte_anchor(offset)
        {
            let effects = self.select_anchor(anchor, record_history);
            self.byte_domain = Some(ByteDomain::Media);
            if let Some(ByteBacking::StreamSlice { layer_range, .. }) =
                self.inspect_view.as_ref().map(|v| &v.backing)
                && layer_range.contains(&offset)
            {
                self.select_local_position(offset - layer_range.start, bit);
            }
            return effects;
        }
        vec![]
    }
}
