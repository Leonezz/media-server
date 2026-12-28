use super::*;
use crate::{
    Inputs,
    ingest::flv::{FlvTagIndexer, ingest_flv},
    source::ByteSource,
};

const SURROUND: &[u8] = include_bytes!("../../../../../../codec/ac3/tests/surround.ac3");

fn tag(timestamp: u32, chunks: &[&[u8]]) -> Bytes {
    let len: usize = chunks.iter().map(|p| p.len()).sum();
    assert!(len <= 0xff_ffff);
    let time = timestamp.to_be_bytes();
    let mut data = vec![8];
    data.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
    data.extend_from_slice(&time[1..]);
    data.extend_from_slice(&[time[0], 0, 0, 0]);
    for part in chunks {
        data.extend_from_slice(part);
    }
    data.into()
}

fn file(tags: &[Bytes]) -> Bytes {
    let mut data = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
    for tag in tags {
        data.extend_from_slice(tag);
        data.extend_from_slice(&(tag.len() as u32).to_be_bytes());
    }
    data.into()
}

// Complete zero-quantized Layer III frames. Header bytes, sizes and time
// expectations are independent of the codec or FLV writer under test.
fn mp3(header: [u8; 4], len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    data[..4].copy_from_slice(&header);
    data
}

#[test]
fn signed_tag_times_preserve_raw_ticks_and_offsets_across_zero() {
    let frame = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let raw = 0xffff_fffe;
    let data = file(&[tag(raw, &[b"\x20", &frame, &frame])]);
    let session = Inputs::from_bytes("negative.flv", data, None).unwrap();
    assert_eq!(session.packets[0].arrival_us, -2_000);
    assert_eq!(session.frames[0].dts_ms, -2);
    assert_eq!(session.frames[1].dts_ms, 22);
    let start = session.frame_time(FrameId(0)).unwrap();
    assert_eq!(start.ticks, u64::from(raw));
    assert_eq!(start.micros(), -2_000);
    assert_eq!(session.frame_time(FrameId(1)).unwrap().micros(), 22_000);

    let data = file(&[tag(
        raw,
        &[b"\x97\x02\x07\xa1\x20\x01ac-3", SURROUND, SURROUND],
    )]);
    let session = Inputs::from_bytes("modex.flv", data, None).unwrap();
    assert_eq!(session.packets[0].arrival_us, -1_500);
    assert_eq!(session.frame_time(FrameId(0)).unwrap().micros(), -1_500);
    assert_eq!(session.frame_time(FrameId(1)).unwrap().micros(), 30_500);
    let clock = session
        .queries()
        .container()
        .unwrap()
        .clock_adjustment(FrameId(1))
        .unwrap();
    assert_eq!(clock.base_ms, -2);
    assert_eq!(clock.modifier_ns.unwrap().value, 500_000);
    assert_eq!(clock.sample_offset.as_ref().unwrap().offset_ns, 32_000_000);
}

