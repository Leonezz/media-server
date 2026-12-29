//! Observe the parameter table's actual effects before the sequencer
//! discards parameter-only groups or replaces the prefix of an IDR.
use std::{collections::HashMap, sync::Arc};

use codec_common::{
    errors::CodecCommonResult,
    video::{
        ParameterCommit, ParameterEffect, ParameterEvent, ParameterKey, ParameterKind,
        ParameterPhase, VideoConfig,
    },
};
use codec_h264::nalu::NalUnit;

use super::{AvcParameters, AvcSnapshot, RtpH264BufferItem};
use crate::packet::sequencer::{
    ParameterBinding, ParameterChanges, ParameterOrigin, ParameterOrigins,
};

#[derive(Default)]
pub(super) enum AvcOrigins {
    /// Before any RTP input the only possible prior owners are SDP entries.
    #[default]
    Negotiated,
    Unobserved,
    Recording(Box<Trace>),
}

pub(super) struct Trace {
    epoch: u64,
    prior: ParameterOrigin,
    owners: Arc<Owners>,
    active: ParameterOrigins,
    binding: u64,
    pending: ParameterChanges,
}

#[derive(Default, Clone)]
struct Owners {
    slots: HashMap<ParameterKey, (u64, ParameterOrigin)>,
    version: u64,
    packets: usize,
}

impl Owners {
    fn replace(&mut self, key: ParameterKey, source: Option<ParameterOrigin>) {
        if let Some((_, old)) = self.slots.remove(&key) {
            self.packets -= old.packet_count();
        }
        if let Some(mut source) = source {
            if self.packets + source.packet_count() > ParameterOrigins::MAX_PACKETS {
                // Do not fall through to an SDP owner after a lost installation.
                source = ParameterOrigin::Unavailable;
            }
            self.packets += source.packet_count();
            self.version += 1;
            self.slots.insert(key, (self.version, source));
        }
    }

    /// Use the record's typed IDs, not the order in which SPS and PPS arrived.
    fn publication(&self, snapshot: &AvcSnapshot, prior: &ParameterOrigin) -> ParameterOrigins {
        let mut result = ParameterOrigins::default();
        let VideoConfig::H264(config) = &snapshot.config.1 else {
            return result;
        };
        let Some(record) = &config.avc_decoder_configuration_record else {
            return result;
        };
        let sequences = record
            .sequence_parameter_sets
            .iter()
            .map(|s| ParameterKey::new(ParameterKind::Sps, s.parameter_set.seq_parameter_set_id));
        let pictures = record
            .picture_parameter_sets
            .iter()
            .map(|p| ParameterKey::new(ParameterKind::Pps, p.parameter_set.pic_parameter_set_id));
        for (ordinal, key) in sequences.chain(pictures).enumerate() {
            if let Some((version, source)) = self.slots.get(&key) {
                result.push(ordinal, source.clone());
                result.bind(ordinal, *version);
            } else {
                result.push(ordinal, prior.clone());
            }
        }
        result
    }
}

impl AvcOrigins {
    pub(super) fn begin_epoch(&mut self, epoch: u64, parameters: &AvcParameters) {
        if let Self::Recording(trace) = self {
            trace.epoch = epoch;
            return;
        }
        let prior = match self {
            Self::Negotiated => ParameterOrigin::Negotiated,
            _ => ParameterOrigin::Unavailable,
        };
        let owners = Arc::<Owners>::default();
        let active = parameters
            .active
            .as_ref()
            .map(|s| owners.publication(s, &prior))
            .unwrap_or_default();
        *self = Self::Recording(Box::new(Trace {
            epoch,
            prior,
            owners,
            active,
            binding: 0,
            pending: ParameterChanges::default(),
        }));
    }

    pub(super) fn capture(&self, item: &mut RtpH264BufferItem, first: usize) {
        let Self::Recording(trace) = self else { return };
        for (ordinal, nal) in item.nal_units.iter().enumerate() {
            if nal.header.nal_unit_type.parameter_kind().is_some() {
                item.parameters.sample.push(
                    ordinal,
                    ParameterOrigin::from_packets(
                        trace.epoch,
                        first + ordinal,
                        &item.rtp_header.origins,
                    ),
                );
            }
        }
    }

    pub(super) fn update(
        &mut self,
        parameters: &mut AvcParameters,
        units: &[NalUnit],
        item: &RtpH264BufferItem,
    ) -> CodecCommonResult<ParameterBinding> {
        let Self::Recording(trace) = self else {
            parameters.update(units)?;
            *self = Self::Unobserved;
            return Ok(ParameterBinding::default());
        };
        // A PPS-only announcement is checked together with the first in-band SPS.
        let seeded = units.len() - item.nal_units.len();
        let mut staged = trace.owners.clone();
        let mut prefix = None;
        let mut trial = ParameterBinding::default();
        let published = parameters.update_with(units, |event| match event {
            ParameterEvent::Change {
                phase,
                ordinal,
                effect,
            } => {
                let sample_ordinal = ordinal.checked_sub(seeded);
                let source = sample_ordinal.map_or(ParameterOrigin::Negotiated, |i| {
                    item.parameters.sample.at(i)
                });
                match effect {
                    ParameterEffect::Installed(key) => {
                        Arc::make_mut(&mut staged).replace(key, Some(source.clone()));
                    }
                    ParameterEffect::Invalidated(key) => {
                        Arc::make_mut(&mut staged).replace(key, None)
                    }
                    _ => {}
                }
                let changes = if phase == ParameterPhase::Tail {
                    &mut trial.tail
                } else {
                    &mut trial.prefix
                };
                changes.push(ParameterCommit {
                    phase,
                    effect,
                    version: staged.version,
                    source,
                    sample_ordinal,
                    config_ordinal: None,
                });
            }
            ParameterEvent::Snapshot {
                phase: ParameterPhase::Prefix,
                ..
            } => {
                prefix = Some(staged.clone());
            }
            _ => {}
        })?;
        // An accepted SPS can leave its PPS unavailable. The committed
        // table advances, but no new prefix exists for the reader to use.
        if published && let Some((owners, active)) = prefix.zip(parameters.active.as_ref()) {
            trace.binding = owners.version;
            trace.active = owners.publication(active, &trace.prior);
            trial.prefix.select();
        }
        trace.owners = staged;
        trial.version = trace.binding;
        Ok(trial)
    }

    pub(super) fn defer(&mut self, updates: ParameterBinding) {
        let Self::Recording(trace) = self else { return };
        trace.pending.defer(updates);
    }

    pub(super) fn finish(&mut self, mut updates: ParameterBinding) -> ParameterBinding {
        let Self::Recording(trace) = self else {
            return updates;
        };
        trace.pending.append(updates.prefix);
        updates.prefix = std::mem::take(&mut trace.pending);
        updates.config = trace.active.clone();
        updates
    }
}
