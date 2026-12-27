//! Controlled PES boundaries around the independent three-picture VTM sample.
use mpegts_adapter::{DEFAULT_PMT_PID, DEFAULT_VIDEO_PID};
use mpegts_formats::{
    PatProgram, PatSection, PesHeader, Pid, PmtSection, PmtStream, TS_PACKET_LEN, Timestamp33,
    TsPacket, packetize_bytes, stream_id, stream_type,
};
use wire_codec::{WireDecode, WireEncode};

pub const VTM: &[u8] = include_bytes!("../vtm.vvc");
pub const FIRST_END: usize = 364;
pub const SECOND_END: usize = 462;
pub const BASE: u64 = 126_000;
pub const CUT: usize = 220;

pub fn transport(kind: u8, parts: &[(&[u8], Option<u64>, Option<u64>)]) -> Vec<u8> {
    let pid = Pid::new(DEFAULT_VIDEO_PID).unwrap();
    let pmt_pid = Pid::new(DEFAULT_PMT_PID).unwrap();
    let pat = PatSection::new(
        1,
        0,
        vec![PatProgram {
            program_number: 1,
            pid: pmt_pid,
        }],
    )
    .unwrap();
    let pmt = PmtSection::new(
        1,
        0,
        pid,
        vec![],
        vec![PmtStream {
            stream_type: kind,
            elementary_pid: pid,
            descriptors: vec![],
        }],
    )
    .unwrap();
    let mut bytes = Vec::new();
    let mut append = |pid, cc: &mut u8, start, raw: &[u8]| {
        for packet in packetize_bytes(pid, cc, start, None, raw).unwrap() {
            bytes.extend_from_slice(&packet);
        }
    };
    for (pid, section) in [
        (Pid::PAT, pat.encode_to_bytes().unwrap()),
        (pmt_pid, pmt.encode_to_bytes().unwrap()),
    ] {
        append(pid, &mut 0, true, &[&[0][..], &section].concat());
    }
    let mut cc = 0;
    for (i, &(body, pts, dts)) in parts.iter().enumerate() {
        let header = PesHeader::with_timestamps(
            stream_id::VIDEO_MIN,
            body.len(),
            pts.map(Timestamp33::new_masked),
            dts.map(Timestamp33::new_masked),
            false,
        )
        .unwrap();
        let pes = [&header.encode_to_bytes().unwrap()[..], body].concat();
        if i == 0 && pts.is_some() {
            // Split through the PTS bits and interleave a noncontributing PID.
            append(pid, &mut cc, true, &pes[..12]);
            append(
                Pid::NULL,
                &mut 0,
                false,
                &[0xff; mpegts_formats::TS_MAX_PAYLOAD_LEN],
            );
            append(pid, &mut cc, false, &pes[12..]);
        } else {
            append(pid, &mut cc, true, &pes);
        }
    }
    bytes
}

pub fn crossing() -> Vec<u8> {
    // IDR spans PES 1 and PES 2. PES 2's own PTS/DTS belong to picture 2.
    transport(
        stream_type::VVC,
        &[
            (&VTM[..CUT], Some(BASE), Some(BASE - 900)),
            (
                &VTM[CUT..SECOND_END],
                Some(BASE + 3_000),
                Some(BASE + 3_450),
            ),
            (&VTM[SECOND_END..], Some(BASE + 6_000), None),
        ],
    )
}

/// Split between PES packets, in the middle of the first VCL NAL.
pub fn second_pes(raw: &[u8]) -> usize {
    raw.as_chunks::<TS_PACKET_LEN>()
        .0
        .iter()
        .enumerate()
        .filter_map(|(i, bytes)| {
            let packet = TsPacket::decode_exact(bytes.as_slice()).unwrap();
            (packet.pid.get() == DEFAULT_VIDEO_PID && packet.payload_unit_start_indicator)
                .then_some(i * TS_PACKET_LEN)
        })
        .nth(1)
        .unwrap()
}

pub fn unrelated_pmt_gap() -> Vec<u8> {
    let mut raw = crossing();
    let mut pmt = TsPacket::decode_exact(&raw[TS_PACKET_LEN..2 * TS_PACKET_LEN]).unwrap();
    assert_eq!(pmt.pid.get(), DEFAULT_PMT_PID);
    pmt.continuity_counter = 2;
    let pos = raw.len() - TS_PACKET_LEN;
    raw.splice(pos..pos, pmt.encode_to_bytes().unwrap());
    raw
}

/// Keep every video packet intact but lose AAC packet 1 between the IDR
/// and the two trailing pictures. Both audio PES packets fit in one TS packet.
pub fn unrelated_audio_gap() -> Vec<u8> {
    use codec_aac::{
        adts::AdtsHeader, mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    };
    use mpegts_adapter::DEFAULT_AUDIO_PID;

    let mut raw = crossing();
    let audio = Pid::new(DEFAULT_AUDIO_PID).unwrap();
    let slot = &mut raw[TS_PACKET_LEN..2 * TS_PACKET_LEN];
    let pmt = TsPacket::decode_exact(&slot[..]).unwrap();
    let (_, section) = mpegts_formats::strip_psi_pointer(&pmt.payload).unwrap();
    let mut section = PmtSection::decode_exact(section).unwrap();
    section.streams.push(PmtStream {
        stream_type: stream_type::AAC_ADTS,
        elementary_pid: audio,
        descriptors: vec![],
    });
    let data = [&[0][..], &section.encode_to_bytes().unwrap()].concat();
    let packets = packetize_bytes(pmt.pid, &mut 0, true, None, &data).unwrap();
    assert_eq!(packets.len(), 1);
    slot.copy_from_slice(&packets[0]);

    let asc = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
    let aac = [0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];
    let adts = AdtsHeader::from_asc(&asc, aac.len()).unwrap();
    let audio_frame = [&adts.encode_to_bytes().unwrap()[..], &aac].concat();
    for (mut cc, pts) in [(0, BASE), (2, BASE + 4_180)] {
        let header = PesHeader::with_timestamps(
            stream_id::AUDIO_MIN,
            audio_frame.len(),
            Some(Timestamp33::new_masked(pts)),
            None,
            false,
        )
        .unwrap();
        let pes = [&header.encode_to_bytes().unwrap()[..], &audio_frame].concat();
        let packets = packetize_bytes(audio, &mut cc, true, None, &pes).unwrap();
        assert_eq!(packets.len(), 1);
        let pos = raw.len() - TS_PACKET_LEN;
        raw.splice(pos..pos, packets[0].iter().copied());
    }
    raw
}

/// A gap on the video PID interrupts a partial SPS. Only the complete
/// random access picture starting in the next PES can establish state.
pub fn recovered() -> Vec<u8> {
    let mut raw = transport(
        stream_type::VVC,
        &[
            (&VTM[..90], Some(BASE), None),
            (&VTM[..FIRST_END], Some(BASE + 3_000), None),
            (&VTM[FIRST_END..SECOND_END], Some(BASE + 6_000), None),
            (&VTM[SECOND_END..], Some(BASE + 9_000), None),
        ],
    );
    let start = second_pes(&raw);
    for bytes in raw[start..].as_chunks_mut::<TS_PACKET_LEN>().0 {
        let mut packet = TsPacket::decode_exact(bytes.as_slice()).unwrap();
        if packet.pid.get() == DEFAULT_VIDEO_PID {
            packet.continuity_counter += 1;
            bytes.copy_from_slice(&packet.encode_to_bytes().unwrap());
        }
    }
    raw
}
