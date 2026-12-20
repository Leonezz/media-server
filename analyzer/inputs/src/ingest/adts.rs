use codec_aac::{
    adts::{AdtsFrame, AdtsHeader},
    errors::AACCodecError,
};
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnit, SubUnitId,
        TrackId, TrackKind,
    },
    source::ByteSource,
};

/// Ingest raw ISO/IEC 13818-7 AAC ADTS frames (`0xFFF` syncword).
pub fn ingest_aac_adts(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_aac_adts_observed(source, &mut ())
}

pub(super) fn ingest_aac_adts_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let first = match AdtsHeader::parse(bytes) {
        Ok(header) => Some(header),
        // A recognizable syncword followed by a short header is inspectable
        // even when there is not yet enough information to label the track.
        Err(AACCodecError::Wire(WireCodecError::UnexpectedEof { .. })) if bytes.len() >= 2 => None,
        Err(err) => {
            return Err(err).ctx(AnalyzerError::RecordingHeader, |error| {
                frame!(
                    "analyzer.adts_header",
                    format = "AAC ADTS",
                    offset = 0usize,
                    bytes = bytes.len()
                )
                .with_reason(error.diagnostic())
            });
        }
    };
    let sample_rate = first.map(|h| h.sample_rate);
    let channels = first.and_then(AdtsHeader::channels);
    let label = match (sample_rate, channels) {
        (Some(rate), Some(count)) => format!("AAC ADTS ({rate}Hz, {count}ch)"),
        (Some(rate), None) => format!("AAC ADTS ({rate}Hz)"),
        _ => "AAC ADTS".to_owned(),
    };
    let mut timescale = sample_rate.unwrap_or(1_000_000);
    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Audio,
            codec: crate::codecs::AAC,
            label,
            timescale,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate,
            channels,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        }],
        ..Default::default()
    };

    let mut offset = 0;
    let mut ticks = 0u64;
    while offset < bytes.len() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let remaining = &bytes[offset..];
        let parsed = AdtsFrame::parse(remaining);
        // A damaged CRC table or short payload need not discard a readable
        // header. Keep the declared boundary so later frames remain reachable.
        let header = match &parsed {
            Ok(frame) => Some(frame.header),
            Err(_) => AdtsHeader::parse(remaining).ok(),
        };
        let len = header
            .filter(|h| h.aac_frame_length >= AdtsHeader::LEN)
            .map_or(remaining.len(), |h| h.aac_frame_length.min(remaining.len()));
        let end = offset + len;
        let payload_start = offset + header.map_or(len, |h| h.payload_offset().min(len));
        if let Some(h) = header
            && !timescale.is_multiple_of(h.sample_rate)
        {
            // The LCM of the 13 ADTS sample rates preserves the exact elapsed
            // time if the stream changes rate between frames.
            const COMMON_CLOCK: u32 = 28_224_000;
            // Convert the prefix once, before publication. A constant-rate stream
            // keeps its native sample ticks and all frames share the track clock.
            let factor = u64::from(COMMON_CLOCK / timescale);
            ticks *= factor;
            timescale = COMMON_CLOCK;
            draft.tracks[0].timescale = timescale;
            for (_, time) in draft.frame_times.iter_mut() {
                time.domain = crate::ClockDomain::MediaPts { timescale };
                time.denominator = timescale;
                time.ticks *= factor;
                time.elapsed_ticks *= i128::from(factor);
            }
        }
        let frame_ticks =
            header.map(|h| 1024 * h.block_count() as u64 * u64::from(timescale / h.sample_rate));
        let time = crate::FrameTime {
            domain: crate::ClockDomain::MediaPts { timescale },
            ticks,
            elapsed_ticks: ticks.into(),
            numerator: 1,
            denominator: timescale,
        };
        let pts_us = time.micros();
        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let sub_id = SubUnitId(draft.sub_units.len() as u32);
        let dts_ms = pts_us / 1000;
        let summary = match &parsed {
            Ok(_) => format!("AAC ADTS #{} ({len}B)", draft.frames.len()),
            Err(err) => format!(
                "AAC ADTS #{} · {} at byte {offset}",
                draft.frames.len(),
                err.diagnostic_or("aac.frame").code()
            ),
        };

        draft.sub_units.push(SubUnit {
            id: sub_id,
            frame_id,
            kind: crate::units::AAC_ADTS_FRAME,
            label: summary.clone(),
            byte_range: offset..end,
            inspect_target: crate::targets::AAC_ADTS_FRAME,
        });
        draft.packets.push(PacketRecord {
            id: pkt_id,
            index: draft.packets.len(),
            arrival_us: pts_us,
            protocol: "ADTS".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: offset..end,
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::AAC_ADTS_FRAME,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: FrameKind::Audio,
            codec: crate::codecs::AAC,
            dts_ms,
            pts_ms: dts_ms,
            cts_ms: 0,
            duration_ms: frame_ticks.map(|count| (count * 1000 / u64::from(timescale)) as i64),
            byte_range: offset..end,
            payload_range: payload_start..end,
            gop_index: 0,
            sub_units: vec![sub_id],
            packet_ids: vec![pkt_id],
            is_corrupted: parsed.is_err(),
            is_error_propagated: false,
            summary,
        });

        draft.frame_times.insert(frame_id, time);
        ticks += frame_ticks.unwrap_or_default();
        offset = end;
    }

    Ok(draft)
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;

    use super::*;

    const SINGLE: [u8; 9] = [0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb];
    const PROTECTED: [u8; 17] = [
        0xff, 0xf0, 0x4c, 0x80, 2, 0x3f, 0xfd, 0, 3, 0, 1, 0xe0, 0, 2, 0xe0, 0, 3,
    ];

    fn ingest(parts: &[&[u8]]) -> IngestDraft {
        let source = ByteSource::from_bytes("test.aac", Bytes::from(parts.concat()));
        ingest_aac_adts(&source).unwrap()
    }

    #[test]
    fn all_adts_anchors_inspect_the_same_frame_once() {
        use crate::{EntityAnchor, inspect_lineage_node};
        let source = ByteSource::from_bytes("two.aac", Bytes::from([SINGLE, SINGLE].concat()));
        let session = crate::Inputs::from_source(source, crate::formats::ADTS).unwrap();
        for anchor in [
            EntityAnchor::Frame(FrameId(1)),
            EntityAnchor::Packet(PacketId(1)),
            EntityAnchor::SubUnit(SubUnitId(1)),
        ] {
            let stack = session.resolve_lineage(anchor);
            assert_eq!(stack.slots.len(), 1);
            let node = stack.active_node().unwrap();
            assert_eq!(node.byte_range, 9..18);
            let view = inspect_lineage_node(&session, node).unwrap();
            assert_eq!(view.target, crate::targets::AAC_ADTS_FRAME);
            assert_eq!(
                view.tree
                    .find_by_path("raw_data_block")
                    .unwrap()
                    .span
                    .byte_range(),
                7..9
            );
        }
    }

    #[test]
    fn indexes_complete_frames_and_keeps_short_tails_inspectable() {
        let draft = ingest(&[&PROTECTED, &SINGLE, &PROTECTED[..4]]);
        assert_eq!(draft.frames.len(), 3);
        assert_eq!(draft.frames[0].payload_range, 11..17);
        assert!(!draft.frames[0].is_corrupted);
        assert_eq!(draft.frames[1].payload_range, 24..26);
        assert_eq!(draft.packets[1].arrival_us, 42_666);
        assert_eq!(draft.frames[2].byte_range, 26..30);
        assert!(draft.frames[2].is_corrupted && draft.frames[2].payload_range.is_empty());
        for i in 0..3 {
            assert_eq!(
                draft.packets[i].inspect_target,
                crate::targets::AAC_ADTS_FRAME
            );
            assert_eq!(
                draft.sub_units[i].inspect_target,
                crate::targets::AAC_ADTS_FRAME
            );
            assert_eq!(draft.sub_units[i].byte_range, draft.frames[i].byte_range);
        }
        for len in 2..PROTECTED.len() {
            let short = ingest(&[&PROTECTED[..len]]);
            assert!(short.frames[0].is_corrupted);
            assert_eq!(short.frames[0].byte_range, 0..len);
            assert_eq!(short.frames[0].payload_range, 11.min(len)..len);
        }
    }

    #[test]
    fn malformed_length_and_position_table_do_not_consume_another_frame() {
        let mut bad = PROTECTED;
        bad[8] = 2;
        let mut no_body = SINGLE;
        no_body[4] = 0;
        no_body[5] = 0xff; // frame length = 7
        let draft = ingest(&[&bad, &no_body[..7], &SINGLE]);
        assert_eq!(draft.frames.len(), 3);
        assert!(draft.frames[0].is_corrupted && draft.frames[1].is_corrupted);
        assert!(!draft.frames[2].is_corrupted);
        assert_eq!(draft.frames[2].payload_range, 31..33);
    }

    #[test]
    fn respects_channel_configuration_and_sample_clock_changes() {
        let mut pce = SINGLE;
        pce[3] = 0;
        assert_eq!(ingest(&[&pce]).tracks[0].channels, None);
        let mut eight_channels = SINGLE;
        eight_channels[2] |= 1;
        eight_channels[3] = 0xc0;
        assert_eq!(ingest(&[&eight_channels]).tracks[0].channels, Some(8));
        let mut at_32k = SINGLE;
        at_32k[2] = 0x54;
        let native = ingest(&[&SINGLE, &SINGLE]);
        assert_eq!(native.tracks[0].timescale, 48_000);
        assert_eq!(native.frame_times[&FrameId(1)].ticks, 1024);

        let mut at_44k = SINGLE;
        at_44k[2] = 0x50;
        let draft = ingest(&[&SINGLE, &SINGLE, &at_32k, &at_44k, &SINGLE]);
        let timescale = draft.tracks[0].timescale;
        assert_eq!(timescale, 28_224_000);
        assert_eq!(draft.tracks[0].sample_rate, Some(48_000));
        let mut ticks = 0;
        for (i, rate) in [48_000, 48_000, 32_000, 44_100, 48_000]
            .into_iter()
            .enumerate()
        {
            let time = draft.frame_times[&FrameId(i as u32)];
            assert_eq!(time.domain, crate::ClockDomain::MediaPts { timescale });
            assert_eq!(time.denominator, timescale);
            assert_eq!(time.ticks, ticks);
            assert_eq!(time.elapsed_ticks, i128::from(ticks));
            assert_eq!(time.micros(), draft.packets[i].arrival_us);
            ticks += 1024 * u64::from(timescale / rate);
        }
        assert_eq!(draft.packets[1].arrival_us, 21_333);
        assert_eq!(draft.packets[3].arrival_us, 74_666);
    }
}
