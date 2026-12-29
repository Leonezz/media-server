//! Trace the parameter table at the same point as each accepted write.
//! Parameter-only PES packets need not yield a configuration or a picture.

use std::{collections::BTreeMap, ops::Range};

use bytes::Bytes;
use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind, ParameterNal, ParameterOmissions};

use super::{PacketSliceRef, Pid, StreamCodec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoPesOutput {
    ParametersOnly,
    Configuration,
    Sample,
    ConfigurationAndSample,
}

/// Emitted before the indicated frame(s). A configuration is synthesized,
/// so a PES that also yields a sample owns just one list of NALs.
#[derive(Debug)]
pub struct VideoPes<'a> {
    pub pid: Pid,
    pub codec: StreamCodec,
    /// First PES with a parameter decision or output in this PID's table.
    /// Unrelated AUD/SEI before it do not pin a capture packet identity.
    pub first_packet: u64,
    /// First packet of the preceding PES with parameter decisions, if any.
    pub previous_update: Option<u64>,
    pub packet_seqs: &'a [u64],
    pub payload_slices: &'a [PacketSliceRef],
    pub after_discontinuity: bool,
    pub output: VideoPesOutput,
    pub changes: Vec<ParameterNal>,
    /// Decisions beyond the recording limit still take effect.
    pub omitted: ParameterOmissions,
}

// Bound auxiliary storage independently of the size of the PES.
const MAX_DECISIONS: usize = 4096;

pub(super) struct VideoChanges {
    enabled: bool,
    /// A validated installation or repeat, independent of trace retention.
    pub(super) accepted: bool,
    pub(super) entries: Vec<ParameterNal>,
    pub(super) omitted: ParameterOmissions,
}

impl VideoChanges {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            accepted: false,
            entries: Vec::new(),
            omitted: ParameterOmissions::default(),
        }
    }

    pub(super) fn observed(&self) -> bool {
        self.omitted.count() > 0 || !self.entries.is_empty()
    }

    fn record(&mut self, ordinal: usize, range: Range<usize>, effect: ParameterEffect) {
        if self.enabled && self.entries.len() < MAX_DECISIONS {
            self.entries.push(ParameterNal {
                ordinal,
                range,
                effect,
            });
        } else {
            self.omitted.record(ordinal);
        }
    }

    pub(super) fn reject(&mut self, ordinal: usize, range: Range<usize>, kind: ParameterKind) {
        self.record(ordinal, range, ParameterEffect::Rejected { kind, id: None });
    }

    pub(super) fn install(
        &mut self,
        table: &mut BTreeMap<u8, Bytes>,
        key: ParameterKey,
        bytes: Bytes,
        ordinal: usize,
        range: Range<usize>,
    ) -> bool {
        let effect = if table.get(&key.id) == Some(&bytes) {
            ParameterEffect::Unchanged(key)
        } else {
            table.insert(key.id, bytes);
            ParameterEffect::Installed(key)
        };
        self.accepted = true;
        self.record(ordinal, range, effect);
        effect.changed()
    }
}
