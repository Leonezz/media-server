//! Join the producer's immutable NAL ordinals to captured datagrams. An
//! observation can be dropped independently of the ordinary media delivery.
use analyzer_inputs::{PacketId, RtpParameterRecord, RtpParameterSource, RtpRecordKind};
use client_utils::tap::{
    TapFrameSource, TapRtpParameter, TapRtpVideoRecord, TapRtpVideoSource, TapUnitId,
};

/// A superseded installation can refer to a packet which supplied no bytes
/// to this picture. Wait for the source without adding a false media link.
pub(super) fn change_packets(source: &Option<TapFrameSource>) -> impl Iterator<Item = &TapUnitId> {
    let changes = match source {
        Some(TapFrameSource::RtpVideo(source)) => source.changes.as_slice(),
        _ => &[],
    };
    changes.iter().flat_map(|change| match &change.source {
        TapRtpParameter::Packets { units, .. } => units.as_slice(),
        _ => &[],
    })
}

pub(super) fn resolve(
    source: &TapRtpVideoSource,
    units: &[TapUnitId],
    packet: impl Fn(&TapUnitId) -> Option<PacketId>,
) -> RtpParameterRecord {
    let kind = match source.record {
        TapRtpVideoRecord::Negotiated => RtpRecordKind::Negotiated,
        TapRtpVideoRecord::Configuration => RtpRecordKind::Configuration,
        TapRtpVideoRecord::Picture {
            inserted_prefix,
            incomplete,
        } => RtpRecordKind::Picture {
            inserted_prefix,
            incomplete: incomplete || units.iter().any(|unit| packet(unit).is_none()),
        },
    };
    let resolve_parameter = |origin: &TapRtpParameter| match origin {
        TapRtpParameter::Negotiated => RtpParameterSource::Negotiated,
        TapRtpParameter::NotCaptured => RtpParameterSource::NotCaptured,
        TapRtpParameter::BeforeGap => RtpParameterSource::BeforeGap,
        TapRtpParameter::NoUniquePacket => RtpParameterSource::NoUniquePacket,
        TapRtpParameter::Packets {
            packet_nal,
            units,
            incomplete,
        } => {
            let packets: Vec<_> = units.iter().filter_map(&packet).collect();
            RtpParameterSource::Packets {
                packet_nal: *packet_nal,
                incomplete: *incomplete || packets.len() != units.len() || packets.is_empty(),
                packets,
            }
        }
    };
    let parameters = source
        .parameters
        .iter()
        .map(|(ordinal, origin)| (*ordinal, resolve_parameter(origin)))
        .collect();
    let changes = source
        .changes
        .iter()
        .map(|change| change.map_source(resolve_parameter))
        .collect();
    RtpParameterRecord {
        table: source.table.0,
        epoch: source.epoch,
        revision: source.revision,
        binding: source.binding,
        commits: source.commits.clone(),
        selected_after: source.selected_after,
        changes,
        kind,
        parameters,
        omitted: source.omitted,
    }
}
