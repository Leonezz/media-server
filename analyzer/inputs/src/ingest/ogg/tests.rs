use super::*;
use crate::{EntityAnchor, FrameKind, Inputs, TrackKind, codecs, formats, inspect_lineage_node};
use tokio_util::bytes::Bytes;

const HEAD: &[u8] = b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0";
const TAGS: &[u8] = b"OpusTags\x01\0\0\0v\0\0\0\0";
const OPUS: &[u8] = b"\xf8\xff\xfe";

fn page(serial: u32, seq: u32, flags: u8, position: u64, laces: &[u8], payload: &[u8]) -> Vec<u8> {
    assert_eq!(
        laces.iter().map(|n| usize::from(*n)).sum::<usize>(),
        payload.len()
    );
    let mut bytes = b"OggS\0".to_vec();
    bytes.push(flags);
    bytes.extend(position.to_le_bytes());
    bytes.extend(serial.to_le_bytes());
    bytes.extend(seq.to_le_bytes());
    bytes.extend([0, 0, 0, 0, laces.len() as u8]);
    bytes.extend(laces);
    bytes.extend(payload);
    let mut crc = 0u32;
    for &v in &bytes {
        crc ^= u32::from(v) << 24;
        for _ in 0..8 {
            let top = crc >> 31;
            crc = (crc << 1) ^ (top * 0x04c11db7);
        }
    }
    bytes[22..26].copy_from_slice(&crc.to_le_bytes());
    bytes
}

fn single(serial: u32, seq: u32, flags: u8, gp: u64, data: &[u8]) -> Vec<u8> {
    page(serial, seq, flags, gp, &[data.len() as u8], data)
}
fn init(serial: u32) -> Vec<u8> {
    [single(serial, 0, 2, 0, HEAD), single(serial, 1, 0, 0, TAGS)].concat()
}

fn open(bytes: Vec<u8>) -> AnalyzerResult<AnalysisSession> {
    Inputs::from_bytes("capture", bytes.into(), None)
}

#[test]
fn empty_or_truncated_first_page_reports_a_recording_header_error() {
    for raw in [b"".as_slice(), b"OggS", &single(12, 0, 2, 0, HEAD)[..27]] {
        let recording = Inputs::from_source(
            ByteSource::from_bytes("empty.ogg", Bytes::copy_from_slice(raw)),
            formats::OGG,
        );
        assert!(matches!(recording, Err(AnalyzerError::RecordingHeader(_))));
    }
}

#[test]
fn zero_length_lace_finishes_the_previous_packet_at_sequence_rollover() {
    let mut packet = b"\x01vorbis".to_vec();
    packet.resize(255, 9);
    let first = page(7, u32::MAX, 2, u64::MAX, &[255], &packet);
    let offset = first.len() + 29;
    let last = page(7, 0, 5, 1, &[0, 1], b"x");
    let s = open([first, last].concat()).unwrap();
    assert_eq!(s.frames.len(), 2);
    assert_eq!(s.frames[0].packet_ids, [PacketId(0), PacketId(1)]);
    assert_eq!(s.sample_ranges(&s.frames[0]), [28..283, offset..offset]);
    assert_eq!(s.sample_bytes(&s.frames[0], 255).unwrap().as_ref(), packet);
    assert!(s.sample_bytes(&s.frames[0], 254).is_err());
    assert_eq!(s.sample_bytes(&s.frames[1], 1).unwrap().as_ref(), b"x");
    assert_eq!(s.frames[1].packet_ids, [PacketId(1)]);
}

#[test]
fn unassigned_opus_mapping_keeps_packet_clock_and_does_not_disable_other_streams() {
    let mut head = HEAD[..18].to_vec();
    head.extend([128, 1, 1, 0, 1]);
    let data = [
        single(8, 0, 2, 0, &head),
        single(9, 0, 2, 0, HEAD),
        single(8, 1, 0, 0, TAGS),
        single(9, 1, 0, 0, TAGS),
        single(8, 2, 4, 960, OPUS),
        single(9, 2, 4, 960, OPUS),
    ]
    .concat();
    let s = open(data).unwrap();
    for t in &s.tracks {
        let cap = s.track_capabilities(t.id).unwrap();
        assert!(cap.syntax_inspectable && cap.indexed);
        assert_eq!(cap.preview_compatible, t.source_track_id == Some(9));
        assert_eq!(cap.reason.is_some(), t.source_track_id == Some(8));
        let f = s.track_frames(t.id)[2];
        assert_eq!(s.audio_duration_us(f), Some(20_000));
        assert!(!s.frame(f).unwrap().is_corrupted);
        assert_eq!(s.frame_time(f).unwrap().elapsed_ticks, -312);
    }
}

