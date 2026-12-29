//! Observe the parameter table's actual effects before the sequencer
//! discards parameter-only groups or replaces the prefix of an IDR.
use std::{collections::HashMap, sync::Arc};

use codec_common::{
    errors::CodecCommonResult,
    video::{
        ParameterEffect, ParameterEvent, ParameterKey, ParameterKind, ParameterPhase, VideoConfig,
    },
};
use codec_h264::nalu::NalUnit;

use super::{AvcParameters, AvcSnapshot, RtpH264BufferItem};
use crate::packet::sequencer::{ParameterOrigin, ParameterOrigins};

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
}

#[derive(Default, Clone)]
struct Owners {
    slots: HashMap<ParameterKey, ParameterOrigin>,
    packets: usize,
}

impl Owners {
    fn replace(&mut self, key: ParameterKey, source: Option<ParameterOrigin>) {
        if let Some(old) = self.slots.remove(&key) {
            self.packets -= old.packet_count();
        }
        if let Some(mut source) = source {
            if self.packets + source.packet_count() > ParameterOrigins::MAX_PACKETS {
                // Do not fall through to an SDP owner after a lost installation.
                source = ParameterOrigin::Unavailable;
            }
            self.packets += source.packet_count();
            self.slots.insert(key, source);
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
            result.push(ordinal, self.slots.get(&key).unwrap_or(prior).clone());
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
        }));
    }

    pub(super) fn capture(&self, item: &mut RtpH264BufferItem, first: usize) {
        let Self::Recording(trace) = self else { return };
        for (ordinal, nal) in item.nal_units.iter().enumerate() {
            if nal.header.nal_unit_type.parameter_kind().is_some() {
                item.parameter_nals.push(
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
    ) -> CodecCommonResult<()> {
        let Self::Recording(trace) = self else {
            parameters.update(units)?;
            *self = Self::Unobserved;
            return Ok(());
        };
        // A PPS-only announcement is checked together with the first in-band SPS.
        let seeded = units.len() - item.nal_units.len();
        let mut staged = trace.owners.clone();
        let mut prefix = None;
        let published = parameters.update_with(units, |event| match event {
            ParameterEvent::Change {
                ordinal, effect, ..
            } => match effect {
                ParameterEffect::Installed(key) => {
                    let source = ordinal
                        .checked_sub(seeded)
                        .map_or(ParameterOrigin::Negotiated, |i| item.parameter_nals.at(i));
                    Arc::make_mut(&mut staged).replace(key, Some(source));
                }
                ParameterEffect::Invalidated(key) => Arc::make_mut(&mut staged).replace(key, None),
                _ => {}
            },
            ParameterEvent::Snapshot {
                phase: ParameterPhase::Prefix,
                ..
            } => {
                prefix = Some(staged.clone());
            }
            _ => {}
        })?;
        if published {
            trace.active = prefix
                .zip(parameters.active.as_ref())
                .map(|(owners, active)| owners.publication(active, &trace.prior))
                .unwrap_or_default();
        }
        trace.owners = staged;
        Ok(())
    }

    pub(super) fn active(&self) -> ParameterOrigins {
        match self {
            Self::Recording(trace) => trace.active.clone(),
            _ => ParameterOrigins::default(),
        }
    }
}