#[test]
fn legacy_and_enhanced_mp3_share_the_physical_tag_and_the_sample_clock() {
    let a = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let b = mp3([0xff, 0xfb, 0x96, 0x04], 385);
    // The first legacy header claims 5.5 kHz and mono.
    let tags = [tag(22, &[b"\x20", &a, &b]), tag(70, &[b"\x91.mp3", &a])];
    let data = file(&tags);
    let mut live = IngestDraft::default();
    let mut indexer = FlvTagIndexer::default();
    let mut offset = 13;
    for tag in &tags {
        indexer.push_tag(&mut live, tag, offset).unwrap();
        offset += tag.len() + 4;
    }
    let local = ingest_flv(&ByteSource::from_bytes("audio.flv", data.clone())).unwrap();
    assert_eq!(live.frames, local.frames);
    assert_eq!(live.sub_units, local.sub_units);
    assert_eq!(live.packets, local.packets);
    assert_eq!(live.frame_times, local.frame_times);
    assert_eq!(
        live.container_configs.flv.adjustments,
        local.container_configs.flv.adjustments
    );

    let session = Inputs::from_bytes("audio.flv", data, None).unwrap();
    assert_eq!(
        (
            session.tracks.len(),
            session.packets.len(),
            session.frames.len()
        ),
        (1, 2, 3)
    );
    let track = &session.tracks[0];
    assert_eq!(track.codec, crate::codecs::MP3);
    assert_eq!((track.sample_rate, track.channels), (Some(48_000), Some(2)));
    assert!(track.decoder_config.is_none());
    let first = &session.packets[0];
    assert_eq!(first.byte_range, 13..13 + tags[0].len());
    assert_eq!(first.frame_id, Some(FrameId(0)));
    assert_eq!(first.extra_frame_ids, [FrameId(1)]);
    assert_eq!(session.packets[1].frame_id, Some(FrameId(2)));
    let third = first.byte_range.end + 4 + 11 + 5;
    for (i, (start, raw, pts_ms)) in [(25, &a, 22), (505, &b, 46), (third, &a, 70)]
        .into_iter()
        .enumerate()
    {
        let frame = &session.frames[i];
        let packet = &session.packets[usize::from(i == 2)];
        assert_eq!(frame.track_id, track.id);
        assert!(!frame.is_corrupted);
        assert_eq!(frame.kind, FrameKind::Audio);
        assert_eq!(frame.packet_ids, [packet.id]);
        assert_eq!(frame.byte_range, packet.byte_range);
        assert_eq!(frame.payload_range, start..start + raw.len());
        assert_eq!(session.sample_bytes(frame, 4096).unwrap().as_ref(), raw);
        assert_eq!(
            (frame.dts_ms, frame.pts_ms, frame.duration_ms),
            (pts_ms, pts_ms, Some(24))
        );
        assert_eq!(session.audio_duration_us(frame.id), Some(24_000));
        assert_eq!(session.audio_configuration(frame.id), Some(frame.id));
        let unit = session.sub_unit(frame.sub_units[0]).unwrap();
        assert_eq!(unit.byte_range, frame.payload_range);
        assert_eq!(
            (unit.kind, unit.inspect_target),
            (crate::units::MP3_FRAME, crate::targets::MP3_FRAME)
        );
    }
}

#[test]
fn ac3_signaling_modex_and_both_syncframes_keep_distinct_owners() {
    let prefix = b"\x97\x02\x07\xa1\x20\x01ac-3";
    let tags = [
        tag(22, &[b"\x90ac-3"]),
        tag(22, &[b"\x94ac-3\x01\x06\0\0\x06\x0f"]),
        tag(22, &[prefix, SURROUND, SURROUND]),
        tag(87, &[b"\x92ac-3"]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    let track = &session.tracks[0];
    assert_eq!(track.codec, crate::codecs::AC3);
    assert_eq!((track.sample_rate, track.channels), (Some(48_000), Some(6)));
    assert!(track.decoder_config.is_none());
    assert_eq!(
        (
            session.frames.len(),
            session.packets.len(),
            session.sub_units.len()
        ),
        (5, 4, 2)
    );
    for i in [0, 1, 4] {
        let marker = &session.frames[i];
        assert_eq!(marker.kind, FrameKind::Signaling);
        assert!(!marker.is_corrupted);
        assert!(marker.sub_units.is_empty());
        assert_eq!(session.audio_configuration(marker.id), None);
    }
    let packet = &session.packets[2];
    assert_eq!(packet.arrival_us, 22_500);
    assert_eq!(
        packet.all_frame_ids().collect::<Vec<_>>(),
        [FrameId(2), FrameId(3)]
    );
    for i in 0..2 {
        let frame = &session.frames[2 + i];
        let start = packet.byte_range.start + 11 + prefix.len() + SURROUND.len() * i;
        assert_eq!(frame.payload_range, start..start + SURROUND.len());
        assert_eq!(frame.packet_ids, [packet.id]);
        assert_eq!(session.sample_bytes(frame, 4096).unwrap(), SURROUND);
        assert_eq!(session.audio_duration_us(frame.id), Some(32_000));
        assert_eq!(
            session.frame_time(frame.id).unwrap().micros(),
            22_500 + 32_000 * i as i64
        );
        let unit = session.sub_unit(frame.sub_units[0]).unwrap();
        assert_eq!(unit.frame_id, frame.id);
        assert_eq!(unit.byte_range, frame.payload_range);
        assert_eq!(
            (unit.kind, unit.inspect_target),
            (crate::units::AC3_FRAME, crate::targets::AC3_FRAME)
        );
    }
}

#[test]
fn rollback_uses_both_the_modifier_and_the_verified_sample_prefix() {
    use crate::{DiagnosticEvidence, EntityAnchor, EvidenceFields, EvidenceRole, FieldResolution};

    let frame = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let source = file(&[
        tag(100, &[b"\x97\x02\x0a\xae\x60\x01.mp3", &frame, &frame]),
        tag(100, &[b"\x97\x02\x01\x86\xa0\x01.mp3", &frame]),
    ]);
    let session = Inputs::from_bytes("audio.flv", source, None).unwrap();
    let issue = session
        .diagnostics
        .iter()
        .find(|d| matches!(d.evidence, Some(DiagnosticEvidence::DecodeOrder { .. })))
        .unwrap();
    assert_eq!(
        issue.evidence,
        Some(DiagnosticEvidence::DecodeOrder {
            previous: FrameId(1),
            previous_us: 124_700,
            current_us: 100_100,
        })
    );
    let evidence = EvidenceFields::new(&session, EntityAnchor::Issue(issue.id)).finish();
    assert_eq!(evidence.unresolved_fields(), 0);
    let [previous, current] = &evidence.clock_adjustments[..] else {
        panic!("both tags carry a modifier")
    };
    assert_eq!(previous.record, FrameId(1));
    assert_eq!(previous.base_ms, 100);
    assert_eq!(previous.modifier_ns.unwrap().value, 700_000);
    assert_eq!(
        previous.sample_offset,
        Some(SampleOffset {
            media: 34..514,
            elapsed_samples: 1152,
            sample_rate_hz: 48_000,
            offset_ns: 24_000_000,
        })
    );
    assert_eq!(current.record, FrameId(2));
    assert_eq!(current.modifier_ns.unwrap().value, 100_000);
    assert!(current.sample_offset.is_none());
    let fields = evidence
        .fields
        .iter()
        .filter(|item| item.field == ExAudioTagHeader::F.timestamp_nano.descriptor().key)
        .collect::<Vec<_>>();
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].role, EvidenceRole::PreviousClock);
    assert!(
        matches!(&fields[0].resolution, FieldResolution::Observed(o) if o.media_bits == [26 * 8, 29 * 8] && o.value == Some(700_000))
    );
    assert_eq!(fields[1].role, EvidenceRole::CurrentClock);
    assert!(
        matches!(&fields[1].resolution, FieldResolution::Observed(o) if o.value == Some(100_000))
    );
}