#[test]
fn packets_own_their_page_extents_and_samples_own_their_audible_intervals() {
    let mut data = init(7);
    let first = data.len();
    data.extend(page(7, 2, 4, 1600, &[3, 3], &OPUS.repeat(2)));
    let s = open(data).unwrap();
    assert_eq!(s.format, formats::OGG);
    assert_eq!(s.frames.len(), 4);
    let track = &s.tracks[0];
    assert_eq!(
        (&track.codec, track.channels, track.sample_rate),
        (&codecs::OPUS, Some(2), Some(48_000))
    );
    let status = s.ogg_stream(track.id).unwrap();
    assert!(status.capabilities.preview_compatible);
    assert_eq!(status.serial, 7);
    assert_eq!(status.end, Some(PacketId(2)));
    let page = &s.packets[2];
    assert_eq!(
        page.all_frame_ids().collect::<Vec<_>>(),
        [FrameId(2), FrameId(3)]
    );
    assert_eq!(s.frames[0].kind, FrameKind::Config);
    assert_eq!(s.frames[1].kind, FrameKind::Script);
    assert_eq!(s.frames[2].payload_range, first + 29..first + 32);
    for (id, pts, keep) in [(FrameId(2), -312, 312..960), (FrameId(3), 648, 0..640)] {
        let f = s.frame(id).unwrap();
        assert_eq!(s.sample_binding(f).configuration, Some(FrameId(0)));
        assert_eq!(s.frame_time(id).unwrap().elapsed_ticks, pts);
        assert_eq!(
            s.queries().container().unwrap().audible_samples(id, 48_000),
            Some(keep)
        );
        assert_eq!(s.sample_bytes(f, 3).unwrap().as_ref(), OPUS);
        assert_eq!(s.decode_time_us(id), None);
        assert_eq!(s.audio_duration_us(id), Some(20_000));
    }
    let l = s.resolve_lineage(EntityAnchor::Packet(page.id));
    let view = inspect_lineage_node(&s, l.active_node().unwrap()).unwrap();
    assert_eq!(
        view.raw_bytes.as_ref(),
        s.source.slice(page.byte_range.clone()).unwrap()
    );
    assert_eq!(
        view.tree
            .find_by_path("packet_fragment[1]")
            .unwrap()
            .span
            .byte_range(),
        32..35
    );
}

#[test]
fn split_comment_and_packet_skip_other_streams_and_all_page_headers() {
    let mut tags = TAGS.to_vec();
    tags.resize(280, 0x81);
    let mut data = single(1, 0, 2, 0, HEAD);
    data.extend(single(2, 0, 2, 0, b"\x01vorbis"));
    data.extend(page(1, 1, 0, u64::MAX, &[255], &tags[..255]));
    data.extend(single(2, 1, 0, 35, b"opaque"));
    data.extend(single(1, 2, 1, 0, &tags[255..]));
    let start = data.len() + 28;
    let mut bytes = OPUS.to_vec();
    bytes.resize(258, 0);
    data.extend(page(1, 3, 0, u64::MAX, &[255], &bytes[..255]));
    data.extend(single(2, 2, 4, 90, b"last"));
    let end = data.len() + 28;
    data.extend(single(1, 4, 5, 960, &bytes[255..]));
    let s = open(data).unwrap();
    assert_eq!(s.tracks.len(), 2);
    let unknown = &s.tracks[1];
    assert_eq!(unknown.kind, TrackKind::Audio);
    assert_eq!(s.ogg_stream(unknown.id).unwrap().codec, "Vorbis");
    assert!(!s.track_capabilities(unknown.id).unwrap().preview_compatible);
    let frames = s.track_frames(s.tracks[0].id);
    for (id, raw) in [(frames[1], tags), (frames[2], bytes)] {
        let f = s.frame(id).unwrap();
        assert!(s.sample_bytes(f, raw.len() - 1).is_err());
        assert_eq!(s.sample_bytes(f, raw.len()).unwrap(), raw);
        assert_eq!(s.frame_byte_len(id), raw.len());
        assert_eq!(s.packets_of(id).len(), 2);
        let unit = s.sub_units_of(id)[0];
        let lineage = s.resolve_lineage(EntityAnchor::SubUnit(unit.id));
        let view = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
        assert_eq!(view.raw_bytes, Bytes::from(raw));
        let ByteBacking::Reassembled { source_ranges, .. } = view.backing else {
            panic!()
        };
        assert_eq!(source_ranges, s.sample_ranges(f));
        assert_eq!(source_ranges, s.unit_ranges(unit));
        if id == frames[2] {
            assert_eq!(source_ranges, [start..start + 255, end..end + 3]);
        } else {
            assert!(
                view.tree
                    .find_by_path("extension.first_byte.preserve_suffix")
                    .is_some()
            );
        }
    }
}

