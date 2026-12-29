//! Join the producer's immutable NAL ordinals to captured datagrams. An
//! observation can be dropped independently of the ordinary media delivery.
use analyzer_inputs::{PacketId, RtpParameterRecord, RtpParameterSource, RtpRecordKind};
use client_utils::tap::{TapRtpParameter, TapRtpVideoRecord, TapRtpVideoSource, TapUnitId};

pub(super) fn resolve(
    source: &TapRtpVideoSource,
    packet: impl Fn(&TapUnitId) -> Option<PacketId>,
) -> RtpParameterRecord {
    let kind = match source.record {
        TapRtpVideoRecord::Negotiated => RtpRecordKind::Negotiated,
        TapRtpVideoRecord::Configuration => RtpRecordKind::Configuration,
        TapRtpVideoRecord::Picture { inserted_prefix } => {
            RtpRecordKind::Picture { inserted_prefix }
        }
    };
    let parameters = source
        .parameters
        .iter()
        .map(|(ordinal, origin)| {
            let resolved = match origin {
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
                        incomplete: *incomplete
                            || packets.len() != units.len()
                            || packets.is_empty(),
                        packets,
                    }
                }
            };
            (*ordinal, resolved)
        })
        .collect();
    RtpParameterRecord {
        table: source.table.0,
        epoch: source.epoch,
        revision: source.revision,
        kind,
        parameters,
        omitted: source.omitted,
    }
}