#[test]
fn repeated_modifiers_do_not_claim_a_unique_source_even_with_identical_values() {
    use crate::{DiagnosticEvidence, EntityAnchor, EvidenceFields, EvidenceRole, FieldResolution};

    let frame = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let session = Inputs::from_bytes(
        "audio.flv",
        file(&[
            tag(21, &[b"\x97\x02\0\0\x01\x07\x02\0\0\x01\x01.mp3", &frame]),
            tag(20, &[b"\x97\x02\0\0\0\x01.mp3", &frame]),
        ]),
        None,
    )
    .unwrap();
    let issue = session
        .diagnostics
        .iter()
        .find(|d| matches!(d.evidence, Some(DiagnosticEvidence::DecodeOrder { .. })))
        .unwrap();
    let evidence = EvidenceFields::new(&session, EntityAnchor::Issue(issue.id)).finish();
    assert_eq!(evidence.unresolved_fields(), 1);
    assert_eq!(evidence.clock_adjustments[1].modifier_ns.unwrap().value, 0);
    assert!(
        evidence
            .fields
            .iter()
            .any(|f| f.role == EvidenceRole::PreviousClock
                && f.field == ExAudioTagHeader::F.timestamp_nano.descriptor().key
                && matches!(f.resolution, FieldResolution::Ambiguous))
    );
}