#[test]
fn chained_links_reset_skip_clock_and_configuration_even_when_serials_repeat() {
    let mut data = init(42);
    data.extend(single(42, 2, 4, 8_960, OPUS));
    data.extend(init(42));
    data.extend(single(42, 2, 4, 940, OPUS));
    let s = open(data).unwrap();
    for (n, first) in [(0, 7688), (1, -312)] {
        let track = s.tracks[n].id;
        let link = s.ogg_stream(track).unwrap();
        assert_eq!(link.link, n as u32);
        let frames = s.track_frames(track);
        let id = frames[2];
        assert_eq!(s.frame_time(id).unwrap().elapsed_ticks, first);
        assert_eq!(
            s.sample_binding(s.frame(id).unwrap()).configuration,
            Some(frames[0])
        );
        let span = s
            .queries()
            .container()
            .unwrap()
            .audible_samples(id, 48_000)
            .unwrap();
        assert_eq!(span.start, 312);
        assert_eq!(span.end, if n == 0 { 960 } else { 940 });
    }
}

#[test]
fn a_sequence_gap_keeps_the_logical_stream_and_the_physical_page() {
    let first = init(42);
    let offset = first.len();
    let e = open([first, single(42, 3, 4, 960, OPUS)].concat())
        .err()
        .unwrap();
    assert!(matches!(
        yams_diagnostics::find_source(&e),
        Some(Fault::Sequence {
            expected: 2,
            actual: 3
        })
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&e);
    assert_eq!(report.code(), "ogg.sequence");
    let frame = &report.frames()[0];
    assert!(
        frame
            .fields()
            .iter()
            .any(|f| f.key == "offset" && f.value == offset.into())
    );
    assert!(
        frame
            .fields()
            .iter()
            .any(|f| f.key == "serial" && f.value == 42u32.into())
    );
    assert!(frame.location().file().ends_with("stream.rs"));
}

#[test]
fn checksum_sequence_continuation_and_granule_errors_never_publish_damaged_packets() {
    let mut bad = single(42, 2, 4, 960, OPUS);
    bad[28] ^= 1;
    for last in [
        bad,
        single(42, 3, 4, 960, OPUS),
        single(42, 2, 5, 960, OPUS),
        single(42, 2, 0, 959, OPUS),
        single(42, 2, 4, 311, OPUS),
        single(42, 2, 4, u64::MAX, OPUS),
        single(42, 2, 4, 960, b""),
        page(42, 2, 0, u64::MAX, &[255], &[0; 255]),
        single(42, 2, 2, 0, HEAD),
        single(24, 2, 4, 960, OPUS),
    ] {
        assert!(open([init(42), last].concat()).is_err());
    }
    let s = open([init(42), single(42, 2, 0, 960, OPUS)].concat()).unwrap();
    assert_eq!(s.ogg_stream(s.tracks[0].id).unwrap().end, None);
    assert_eq!(s.frames.len(), 3);
}

#[test]
fn multipage_ogg_opus_reports_positive_presentation_duration() {
    let mut data = init(77);
    data.extend(single(77, 2, 0, 960, OPUS));
    data.extend(single(77, 3, 0, 1920, OPUS));
    data.extend(single(77, 4, 4, 2880, OPUS));
    let s = open(data).unwrap();
    assert!(
        s.summary.duration_ms > 0,
        "expected Ogg Opus duration_ms > 0, got {}",
        s.summary.duration_ms
    );
}
