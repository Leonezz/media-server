//! VVenC 1.14.0 hierarchical B pictures, with explicitly known AU boundaries
//! and Table 7 AUDs. The source has one spatial layer and no AUDs of its own.
use analyzer_inputs::{
    AnalysisSession, EntityAnchor, FrameKind, codecs,
    ingest::{
        elementary::{FrameSyntax, assemblies},
        mpegts::{vvc_config_source, vvc_source},
    },
    inspect_lineage_node, targets,
};
use mpegts_adapter::{DEFAULT_PMT_PID, DEFAULT_VIDEO_PID};
use mpegts_formats::{
    M2TS_PACKET_LEN, PatProgram, PatSection, PesHeader, Pid, PmtSection, PmtStream, TS_PACKET_LEN,
    Timestamp33, TsPacket, TsPacketStride, packetize_bytes, stream_id, stream_type,
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireDecode, WireEncode};

use super::vvc_fixture::BASE;

pub const SUBSET: u16 = 0x0120;
const VVENC: &[u8] = include_bytes!("../../../../codec/vvc/tests/vvenc-b.vvc");
const OFFSETS: [usize; 13] = [
    0,
    613,
    775,
    907,
    1047,
    1138,
    1254,
    1357,
    1421,
    1583,
    1683,
    1799,
    VVENC.len(),
];
const TID: [u8; 12] = [0, 3, 4, 5, 5, 4, 5, 5, 3, 4, 5, 5];
const POC: [u64; 12] = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];

pub(super) fn picture(i: usize) -> Vec<u8> {
    // Independent wire vectors for IRAP/I at TID 0 and B at TIDs 3, 4, 5.
    let aud = match TID[i] {
        0 => [0, 0, 0, 1, 0, 0xa1, 0x88],
        3 => [0, 0, 0, 1, 0, 0xa4, 0x28],
        4 => [0, 0, 0, 1, 0, 0xa5, 0x28],
        5 => [0, 0, 0, 1, 0, 0xa6, 0x28],
        _ => unreachable!(),
    };
    [&aud[..], &VVENC[OFFSETS[i]..OFFSETS[i + 1]]].concat()
}

fn pts(i: usize) -> u64 {
    BASE + 24_123 + 3_003 * POC[i]
}

fn dts(i: usize) -> u64 {
    BASE + 3_000 * i as u64
}

fn timed_pes(i: usize, preroll: u64) -> Vec<u8> {
    video_pes(&picture(i), pts(i) - preroll, dts(i) - preroll)
}

pub(super) fn video_pes(body: &[u8], pts: u64, dts: u64) -> Vec<u8> {
    let header = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        body.len(),
        Some(Timestamp33::new_masked(pts)),
        Some(Timestamp33::new_masked(dts)),
        false,
    )
    .unwrap();
    [&header.encode_to_bytes().unwrap()[..], body].concat()
}

/// Deliberately put the subset first in the PMT. Interleave an earlier base
/// picture inside the first subset PES and cross a file boundary mid-slice.
pub fn transport() -> (Vec<u8>, usize) {
    make_transport(false)
}

pub fn after_subset_loss() -> Vec<u8> {
    make_transport(true).0
}

fn make_transport(loss: bool) -> (Vec<u8>, usize) {
    let pmt_pid = Pid::new(DEFAULT_PMT_PID).unwrap();
    let base = Pid::new(DEFAULT_VIDEO_PID).unwrap();
    let subset = Pid::new(SUBSET).unwrap();
    let pat = PatSection::new(
        1,
        0,
        vec![PatProgram {
            program_number: 1,
            pid: pmt_pid,
        }],
    )
    .unwrap();
    let stream = |stream_type, elementary_pid| PmtStream {
        stream_type,
        elementary_pid,
        descriptors: vec![],
    };
    let pmt = PmtSection::new(
        1,
        0,
        base,
        vec![],
        vec![
            stream(stream_type::VVC_TEMPORAL_SUBSET, subset),
            stream(stream_type::VVC, base),
        ],
    )
    .unwrap();
    let mut raw = vec![];
    let append = |out: &mut Vec<u8>, pid, cc: &mut u8, pusi, data: &[u8]| {
        for packet in packetize_bytes(pid, cc, pusi, None, data).unwrap() {
            out.extend_from_slice(&packet);
        }
    };
    for (pid, bytes) in [
        (Pid::PAT, pat.encode_to_bytes().unwrap()),
        (pmt_pid, pmt.encode_to_bytes().unwrap()),
    ] {
        append(&mut raw, pid, &mut 0, true, &[&[0][..], &bytes].concat());
    }
    let (mut low, mut high) = (0, 0);
    if loss {
        // Commit one IDR. Only the subset loses a packet. Both PIDs have
        // pending pictures, which must be retired before the next IDR.
        let previous = |i| timed_pes(i, 45_000);
        append(&mut raw, base, &mut low, true, &previous(0));
        append(&mut raw, subset, &mut high, true, &previous(2));
        append(&mut raw, base, &mut low, true, &previous(1));
        high += 1;
        append(&mut raw, subset, &mut high, true, &previous(3));
    }
    let pes = |i| timed_pes(i, 0);
    append(&mut raw, base, &mut low, true, &pes(0));
    let split = pes(2);
    append(&mut raw, subset, &mut high, true, &split[..12]);
    append(&mut raw, subset, &mut high, false, &split[12..61]);
    let boundary = raw.len();
    append(&mut raw, base, &mut low, true, &pes(1));
    append(&mut raw, subset, &mut high, false, &split[61..]);
    for i in [3, 4, 5, 8, 6, 7, 9, 10, 11] {
        if TID[i] > 3 {
            append(&mut raw, subset, &mut high, true, &pes(i));
        } else {
            append(&mut raw, base, &mut low, true, &pes(i));
        }
    }
    (raw, boundary)
}