#[test]
fn fractional_mp3_time_is_derived_from_cumulative_samples() {
    let mpeg = mp3([0xff, 0xfb, 0x90, 0x04], 417);
    let tags = [
        tag(5, &[b"\x2f", &mpeg.repeat(256)]),
        tag(6692, &[b"\x2f", &mpeg]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    assert_eq!(session.packets[0].extra_frame_ids.len(), 255);
    assert_eq!(session.frames.len(), 257);
    let reader = session.queries().container().unwrap();
    for i in [0, 256] {
        assert_eq!(session.frame_time(FrameId(i)).unwrap().denominator, 1000);
        assert!(reader.clock_adjustment(FrameId(i)).is_none());
    }
    for i in [1, 2, 4, 117, 255] {
        let time = session.frame_time(FrameId(i)).unwrap();
        assert_eq!(time.denominator, 1_000_000_000);
        assert_eq!(
            time.ticks,
            5_000_000 + u64::from(i) * 1152 * 1_000_000_000 / 44_100
        );
        let adjustment = reader.clock_adjustment(FrameId(i)).unwrap();
        assert!(adjustment.modifier_ns.is_none());
        let offset = adjustment.sample_offset.as_ref().unwrap();
        assert_eq!(offset.elapsed_samples, u64::from(i) * 1152);
        assert_eq!(offset.sample_rate_hz, 44_100);
        assert_eq!(offset.offset_ns, time.ticks - 5_000_000);
        assert_eq!(offset.media, 25..25 + 417 * i as usize);
    }
}

#[test]
fn clock_offsets_restart_at_each_tag_with_its_verified_rate() {
    let high = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let low = mp3([0xff, 0xf3, 0x84, 0xc0], 192);
    let tags = [
        tag(0, &[b"\x2f", &high, &high]),
        tag(48, &[b"\x91.mp3", &low, &low]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    let reader = session.queries().container().unwrap();
    for (id, samples, rate) in [(1, 1152, 48_000), (3, 576, 24_000)] {
        let first = &session.frames[id - 1];
        assert!(reader.clock_adjustment(first.id).is_none());
        let current = reader.clock_adjustment(session.frames[id].id).unwrap();
        let offset = current.sample_offset.as_ref().unwrap();
        assert_eq!(offset.media, first.payload_range);
        assert_eq!(offset.elapsed_samples, samples);
        assert_eq!(offset.sample_rate_hz, rate);
        assert_eq!(offset.offset_ns, 24_000_000);
    }
}

#[test]
fn aggregate_failures_leave_no_partial_units_or_unverified_format() {
    let a = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let low = mp3([0xff, 0xf3, 0x84, 0xc0], 192);
    let protected = mp3([0xff, 0xfa, 0xa4, 0x44], 480);
    let eight = mp3([0xff, 0xe3, 0x48, 0xc0], 288);
    let mut draft = IngestDraft::default();
    let mut indexer = FlvTagIndexer::default();
    let mut start = 13;
    for bad in [
        tag(0, &[b"\x2f", &a, &a[..16]]),
        tag(24, &[b"\x2f", &a, &protected]),
        tag(48, &[b"\x2f", &a, &low]),
        tag(72, &[b"\xef", &a]),
        tag(96, &[b"\x91.mp3", &a.repeat(257)]),
        tag(120, &[b"\x91.mp3"]),
        tag(144, &[b"\x90.mp3", &a]),
    ] {
        indexer.push_tag(&mut draft, &bad, start).unwrap();
        let track = &draft.tracks[0];
        assert_eq!((track.sample_rate, track.channels), (None, None));
        assert_eq!(draft.packets.len(), draft.frames.len());
        let rejected = draft.frames.last().unwrap();
        assert!(rejected.is_corrupted, "{}", rejected.summary);
        assert_eq!(rejected.duration_ms, None);
        assert_eq!(rejected.byte_range, start..start + bad.len());
        assert!(draft.sub_units.is_empty());
        assert!(draft.packets.last().unwrap().extra_frame_ids.is_empty());
        start += bad.len() + 4;
    }
    let valid = tag(168, &[b"\xe6", &eight]);
    indexer.push_tag(&mut draft, &valid, start).unwrap();
    assert_eq!(draft.tracks.len(), 1);
    let track = &draft.tracks[0];
    assert_eq!((track.sample_rate, track.channels), (Some(8000), Some(1)));
    let accepted = draft.frames.last().unwrap();
    assert!(!accepted.is_corrupted);
    assert_eq!(accepted.duration_ms, Some(72));
    assert_eq!(accepted.sub_units.len(), 1);
}

#[test]
fn multichannel_declaration_and_crc_are_checked_before_exposing_ac3() {
    let mut damaged = SURROUND.to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    let tags = [
        tag(0, &[b"\x94ac-3\x01\x02\0\0\0\x03"]),
        tag(0, &[b"\x91ac-3", SURROUND]),
        tag(32, &[b"\x94ac-3\x01\x06\0\0\x06\x0f"]),
        tag(32, &[b"\x91ac-3", SURROUND, &damaged]),
        tag(96, &[b"\x91ac-3", SURROUND]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    assert_eq!((session.frames.len(), session.sub_units.len()), (5, 1));
    for index in [1, 3] {
        let frame = &session.frames[index];
        assert!(frame.is_corrupted);
        assert!(frame.sub_units.is_empty());
        assert_eq!(
            frame.payload_range,
            frame.byte_range.start + 16..frame.byte_range.end
        );
    }
    assert_eq!(session.frames[4].sub_units, [SubUnitId(0)]);
}

#[test]
fn opaque_wrappers_filters_and_eac3_do_not_create_decodable_units() {
    // Selective encryption, encrypted_au=1 and a complete 16-byte IV.
    let filter = b"\x01\x02\0\x02SE\0\0\x11\x80";
    let mut encrypted = tag(32, &[filter, &[0; 16], b"\x91ac-3", SURROUND]).to_vec();
    encrypted[0] |= 0x20;
    let tags = [
        tag(0, &[b"\x91ac-3", SURROUND]),
        encrypted.into(),
        tag(64, &[b"\x95\x01ac-3\x05", SURROUND]),
        tag(96, &[b"\x91ec-3", SURROUND]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    assert_eq!(session.sub_units.len(), 1);
    let filtered = &session.frames[1];
    assert_eq!(filtered.track_id, session.frames[0].track_id);
    let offset = filtered.byte_range.start + 11 + filter.len() + 16 + 5;
    assert_eq!(filtered.payload_range, offset..offset + SURROUND.len());
    assert_eq!(
        session
            .source
            .slice(filtered.payload_range.clone())
            .unwrap(),
        SURROUND
    );
    assert_ne!(session.frames[2].track_id, session.frames[0].track_id);
    for frame in session.frames.range(1..) {
        assert!(matches!(frame.codec, CodecKind::Unknown(_)));
        assert!(frame.sub_units.is_empty() && !frame.is_corrupted);
        assert!(session.audio_duration_us(frame.id).is_none());
    }
}

#[test]
fn inband_reconfiguration_separates_histories_without_relabeling_earlier_tracks() {
    let high = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let low = mp3([0xff, 0xf3, 0x84, 0xc0], 192);
    let tags = [
        tag(0, &[b"\xaf\0\x11\x88"]),
        tag(0, &[b"\x2f", &high]),
        tag(24, &[b"\x91.mp3", &low]),
        tag(48, &[b"\x91ac-3", SURROUND]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    assert_eq!(session.tracks.len(), 4);
    for (i, (codec, rate, channels)) in [
        (crate::codecs::AAC, 48_000, 1),
        (crate::codecs::MP3, 48_000, 2),
        (crate::codecs::MP3, 24_000, 1),
        (crate::codecs::AC3, 48_000, 6),
    ]
    .into_iter()
    .enumerate()
    {
        let track = &session.tracks[i];
        assert_eq!(track.codec, codec);
        assert_eq!(
            (track.sample_rate, track.channels),
            (Some(rate), Some(channels))
        );
        assert_eq!(session.frames[i].track_id, track.id);
    }
}

#[test]
fn truncated_or_invalid_audio_headers_do_not_guess_aac() {
    let complete = tag(0, &[b"\x2f\xff\xfb\x90"]);
    let mut truncated = file(&[complete]).to_vec();
    truncated.truncate(truncated.len() - 6);
    let invalid = file(&[tag(0, &[b"\x91BAD!"])]);
    for data in [Bytes::from(truncated), invalid] {
        let draft = ingest_flv(&ByteSource::from_bytes("audio.flv", data)).unwrap();
        assert!(matches!(draft.tracks[0].codec, CodecKind::Unknown(_)));
        assert_eq!(draft.frames.len(), 1);
        assert!(draft.frames[0].is_corrupted && draft.sub_units.is_empty());
    }
}

#[test]
fn whole_tag_inspection_maps_each_syncword_to_its_own_physical_au() {
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    let a = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let b = mp3([0xff, 0xfb, 0x96, 0x04], 385);
    let tags = [
        tag(0, &[b"\x2f", &a, &b]),
        tag(48, &[b"\x97\x02\x07\xa1\x20\x01ac-3", SURROUND, SURROUND]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    for (packet, starts, sync, bits) in [
        (&session.packets[0], [12, 492], 0x7ff, 11),
        (&session.packets[1], [21, 405], 0x0b77, 16),
    ] {
        let lineage = session.resolve_lineage(crate::EntityAnchor::Packet(packet.id));
        let node = lineage
            .slots
            .iter()
            .filter_map(|s| s.active_node())
            .find(|n| n.target == crate::targets::FLV_TAG)
            .unwrap();
        let view = crate::inspect_lineage_node(&session, node).unwrap();
        assert_eq!(view.error_message, None);
        assert_eq!(view.raw_bytes, tags[packet.index]);
        for (id, offset) in packet.all_frame_ids().zip(starts) {
            let frame = session.frame(id).unwrap();
            let unit = session.sub_unit(frame.sub_units[0]).unwrap();
            assert_eq!(unit.byte_range.start, packet.byte_range.start + offset);
            let pos = BitPos::from_total_bits(0, offset * 8);
            let BitHit::Node(id) = view.tree.node_at_bit(pos) else {
                panic!("No physical owner for the syncword at tag byte {offset}")
            };
            let field = view.tree.get(id).unwrap();
            assert_eq!(field.name(), "syncword");
            assert_eq!(field.value, SyntaxValue::UInt(sync));
            assert_eq!(field.span.start, pos);
            assert_eq!(field.span.wire_bits(), bits);
            assert_eq!(field.span.byte_range(), offset..offset + 2);
        }
    }
}

#[test]
fn enhanced_sequence_start_owns_the_following_format_after_a_codec_switch() {
    let old = mp3([0xff, 0xfb, 0xa4, 0x44], 480);
    let tags = [
        tag(0, &[b"\x2f", &old]),
        tag(24, &[b"\x90ac-3"]),
        tag(24, &[b"\x94ac-3\x01\x06\0\0\x06\x0f"]),
        tag(24, &[b"\x91ac-3", SURROUND]),
    ];
    let session = Inputs::from_bytes("audio.flv", file(&tags), None).unwrap();
    assert_eq!(session.tracks.len(), 2);
    assert_eq!(session.tracks[1].channels, Some(6));
    assert!(
        session
            .frames
            .range(1..)
            .all(|frame| frame.track_id == session.tracks[1].id)
    );
}

#[test]
fn enhanced_flac_keeps_the_tag_without_borrowing_mp4_streaminfo() {
    // Independently encoded mono FLAC block, 192 samples at 48 kHz.
    // This tag carries a FourCC but no declaration for decoding it.
    let block = &[
        0xff, 0xf8, 0x1a, 0x08, 0x00, 0x07, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x0f, 0xff, 0xff,
        0xff, 0xfe, 0x44, 0xff, 0xff, 0xff, 0xff, 0xe4, 0x4f, 0xff, 0xff, 0xff, 0xfe, 0x44, 0xff,
        0xff, 0xff, 0xff, 0xe4, 0x4f, 0xff, 0xff, 0xff, 0xfe, 0x44, 0xf8, 0xf2, 0xd7,
    ];
    let s = Inputs::from_bytes("audio.flv", file(&[tag(0, &[b"\x91fLaC", block])]), None).unwrap();
    let packet = &s.packets[0];
    let frame = s.frame(packet.frame_id.unwrap()).unwrap();
    assert_eq!(frame.codec, crate::codecs::FLAC);
    assert!(!frame.is_corrupted);
    assert!(frame.sub_units.is_empty());
    let stack = s.resolve_lineage(crate::EntityAnchor::Packet(packet.id));
    let node = stack
        .slots
        .iter()
        .filter_map(|s| s.active_node())
        .find(|n| n.target == crate::targets::FLV_TAG)
        .unwrap();
    let view = crate::inspect_lineage_node(&s, node).unwrap();
    assert!(view.error_message.is_none(), "{:?}", view.error_message);
    assert!(view.tree.find_by_path("four_cc").is_some());
    let payload = view.tree.find_by_path("payload").unwrap();
    assert_eq!(&view.raw_bytes[payload.span.byte_range()], block);
    assert!(!view.tree.nodes.iter().any(|n| n.parent == Some(payload.id)));
}