pub fn check(session: &AnalysisSession, sequence: Option<u64>) {
    assert_eq!(session.tracks.len(), 1);
    let track = &session.tracks[0];
    assert_eq!(track.codec, codecs::VVC);
    assert_eq!(track.source_track_id, Some(DEFAULT_VIDEO_PID.into()));
    let config = &session.frames[0];
    assert_eq!(config.kind, FrameKind::Config);
    let announcement = vvc_config_source(session, config.id).unwrap();
    assert_eq!(announcement.pid, DEFAULT_VIDEO_PID);
    assert_eq!(announcement.physical_pid, DEFAULT_VIDEO_PID);
    assert_eq!(announcement.config_generation, 1);
    assert_eq!(announcement.discontinuity_sequence, sequence);
    assert!(vvc_source(session, config.id).is_none());
    assert!(config.payload_range.is_empty());
    let pictures = assemblies(session).unwrap().frames();
    assert_eq!(pictures.len(), TID.len());
    assert_eq!(session.frames.len(), TID.len() + 1);
    let key = pictures[0].record;
    for (i, assembly) in pictures.iter().enumerate() {
        let frame = session.frame(assembly.record).unwrap();
        assert_eq!(frame.track_id, track.id);
        assert_eq!(session.sample_binding(frame).configuration, Some(config.id));
        assert_eq!(
            session.sample_binding(frame).discontinuity,
            Some(sequence.unwrap_or(0))
        );
        let au = vvc_source(session, frame.id).unwrap();
        let pid = if TID[i] > 3 {
            SUBSET
        } else {
            DEFAULT_VIDEO_PID
        };
        assert_eq!(au.pid, DEFAULT_VIDEO_PID);
        assert_eq!(au.physical_pid, pid);
        assert_eq!(au.config_generation, announcement.config_generation);
        assert_eq!(au.discontinuity_sequence, sequence);
        assert!(!frame.packet_ids.is_empty());
        for &id in &frame.packet_ids {
            let packet = session.packet(id).unwrap();
            assert!(packet.all_frame_ids().any(|f| f == frame.id));
            let mut start = packet.byte_range.start;
            if packet.byte_range.len() == M2TS_PACKET_LEN {
                start += TsPacketStride::M2ts192.ts_offset();
            }
            let wire = &session.source.as_slice()[start..start + TS_PACKET_LEN];
            assert_eq!(TsPacket::decode_exact(wire).unwrap().pid.get(), pid);
        }
        assert_eq!(au.pes.len(), 1);
        assert_eq!((au.pes[0].pts, au.pes[0].dts), (Some(pts(i)), Some(dts(i))));
        assert_eq!(session.frame_time(frame.id).unwrap().ticks, pts(i));
        assert_eq!(au.pts_ticks_rel, pts(i) - BASE);
        assert_eq!(au.dts_ticks_rel, dts(i) - BASE);
        let bytes = picture(i);
        assert_eq!(
            session.sample_bytes(frame, bytes.len()).unwrap().as_ref(),
            bytes
        );
        let FrameSyntax::Vvc {
            layer,
            parameters: Some(sets),
            ..
        } = &assembly.syntax
        else {
            panic!("missing VVC configuration on picture {i}");
        };
        assert_eq!((layer.spatial, layer.temporal), (0, TID[i]));
        assert_eq!(sets.len(), 2);
        assert!(
            sets.iter()
                .all(|&id| session.sub_unit(id).unwrap().frame_id == key)
        );
        assert!(frame.summary.contains(&format!("PID 0x{pid:04x}")));
        assert!(frame.summary.contains(&format!("TID {}", TID[i])));
        let stack = session.resolve_lineage(EntityAnchor::Frame(frame.id));
        let nal = inspect_lineage_node(session, stack.active_node().unwrap()).unwrap();
        assert_eq!(nal.target, targets::VVC_NALU);
        assert_eq!(
            nal.raw_bytes.as_ref(),
            &bytes[au.nals.last().unwrap().nal_range.clone()]
        );
        let tid = nal.tree.find_by_path("nuh_temporal_id_plus1").unwrap();
        assert_eq!(tid.value, SyntaxValue::UInt(u64::from(TID[i]) + 1));
        assert_eq!(tid.span.start, BitPos::new(1, 5));
        assert_eq!(tid.span.end, BitPos::from_byte(2));
        assert_eq!(nal.tree.node_at_bit(tid.span.start), BitHit::Node(tid.id));
        assert_eq!(
            nal.tree.find_by_path("ph_pic_order_cnt_lsb").unwrap().value,
            SyntaxValue::UInt(POC[i])
        );
        assert!(nal.tree.find_by_path("missing_context").is_none());
        if i == 2 {
            // The first subset picture references pictures from the base PID.
            let refs = session.picture_references(frame.id).unwrap();
            assert_eq!(refs.missing_slot_count(), 0);
            assert!(refs.slots().flatten().any(|&prior| {
                vvc_source(session, prior).unwrap().physical_pid == DEFAULT_VIDEO_PID
            }));
            assert_eq!(au.pes[0].header.ranges.len(), 2);
            assert_eq!(au.payload.len(), 2);
            assert_eq!(frame.packet_ids.len(), 3);
            let pes = inspect_lineage_node(session, stack.slots[1].active_node().unwrap()).unwrap();
            assert_eq!(pes.target, targets::MPEGTS_PES_HEADER);
            assert_eq!(
                pes.tree.find_by_path("pts").unwrap().span.byte_range(),
                9..14
            );
            assert_eq!(
                pes.tree.find_by_path("dts").unwrap().span.byte_range(),
                14..19
            );
        }
    }
    // POC 0 is the fourth decoded picture (TID 5). Its original PES owns
    // the display clock, even when a later picture triggers output.
    let first = session.presentation().displays().first().unwrap();
    assert_eq!(
        session.display_clock_record(first.id),
        Some(pictures[3].record)
    );
    assert_eq!(session.display_time(first.id).unwrap().ticks, pts(3));
}

pub fn check_recovery(session: &AnalysisSession, sequence: Option<u64>) {
    let start = sequence.unwrap_or(0);
    assert_eq!(session.tracks.len(), 1);
    let pictures = assemblies(session).unwrap().frames();
    assert_eq!(pictures.len(), TID.len() + 1);
    let old = session.frame(pictures[0].record).unwrap();
    let new_key = session.frame(pictures[1].record).unwrap();
    let old_binding = session.sample_binding(old);
    let new_binding = session.sample_binding(new_key);
    assert_eq!(
        (old_binding.discontinuity, new_binding.discontinuity),
        (Some(start), Some(start + 1))
    );
    let old_cfg = vvc_config_source(session, old_binding.configuration.unwrap()).unwrap();
    let new_cfg = vvc_config_source(session, new_binding.configuration.unwrap()).unwrap();
    assert!(new_cfg.config_generation > old_cfg.config_generation);
    assert!(new_cfg.after_discontinuity);
    assert_eq!(old_cfg.discontinuity_sequence, sequence);
    assert_eq!(new_cfg.discontinuity_sequence, sequence.map(|s| s + 1));
    for picture in pictures.iter().skip(1) {
        let frame = session.frame(picture.record).unwrap();
        let au = vvc_source(session, frame.id).unwrap();
        assert_eq!(
            session.sample_binding(frame).configuration,
            new_binding.configuration
        );
        assert_eq!(au.config_generation, new_cfg.config_generation);
        let FrameSyntax::Vvc {
            parameters: Some(sets),
            ..
        } = &picture.syntax
        else {
            panic!("missing parameter sets");
        };
        assert!(
            sets.iter()
                .all(|&id| session.sub_unit(id).unwrap().frame_id == new_key.id)
        );
    }
}
