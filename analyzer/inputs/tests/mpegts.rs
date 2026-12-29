//! Integration tests for MPEG-TS (188B) and M2TS (192B) ingestion, WireInspect,
//! multi-packet AVC/HEVC/Opus/AAC/MP3/AC-3 indexing, RTP MP2T grafting, and lineage.

#[path = "mpegts/vvc_fixture.rs"]
mod vvc_fixture;

use std::num::NonZeroU32;

use analyzer_inputs::{
    ByteBacking, EntityAnchor, FrameKind, Inputs, LayerRole, effective_audio_config, formats,
    inspect_lineage_node, targets,
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::HevcNalUnit,
    params::{HevcPps, HevcPpsId, HevcSps},
};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use mpegts_formats::{M2TS_PACKET_LEN, M2tsPacket, TS_PACKET_LEN, TsPacket};
use rtp_formats::codec::mp2t::{MP2T_STATIC_PT, RtpMp2tPacketizer};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

const SPS: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];

fn make_large_idr() -> Vec<u8> {
    // > 600 bytes so the IDR spans >= 4 TS packets.
    let mut idr = vec![0x65, 0x88, 0x84, 0x00, 0x10];
    idr.extend(std::iter::repeat_n(0xAA, 640));
    idr
}

fn mux_h264_aac_ts() -> (Vec<u8>, (u32, u32)) {
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps_nal).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap(),
    ))
    .unwrap();
    let video_config = VideoConfig::from(avcc);
    let dims = video_config.dimensions().expect("AVC SPS dimensions");
    let asc = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
    let audio_fmt = AudioFormat::try_from(&asc).unwrap();
    let idr = make_large_idr();
    let mut large_aac = vec![0x21, 0x1A];
    large_aac.extend(std::iter::repeat_n(0x55, 320));

    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut out = BytesMut::new();
    mux.push_frame(
        &MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(video_config),
            layer_id: None,
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: audio_fmt,
            config: Box::new(AudioConfig::AAC(Box::new(asc))),
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(40_000_000, 0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(Bytes::from(idr)).unwrap()],
            },
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                audio_fmt.sample_rate,
                audio_fmt.sample_format,
                audio_fmt.channels,
                0,
            ),
            payload: Bytes::from(large_aac),
        },
        &mut out,
    )
    .unwrap();
    (out.to_vec(), dims)
}

fn mux_hevc_opus_ts() -> Vec<u8> {
    let dim = NonZeroU32::new(64).unwrap();
    let sps = HevcSps::minimal_main(dim, dim, Default::default());
    let pps = HevcPps {
        pps_id: HevcPpsId::try_new(0).unwrap(),
        ..Default::default()
    };
    let vps = Bytes::from_static(&[
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0x95, 0x98, 0x09,
    ]);
    let hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
        vec![vps],
        vec![sps.to_nalu().encode_to_bytes().unwrap()],
        vec![pps.to_nalu().encode_to_bytes().unwrap()],
        &sps,
    )
    .unwrap();
    let mut idr = vec![0x26, 0x01, 0xAF];
    idr.extend(std::iter::repeat_n(0x33, 450));
    let opus_fmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::F32,
        channels: ChannelLayout::Stereo,
    };
    let opus_cfg = AudioConfig::Opus(OpusConfig {
        sample_rate: SampleRate::Hz48000,
        channels: ChannelLayout::Stereo,
        pre_skip: 312,
        output_gain: codec_opus::head::Q7_8Db(0),
        channel_mapping: None,
        dtx: false,
        inband_fec: false,
    });
    // TOC=0xFC (CELT FB 20ms stereo) followed by > 250 bytes so it spans 2 TS packets.
    let mut opus_pkt = vec![0xFC];
    opus_pkt.extend(std::iter::repeat_n(0x22, 260));

    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut out = BytesMut::new();
    mux.push_frame(
        &MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Hevc(Box::new(
                codec_common::video::HevcVideoConfig {
                    vps: None,
                    sps: Some(sps),
                    pps: None,
                    hvcc: Some(hvcc),
                },
            ))),
            layer_id: None,
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: opus_fmt,
            config: Box::new(opus_cfg),
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::HEVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(0, 0),
            ),
            payload: VideoFrameUnit::Hevc {
                nal_units: vec![HevcNalUnit::decode_exact(Bytes::from(idr)).unwrap()],
            },
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                opus_fmt.sample_rate,
                opus_fmt.sample_format,
                opus_fmt.channels,
                0,
            ),
            payload: Bytes::from(opus_pkt),
        },
        &mut out,
    )
    .unwrap();
    out.to_vec()
}

#[test]
fn ingest_h264_aac_ts_indexes_psi_pes_multi_packet_nalu_and_audio_reassembly() {
    let (bytes, (expected_w, expected_h)) = mux_h264_aac_ts();
    let session = Inputs::from_bytes("sample.ts", Bytes::from(bytes.clone()), None).unwrap();
    assert_eq!(session.format, formats::MPEG_TS);
    let video_track = session
        .tracks
        .iter()
        .find(|t| t.kind == analyzer_inputs::TrackKind::Video)
        .expect("video track");
    assert_eq!(video_track.width, Some(expected_w));
    assert_eq!(video_track.height, Some(expected_h));
    assert_eq!(session.packets.len(), bytes.len() / TS_PACKET_LEN);
    assert!(
        session
            .signaling
            .iter()
            .any(|s| s.inspect_target == targets::MPEGTS_PAT)
    );
    assert!(
        session
            .signaling
            .iter()
            .any(|s| s.inspect_target == targets::MPEGTS_PMT)
    );

    // Inspect PAT and PMT signaling events.
    for sig in &session.signaling {
        let stack = session.resolve_lineage(EntityAnchor::Signaling(sig.id));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert!(
            view.error_message.is_none(),
            "{:?}: {:?}",
            sig.protocol,
            view.error_message
        );
    }

    // Multi-packet video keyframe links to >= 4 TS packets and exposes reassembled IDR lineage.
    let key = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .expect("video keyframe");
    assert!(key.packet_ids.len() >= 4);
    assert_eq!(key.cts_ms, 40);
    let stack = session.resolve_lineage(EntityAnchor::Frame(key.id));
    let codec_slot = stack
        .slots
        .iter()
        .find(|s| s.role == LayerRole::CodecUnit)
        .expect("codec unit slot");
    assert!(codec_slot.siblings.iter().any(|node| matches!(
        &node.backing,
        ByteBacking::Reassembled { source_ranges, .. } if source_ranges.len() >= 2
    )));

    // Multi-packet audio reassembles transparently via sample_bytes and exposes effective_audio_config.
    let audio = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::Audio)
        .expect("audio frame");
    assert!(effective_audio_config(&session, audio.id).is_some());
    let sample = session.sample_bytes(audio, 4096).unwrap();
    assert_eq!(sample.len(), 322);
    assert_eq!(&sample[..2], &[0x21, 0x1A]);

    // Inspect a TS packet node directly.
    let pkt_stack = session.resolve_lineage(EntityAnchor::Packet(key.packet_ids[0]));
    let pkt_view = inspect_lineage_node(&session, pkt_stack.active_node().unwrap()).unwrap();
    assert_eq!(pkt_view.target, targets::MPEGTS_PACKET);
    assert!(pkt_view.error_message.is_none());
}

#[test]
fn ingest_hevc_opus_ts_and_m2ts_and_rtp_mp2t_inspect() {
    let ts_bytes = mux_hevc_opus_ts();
    let session = Inputs::from_bytes("hevc_opus.ts", Bytes::from(ts_bytes.clone()), None).unwrap();
    assert_eq!(session.format, formats::MPEG_TS);
    let video_track = session
        .tracks
        .iter()
        .find(|t| t.kind == analyzer_inputs::TrackKind::Video)
        .expect("HEVC video track");
    assert_eq!(video_track.width, Some(64));
    assert_eq!(video_track.height, Some(64));
    let audio = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::Audio)
        .expect("opus frame");
    assert!(matches!(
        effective_audio_config(&session, audio.id),
        Some(AudioConfig::Opus(_))
    ));
    let opus_sample = session.sample_bytes(audio, 4096).unwrap();
    assert_eq!(opus_sample.len(), 261);
    assert_eq!(opus_sample[0], 0xFC);

    // Wrap the same TS packets into 192-byte M2TS and verify stride detection + inspect.
    let mut m2ts = BytesMut::new();
    for (i, chunk) in ts_bytes.as_chunks::<TS_PACKET_LEN>().0.iter().enumerate() {
        let packet = TsPacket::decode_exact(Bytes::copy_from_slice(chunk)).unwrap();
        let m = M2tsPacket {
            copy_permission_indicator: 0,
            arrival_time_stamp: (i as u32) * 1000,
            packet,
        };
        m.encode(&mut ByteWriter::new(&mut m2ts)).unwrap();
    }
    let m2ts_session = Inputs::from_bytes("stream.m2ts", m2ts.freeze(), None).unwrap();
    assert_eq!(m2ts_session.format, formats::MPEG_TS);
    assert_eq!(m2ts_session.packets.len(), ts_bytes.len() / TS_PACKET_LEN);
    assert_eq!(m2ts_session.packets[0].byte_range.len(), M2TS_PACKET_LEN);
    assert_eq!(m2ts_session.packets[0].inspect_target, targets::M2TS_PACKET);

    // Verify RTP PT=33 grafts Mp2tPayload inside inspect_rtp_packet.
    let mut packetizer = RtpMp2tPacketizer::try_new(MP2T_STATIC_PT, 0x99, 1, 2).unwrap();
    let mut rtp_out = Vec::new();
    packetizer
        .push_ts_bytes(&ts_bytes[..TS_PACKET_LEN * 2], 90_000, &mut rtp_out)
        .unwrap();
    let wire_rtp = rtp_out[0].encode_to_bytes().unwrap();
    let view = session
        .queries()
        .inspector()
        .unwrap()
        .inspect(
            &session,
            targets::RTP_PACKET,
            "RTP",
            ByteBacking::Decoded { bytes: wire_rtp },
            None,
        )
        .unwrap();
    assert!(view.error_message.is_none());
    assert!(
        view.tree.find_by_path("payload.rtp_mp2t_payload").is_some()
            || view.tree.nodes.iter().any(|n| n.name() == "packet"),
        "expected grafted Mp2tPayload nodes inside RTP PT=33 packet"
    );
}

#[test]
fn p1_6_p2_3_p2_5_p3_1_ts204_multipacket_psi_config_link_and_opus_scope() {
    use mpegts_formats::{
        PatProgram, PatSection, Pid, PmtSection, PmtStream, TS_204_PACKET_LEN, Ts204Packet,
        stream_type,
    };

    // 1. P3-1: MPEGTS_OPUS_HEADER is classified as SyntaxScope::Container.
    let (ts_bytes, _) = mux_h264_aac_ts();
    let session = Inputs::from_bytes("h264_aac.ts", Bytes::from(ts_bytes.clone()), None).unwrap();
    let opus_prof = session.syntax_profile(targets::MPEGTS_OPUS_HEADER);
    assert_eq!(
        opus_prof.scope,
        analyzer_inputs::inspect::SyntaxScope::Container
    );

    // 2. P1-6: 0-byte synthesized VideoConfig does not steal primary packet.frame_id from IDR.
    let key = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .expect("IDR frame");
    let first_idr_pkt = &session.packets[key.packet_ids[0].0 as usize];
    assert_eq!(
        first_idr_pkt.frame_id,
        Some(key.id),
        "primary packet frame_id must point to the IDR frame, not synthesized VideoConfig"
    );

    // 3. P2-5: 204-byte DVB TS ingest & inspect.
    let mut ts204 = BytesMut::new();
    for chunk in ts_bytes.as_chunks::<TS_PACKET_LEN>().0 {
        let pkt = TsPacket::decode_exact(Bytes::copy_from_slice(chunk)).unwrap();
        Ts204Packet { packet: pkt }
            .encode(&mut ByteWriter::new(&mut ts204))
            .unwrap();
    }
    let s204 = Inputs::from_bytes("dvb.ts", ts204.freeze(), None).unwrap();
    assert_eq!(s204.packets[0].byte_range.len(), TS_204_PACKET_LEN);
    assert_eq!(s204.packets[0].inspect_target, targets::TS204_PACKET);
    let view204 = s204
        .queries()
        .inspector()
        .unwrap()
        .inspect(
            &s204,
            targets::TS204_PACKET,
            "TS204",
            ByteBacking::StreamSlice {
                outer_range: s204.packets[0].byte_range.clone(),
                layer_range: s204.packets[0].byte_range.clone(),
            },
            None,
        )
        .unwrap();
    assert!(view204.error_message.is_none());

    // 4. P1-6: Multi-packet PMT resolves via ByteBacking::Reassembled trimmed of trailing 0xFF.
    let mut es_list = Vec::new();
    for i in 0..50u16 {
        es_list.push(PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100 + i).unwrap(),
            descriptors: vec![],
        });
    }
    let pat = PatSection::new(
        1,
        0,
        vec![PatProgram {
            program_number: 1,
            pid: Pid::new(0x1000).unwrap(),
        }],
    )
    .unwrap();
    let pmt = PmtSection::new(1, 0, Pid::new(0x0100).unwrap(), vec![], es_list).unwrap();
    let mut pat_raw = BytesMut::new();
    pat.encode(&mut ByteWriter::new(&mut pat_raw)).unwrap();
    let mut pmt_raw = BytesMut::new();
    pmt.encode(&mut ByteWriter::new(&mut pmt_raw)).unwrap();
    let mut psi_stream = BytesMut::new();
    let mut cc = 0u8;
    let mut pat_sec = vec![0x00];
    pat_sec.extend_from_slice(&pat_raw);
    for pkt in mpegts_formats::packetize_bytes(Pid::PAT, &mut cc, true, None, &pat_sec).unwrap() {
        psi_stream.extend_from_slice(&pkt);
    }
    cc = 0;
    let mut pmt_sec = vec![0x00];
    pmt_sec.extend_from_slice(&pmt_raw);
    for pkt in
        mpegts_formats::packetize_bytes(Pid::new(0x1000).unwrap(), &mut cc, true, None, &pmt_sec)
            .unwrap()
    {
        psi_stream.extend_from_slice(&pkt);
    }
    let psi_session = Inputs::from_bytes("big_pmt.ts", psi_stream.freeze(), None).unwrap();
    assert_eq!(psi_session.tracks.len(), 50);
    for (index, track) in psi_session.tracks.iter().enumerate() {
        let caps = psi_session.track_capabilities(track.id).unwrap();
        assert_eq!(track.source_track_id, Some(0x0100 + index as u32));
        assert!(caps.discovered && caps.demux_supported && !caps.indexed);
        let reason = if index == 0 {
            analyzer_inputs::TrackCapabilityReason::EmptyTrack
        } else {
            analyzer_inputs::TrackCapabilityReason::SkippedByPlaybackSelection
        };
        assert_eq!(caps.reason, Some(reason));
    }
    let pmt_sig = psi_session
        .signaling
        .iter()
        .find(|s| s.inspect_target == targets::MPEGTS_PMT)
        .expect("PMT signaling");
    let pmt_stack = psi_session.resolve_lineage(EntityAnchor::Signaling(pmt_sig.id));
    let pmt_node = pmt_stack.active_node().unwrap();
    assert!(matches!(pmt_node.backing, ByteBacking::Reassembled { .. }));
    let pmt_view = inspect_lineage_node(&psi_session, pmt_node).unwrap();
    assert!(pmt_view.error_message.is_none());

    // 5. P2-3: Error from ingest_mpegts preserves Error::source() via AnalyzerError::Container.
    let mut bad = ts_bytes;
    // Flip scrambling bits on PAT packet to trigger ScrambledStreamUnsupported.
    bad[3] |= 0x80;
    let err = Inputs::from_bytes("scrambled.ts", Bytes::from(bad), None).unwrap_err();
    assert!(matches!(err, analyzer_inputs::AnalyzerError::Container(_)));
    assert!(std::error::Error::source(&err).is_some());
}

#[test]
fn issue_439_delivered_ts_frame_errors_multipart_pes_opus_hdr_and_monotonic_epoch() {
    use analyzer_inputs::{
        DemuxedAudio, FrameId, PacketId, PacketRecord, TrackId, TrackKind,
        ingest::{IngestDraft, mpegts::index_delivered_ts_frame},
        units,
    };
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::nalu::NalUnit;
    use media_core::MediaFrame;
    use mpegts_formats::{
        OpusAudioHeader, PatProgram, PatSection, Pid, PmtSection, PmtStream, stream_type,
    };
    use wire_codec::WireEncode;

    let push_raw_pkt = |draft: &mut IngestDraft, buf: &mut Vec<u8>, bytes: &[u8]| -> PacketId {
        let start = buf.len();
        buf.extend_from_slice(bytes);
        let id = PacketId(draft.packets.len() as u32);
        draft.packets.push(PacketRecord {
            id,
            index: draft.packets.len(),
            arrival_us: 0,
            protocol: "MPEG-TS".to_owned(),
            seq: Some(0),
            byte_range: start..buf.len(),
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: targets::MPEGTS_PACKET,
            summary: String::new(),
        });
        id
    };

    // 1. Read errors propagate explicitly from `index_delivered_ts_frame`.
    let mut err_draft = IngestDraft::default();
    let mut err_buf = Vec::new();
    let pkt0 = push_raw_pkt(&mut err_draft, &mut err_buf, &[0x47u8; TS_PACKET_LEN]);
    err_draft.tracks.push(analyzer_inputs::MediaTrack {
        id: TrackId(0),
        kind: TrackKind::Audio,
        codec: analyzer_inputs::codecs::AAC,
        label: "A".to_owned(),
        timescale: 90_000,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: None,
        init_packet: None,
        container_info: None,
    });
    let mut audio_state = DemuxedAudio::default();
    let mut audio_cursor = None;
    let res = index_delivered_ts_frame(
        &mut err_draft,
        FrameId(0),
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[1, 2, 3]),
        },
        vec![pkt0],
        |_| Err(analyzer_inputs::AnalyzerError::InvalidMagic("disk")),
        &mut audio_state,
        TrackId(0),
        0,
        0,
        None,
        None,
        &mut audio_cursor,
    );
    assert!(matches!(
        res,
        Err(analyzer_inputs::AnalyzerError::InvalidMagic("disk"))
    ));

    // 2. Extended PES header spanning 2 TS packets never leaks header bytes into payload_range.
    let mut pes_hdr = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 200];
    pes_hdr.extend_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
    pes_hdr.resize(9 + 200, 0xFF);
    let idr_annexb = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0x10];
    let mut pes_stream = pes_hdr.clone();
    pes_stream.extend_from_slice(&idr_annexb);
    let mut cc = 0u8;
    let pkts = mpegts_formats::packetize_bytes(
        Pid::new(0x0100).unwrap(),
        &mut cc,
        true,
        None,
        &pes_stream,
    )
    .unwrap();
    assert_eq!(pkts.len(), 2);

    let mut vid_draft = IngestDraft::default();
    let mut vid_buf = Vec::new();
    let vid_pkt_ids: Vec<_> = pkts
        .iter()
        .map(|p| push_raw_pkt(&mut vid_draft, &mut vid_buf, p))
        .collect();
    vid_draft.tracks.push(analyzer_inputs::MediaTrack {
        id: TrackId(0),
        kind: TrackKind::Video,
        codec: analyzer_inputs::codecs::AVC,
        label: "V".to_owned(),
        timescale: 90_000,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: None,
        init_packet: None,
        container_info: None,
    });
    let mut audio_state = DemuxedAudio::default();
    let mut audio_cursor = None;
    let idr_nal = NalUnit::decode_exact(Bytes::copy_from_slice(&idr_annexb[4..])).unwrap();
    let vid_bytes = Bytes::from(vid_buf);
    index_delivered_ts_frame(
        &mut vid_draft,
        FrameId(0),
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr_nal],
            },
        },
        vid_pkt_ids,
        |r| Ok(vid_bytes.slice(r)),
        &mut audio_state,
        TrackId(0),
        0,
        0,
        None,
        None,
        &mut audio_cursor,
    )
    .unwrap();
    assert_eq!(
        &vid_bytes[vid_draft.frames[0].payload_range.clone()],
        &idr_annexb
    );

    // 3. Opus delivered TS frame emits MPEGTS_OPUS_HEADER child unit.
    let opus_au = [0xFCu8, 0x01, 0x02, 0x03];
    let opus_hdr = OpusAudioHeader::simple(opus_au.len());
    let mut opus_hdr_buf = BytesMut::new();
    opus_hdr
        .encode(&mut ByteWriter::new(&mut opus_hdr_buf))
        .unwrap();
    let mut opus_pes = BytesMut::new();
    mpegts_formats::PesHeader::with_timestamps(
        0xBD,
        opus_hdr_buf.len() + opus_au.len(),
        Some(mpegts_formats::Timestamp33::new_masked(90_000)),
        None,
        true,
    )
    .unwrap()
    .encode(&mut ByteWriter::new(&mut opus_pes))
    .unwrap();
    opus_pes.extend_from_slice(&opus_hdr_buf);
    opus_pes.extend_from_slice(&opus_au);
    let mut opus_cc = 0u8;
    let opus_pkts = mpegts_formats::packetize_bytes(
        Pid::new(0x0101).unwrap(),
        &mut opus_cc,
        true,
        None,
        &opus_pes,
    )
    .unwrap();
    let mut opus_draft = IngestDraft::default();
    let mut opus_buf = Vec::new();
    let opus_pkt_ids: Vec<_> = opus_pkts
        .iter()
        .map(|p| push_raw_pkt(&mut opus_draft, &mut opus_buf, p))
        .collect();
    opus_draft.tracks.push(analyzer_inputs::MediaTrack {
        id: TrackId(0),
        kind: TrackKind::Audio,
        codec: analyzer_inputs::codecs::OPUS,
        label: "Opus".to_owned(),
        timescale: 90_000,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: Some(48_000),
        channels: Some(2),
        source_track_id: None,
        init_packet: None,
        container_info: None,
    });
    let opus_bytes = Bytes::from(opus_buf);
    index_delivered_ts_frame(
        &mut opus_draft,
        FrameId(0),
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::copy_from_slice(&opus_au),
        },
        opus_pkt_ids,
        |r| Ok(opus_bytes.slice(r)),
        &mut audio_state,
        TrackId(0),
        0,
        0,
        None,
        None,
        &mut audio_cursor,
    )
    .unwrap();
    let opus_sub = opus_draft
        .sub_units
        .iter()
        .find(|u| u.kind == units::MPEGTS_OPUS_HEADER)
        .expect("MPEGTS_OPUS_HEADER subunit must be emitted");
    assert_eq!(
        &opus_bytes[opus_sub.byte_range.clone()],
        opus_hdr_buf.as_ref()
    );

    // 4. Consecutive non-packet discontinuities (incomplete bounded PES overwritten by PUSI)
    //    increment `epoch` monotonically (0 -> 1 -> 2), never clamping at 1.
    let pat = PatSection::new(
        1,
        0,
        vec![PatProgram {
            program_number: 1,
            pid: Pid::new(0x1000).unwrap(),
        }],
    )
    .unwrap();
    let pmt = PmtSection::new(
        1,
        0,
        Pid::new(0x0100).unwrap(),
        vec![],
        vec![PmtStream {
            stream_type: stream_type::AVC,
            elementary_pid: Pid::new(0x0100).unwrap(),
            descriptors: vec![],
        }],
    )
    .unwrap();
    let mut stream = BytesMut::new();
    let mut pat_raw = BytesMut::new();
    pat.encode(&mut ByteWriter::new(&mut pat_raw)).unwrap();
    let mut pat_sec = vec![0x00];
    pat_sec.extend_from_slice(&pat_raw);
    let mut pat_cc = 0u8;
    for p in mpegts_formats::packetize_bytes(Pid::PAT, &mut pat_cc, true, None, &pat_sec).unwrap() {
        stream.extend_from_slice(&p);
    }
    let mut pmt_raw = BytesMut::new();
    pmt.encode(&mut ByteWriter::new(&mut pmt_raw)).unwrap();
    let mut pmt_sec = vec![0x00];
    pmt_sec.extend_from_slice(&pmt_raw);
    let mut pmt_cc = 0u8;
    for p in mpegts_formats::packetize_bytes(
        Pid::new(0x1000).unwrap(),
        &mut pmt_cc,
        true,
        None,
        &pmt_sec,
    )
    .unwrap()
    {
        stream.extend_from_slice(&p);
    }
    let mut vcc = 0u8;
    let push_vid_pes =
        |out: &mut BytesMut, cc: &mut u8, declared_len: u16, pts_raw: u64, body: &[u8]| {
            let pts = mpegts_formats::Timestamp33::new_masked(pts_raw);
            let mut hdr =
                mpegts_formats::PesHeader::with_timestamps(0xE0, 0, Some(pts), None, true).unwrap();
            hdr.pes_packet_length = declared_len;
            let mut pes = BytesMut::new();
            hdr.encode(&mut ByteWriter::new(&mut pes)).unwrap();
            pes.extend_from_slice(body);
            for p in
                mpegts_formats::packetize_bytes(Pid::new(0x0100).unwrap(), cc, true, None, &pes)
                    .unwrap()
            {
                out.extend_from_slice(&p);
            }
        };
    let idr = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0x10];
    push_vid_pes(&mut stream, &mut vcc, 0, 90_000, &idr); // emitted at epoch 0
    push_vid_pes(&mut stream, &mut vcc, 500, 93_600, &idr); // truncated bounded PES
    push_vid_pes(&mut stream, &mut vcc, 0, 97_200, &idr); // overwrites -> emitted at epoch 1
    push_vid_pes(&mut stream, &mut vcc, 500, 99_000, &idr); // second truncated bounded PES
    push_vid_pes(&mut stream, &mut vcc, 0, 100_800, &idr); // overwrites -> emitted at epoch 2

    let ep_session = Inputs::from_bytes("epochs.ts", stream.freeze(), None).unwrap();
    let epochs: Vec<u64> = ep_session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .filter_map(|f| ep_session.sample_binding(f).discontinuity)
        .collect();
    assert_eq!(
        epochs,
        vec![0, 1, 2],
        "consecutive non-packet discontinuities must increment epoch monotonically (0 -> 1 -> 2)"
    );
}

mod inventory {
    use super::*;
    use analyzer_inputs::{CodecKind, TrackCapabilityReason, TrackId, TrackKind, codecs};
    use mpegts_adapter::{MpegTsAdapterError, MpegTsDemuxConfig, MpegTsStreamDemuxEngine};
    use mpegts_formats::{
        PatProgram, PatSection, Pid, PmtSection, PmtStream, packetize_bytes, stream_type,
    };

    const PMT: u16 = 0x1000;
    const VIDEO: u16 = 0x0100;

    #[derive(Default)]
    struct Tables {
        bytes: BytesMut,
        counters: std::collections::HashMap<Pid, u8>,
    }

    impl Tables {
        fn append(&mut self, pid: Pid, raw: Bytes) {
            let mut payload = vec![0];
            payload.extend_from_slice(&raw);
            let cc = self.counters.entry(pid).or_default();
            for pkt in packetize_bytes(pid, cc, true, None, &payload).unwrap() {
                self.bytes.extend_from_slice(&pkt);
            }
        }

        fn pes(&mut self, pid: u16, sid: u8, pts: u64, bytes: &[u8]) {
            let pid = Pid::new(pid).unwrap();
            let header = mpegts_formats::PesHeader::with_timestamps(
                sid,
                bytes.len(),
                Some(mpegts_formats::Timestamp33::new_masked(pts)),
                None,
                true,
            )
            .unwrap();
            let mut payload = header.encode_to_vec().unwrap();
            payload.extend_from_slice(bytes);
            let cc = self.counters.entry(pid).or_default();
            for pkt in packetize_bytes(pid, cc, true, None, &payload).unwrap() {
                self.bytes.extend_from_slice(&pkt);
            }
        }

        fn pat(&mut self, version: u8, pid: u16) {
            let pat = PatSection::new(
                1,
                version,
                vec![PatProgram {
                    program_number: 1,
                    pid: Pid::new(pid).unwrap(),
                }],
            )
            .unwrap();
            self.append(Pid::PAT, pat.encode_to_bytes().unwrap());
        }

        fn pmt(&mut self, pid: u16, version: u8, current: bool, types: &[(u16, u8)]) {
            let streams = types
                .iter()
                .map(|&(pid, stream_type)| PmtStream {
                    stream_type,
                    elementary_pid: Pid::new(pid).unwrap(),
                    descriptors: Vec::new(),
                })
                .collect();
            let mut map =
                PmtSection::new(1, version, Pid::new(VIDEO).unwrap(), vec![], streams).unwrap();
            map.current_next_indicator = current;
            map.crc32 = map.compute_crc32().unwrap();
            self.append(Pid::new(pid).unwrap(), map.encode_to_bytes().unwrap());
        }
    }

    #[test]
    fn unsupported_recording_keeps_signaling_but_a_delivery_sink_still_fails() {
        let mut tables = Tables::default();
        tables.pat(0, PMT);
        let declaration = [(VIDEO, stream_type::MPEG2_VIDEO)];
        tables.pmt(PMT, 0, true, &declaration);
        tables.pmt(PMT, 0, true, &declaration);
        let bytes = tables.bytes.freeze();
        let session = Inputs::from_bytes("mpeg2.ts", bytes.clone(), None).unwrap();
        assert!(session.frames.is_empty());
        assert_eq!(session.packets.len(), 3);
        assert_eq!(session.signaling.len(), 3);
        assert_eq!(session.tracks.len(), 1);
        let track = &session.tracks[0];
        assert_eq!(track.kind, TrackKind::Video);
        assert_eq!(track.source_track_id, Some(VIDEO.into()));
        assert_eq!(track.codec, CodecKind::Unknown("MPEG-2 Video".into()));
        let caps = session.track_capabilities(track.id).unwrap();
        assert!(caps.discovered);
        assert!(!caps.demux_supported && !caps.indexed && !caps.preview_compatible);
        assert_eq!(
            caps.reason,
            Some(TrackCapabilityReason::UnsupportedElementaryStream {
                stream_type: stream_type::MPEG2_VIDEO,
            })
        );

        let mut engine = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
        let mut frames = Vec::new();
        engine.push_bytes(&bytes, &mut frames).unwrap();
        assert!(matches!(
            engine.finish_eof(&mut frames),
            Err(MpegTsAdapterError::NoSupportedElementaryStreams)
        ));
        assert!(frames.is_empty());

        let mut damaged = bytes.to_vec();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        let error = Inputs::from_bytes("broken.ts", damaged.into(), None).unwrap_err();
        assert!(matches!(
            error,
            analyzer_inputs::AnalyzerError::Container(_)
        ));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn the_same_pid_can_announce_vvc_between_two_avc_generations_without_media() {
        let mut tables = Tables::default();
        tables.pat(0, PMT);
        for (version, kind) in [
            stream_type::AVC,
            stream_type::VVC,
            stream_type::VVC,
            stream_type::AVC,
        ]
        .into_iter()
        .enumerate()
        {
            tables.pmt(PMT, version as u8, true, &[(VIDEO, kind)]);
        }
        let session = Inputs::from_bytes("switch.ts", tables.bytes.freeze(), None).unwrap();
        assert_eq!(session.tracks.len(), 3);
        for (track, codec) in session
            .tracks
            .iter()
            .zip([codecs::AVC, codecs::VVC, codecs::AVC])
        {
            assert_eq!(track.codec, codec);
            assert_eq!(track.source_track_id, Some(VIDEO.into()));
            let caps = session.track_capabilities(track.id).unwrap();
            assert!(caps.discovered && caps.demux_supported && !caps.indexed);
            assert_eq!(caps.reason, Some(TrackCapabilityReason::EmptyTrack));
        }
        assert!(session.frames.is_empty());
    }

    #[test]
    fn reused_pid_keeps_avc_and_vvc_picture_origins_on_their_own_tracks() {
        use analyzer_inputs::ingest::mpegts::vvc_source;
        use mpegts_formats::stream_id;
        use vvc_fixture::{BASE, FIRST_END, SECOND_END, VTM};

        let mut tables = Tables::default();
        tables.pat(0, PMT);
        tables.pmt(PMT, 0, true, &[(VIDEO, stream_type::AVC)]);
        let start = &[0, 0, 0, 1][..];
        let avc = [start, SPS, start, PPS, start, &make_large_idr()].concat();
        tables.pes(VIDEO, stream_id::VIDEO_MIN, 0, &avc);
        tables.pmt(PMT, 1, true, &[(VIDEO, stream_type::VVC)]);
        tables.pes(VIDEO, stream_id::VIDEO_MIN, BASE, &VTM[..FIRST_END]);
        // A new PMT version alone must not reset either the active configuration
        // or the in-flight access unit waiting for the next delimiter.
        tables.pmt(PMT, 2, true, &[(VIDEO, stream_type::VVC)]);
        tables.pes(
            VIDEO,
            stream_id::VIDEO_MIN,
            BASE + 3_000,
            &VTM[FIRST_END..SECOND_END],
        );
        tables.pes(
            VIDEO,
            stream_id::VIDEO_MIN,
            BASE + 6_000,
            &VTM[SECOND_END..],
        );
        let s = Inputs::from_bytes("reuse.ts", tables.bytes.freeze(), None).unwrap();
        assert_eq!(s.tracks.len(), 2);
        let [avc, vvc] = [&s.tracks[0], &s.tracks[1]];
        assert_eq!((&avc.codec, &vvc.codec), (&codecs::AVC, &codecs::VVC));
        assert_eq!(s.indexed_samples(avc.id), 1);
        assert_eq!(s.indexed_samples(vvc.id), 3);
        for frame in s.frames.iter().filter(|f| f.kind != FrameKind::Config) {
            let config = s.sample_binding(frame).configuration.unwrap();
            assert_eq!(s.frame(config).unwrap().track_id, frame.track_id);
            assert_eq!(vvc_source(&s, frame.id).is_some(), frame.track_id == vvc.id);
        }
        let caps = s.track_capabilities(vvc.id).unwrap();
        assert!(caps.indexed && caps.syntax_inspectable && !caps.preview_compatible);
        assert_eq!(
            caps.reason,
            Some(TrackCapabilityReason::NoPreviewDecoder { codec: codecs::VVC })
        );
    }

    #[test]
    fn only_committed_declared_streams_create_tracks_and_pid_reuse_preserves_history() {
        let mut tables = Tables::default();
        tables.pat(0, PMT);
        let a = [(VIDEO, stream_type::AVC)];
        tables.pmt(PMT, 0, true, &a);
        tables.pmt(PMT, 1, false, &[(VIDEO, stream_type::HEVC)]);
        tables.pmt(PMT, 0, true, &a);
        tables.pmt(PMT, 1, true, &[(VIDEO, stream_type::MPEG4_VIDEO)]);
        tables.pmt(PMT, 2, true, &[]);
        tables.pmt(PMT, 3, true, &a);
        tables.pat(1, PMT + 1);
        tables.pmt(PMT + 1, 0, true, &a);
        let session = Inputs::from_bytes("changes.ts", tables.bytes.freeze(), None).unwrap();
        assert_eq!(session.signaling.len(), 9);
        assert_eq!(session.tracks.len(), 4);
        assert!(
            session
                .tracks
                .iter()
                .all(|t| t.source_track_id == Some(VIDEO.into()))
        );
        assert_eq!(session.tracks[0].codec, codecs::AVC);
        assert_eq!(
            session.tracks[1].codec,
            CodecKind::Unknown("MPEG-4 Visual".into())
        );
        for n in [0, 2, 3] {
            assert_eq!(session.tracks[n].codec, codecs::AVC);
            assert_eq!(
                session
                    .track_capabilities(TrackId(n as u32))
                    .unwrap()
                    .reason,
                Some(TrackCapabilityReason::EmptyTrack)
            );
        }
    }

    #[test]
    fn same_mp3_binding_keeps_config_across_equivalent_stream_types_and_resets_on_reuse() {
        use mpegts_formats::stream_id;
        let audio = VIDEO + 1;
        let mut tables = Tables::default();
        tables.pat(0, PMT);
        // MPEG-1 Layer III, 128 kb/s at 44100 Hz, one complete 417-byte frame.
        let mut sample = [0u8; 417];
        sample[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x64]);
        let primary = [(audio, stream_type::MPEG1_AUDIO)];
        tables.pmt(PMT, 0, true, &primary);
        tables.pes(audio, stream_id::AUDIO_MIN, 0, &sample);
        tables.pmt(PMT, 1, true, &[(audio, stream_type::MPEG2_AUDIO)]);
        tables.pes(audio, stream_id::AUDIO_MIN, 9000, &sample);
        tables.pmt(PMT, 2, true, &[]);
        tables.pmt(PMT, 3, true, &primary);
        tables.pes(audio, stream_id::AUDIO_MIN, 18_000, &sample);
        let session = Inputs::from_bytes("alias.ts", tables.bytes.freeze(), None).unwrap();
        assert_eq!(session.tracks.len(), 2);
        let frames: Vec<_> = session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .collect();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].track_id, frames[1].track_id);
        assert_ne!(frames[1].track_id, frames[2].track_id);
        let bindings: Vec<_> = frames
            .iter()
            .map(|f| {
                assert!(matches!(
                    effective_audio_config(&session, f.id),
                    Some(AudioConfig::Mp3(_))
                ));
                assert_eq!(f.codec, codecs::MP3);
                let config = session.sample_binding(f).configuration.unwrap();
                assert_eq!(session.frame(config).unwrap().track_id, f.track_id);
                config
            })
            .collect();
        assert_eq!(bindings[0], bindings[1]);
        assert_ne!(bindings[1], bindings[2]);
    }

    #[test]
    fn configuration_only_track_becomes_indexed_on_the_first_picture() {
        use mpegts_formats::stream_id;
        let mut tables = Tables::default();
        tables.pat(0, PMT);
        tables.pmt(PMT, 0, true, &[(VIDEO, stream_type::AVC)]);
        let start = &[0, 0, 0, 1][..];
        let parameters = [start, SPS, start, PPS].concat();
        tables.pes(VIDEO, stream_id::VIDEO_MIN, 0, &parameters);
        let config_only =
            Inputs::from_bytes("config.ts", tables.bytes.clone().freeze(), None).unwrap();
        assert_eq!(config_only.frames.len(), 1);
        assert_eq!(config_only.frames[0].kind, FrameKind::Config);
        assert_eq!(
            config_only.track_capabilities(TrackId(0)).unwrap().reason,
            Some(TrackCapabilityReason::EmptyTrack)
        );
        let slice = [start, &make_large_idr()].concat();
        tables.pes(VIDEO, stream_id::VIDEO_MIN, 9000, &slice);
        let session = Inputs::from_bytes("picture.ts", tables.bytes.freeze(), None).unwrap();
        let picture = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        assert_eq!(
            session.sample_binding(picture).configuration,
            Some(session.frames[0].id)
        );
        assert!(
            session
                .track_capabilities(TrackId(0))
                .is_none_or(|caps| caps.indexed)
        );
    }

    #[test]
    fn future_pat_and_other_program_pmt_cannot_replace_the_selected_program() {
        let mut tables = Tables::default();
        let pid = Pid::new(PMT).unwrap();
        tables.pat(0, PMT);
        let first = [(VIDEO, stream_type::AVC)];
        tables.pmt(PMT, 0, true, &first);
        let mut pat = PatSection::new(
            1,
            1,
            vec![PatProgram {
                program_number: 2,
                pid,
            }],
        )
        .unwrap();
        pat.current_next_indicator = false;
        pat.crc32 = pat.compute_crc32().unwrap();
        tables.append(Pid::PAT, pat.encode_to_bytes().unwrap());
        let other = PmtSection::new(
            2,
            0,
            Pid::new(VIDEO).unwrap(),
            vec![],
            vec![PmtStream {
                stream_type: stream_type::HEVC,
                elementary_pid: Pid::new(VIDEO).unwrap(),
                descriptors: vec![],
            }],
        )
        .unwrap();
        tables.append(pid, other.encode_to_bytes().unwrap());
        tables.pmt(PMT, 1, true, &first);
        pat.current_next_indicator = true;
        pat.crc32 = pat.compute_crc32().unwrap();
        tables.append(Pid::PAT, pat.encode_to_bytes().unwrap());
        tables.pat(2, PMT);
        tables.pmt(PMT, 2, true, &first);
        let session = Inputs::from_bytes("program.ts", tables.bytes.freeze(), None).unwrap();
        assert_eq!(session.tracks.len(), 2);
        assert!(
            session
                .tracks
                .iter()
                .all(|track| track.codec == codecs::AVC)
        );
    }

    #[test]
    fn private_dvb_eac3_signals_audio_without_a_playback_binding() {
        use mpegts_formats::{TsDescriptor, descriptor_tag};
        let mut tables = Tables::default();
        tables.pat(0, PMT);
        let audio = Pid::new(VIDEO + 1).unwrap();
        let pmt = PmtSection::new(
            1,
            0,
            audio,
            vec![],
            vec![PmtStream {
                stream_type: stream_type::PES_PRIVATE_DATA,
                elementary_pid: audio,
                descriptors: vec![TsDescriptor::Other {
                    descriptor_tag: descriptor_tag::EAC3_DVB,
                    data: Bytes::from_static(&[0]),
                }],
            }],
        )
        .unwrap();
        for _ in 0..2 {
            tables.append(Pid::new(PMT).unwrap(), pmt.encode_to_bytes().unwrap());
        }
        let session = Inputs::from_bytes("dvb.ts", tables.bytes.freeze(), None).unwrap();
        assert_eq!(session.tracks.len(), 1);
        assert_eq!(session.tracks[0].kind, TrackKind::Audio);
        assert_eq!(session.tracks[0].codec, codecs::EAC3);
        assert_eq!(
            session.track_capabilities(TrackId(0)).unwrap().reason,
            Some(TrackCapabilityReason::UnsupportedElementaryStream {
                stream_type: stream_type::PES_PRIVATE_DATA
            })
        );
        assert!(session.frames.is_empty());
    }

    #[test]
    fn conflicting_pmt_cannot_replace_the_previous_selection() {
        let mut tables = Tables::default();
        tables.pat(0, PMT);
        let a = (VIDEO, stream_type::AVC);
        tables.pmt(PMT, 0, true, &[a, a]);
        tables.pmt(PMT, 0, true, &[a]);
        let before = tables.bytes.split().freeze();
        let mut engine = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
        engine.push_bytes(&before, &mut Vec::new()).unwrap();
        let original = engine.stream_info().unwrap().clone();
        tables.pmt(PMT, 1, true, &[a, (VIDEO, stream_type::AAC_ADTS)]);
        let error = engine
            .push_bytes(&tables.bytes, &mut Vec::new())
            .unwrap_err();
        assert!(matches!(
            error,
            MpegTsAdapterError::ConflictingElementaryPid {
                program: 1,
                pid: VIDEO
            }
        ));
        assert_eq!(engine.stream_info(), Some(&original));
    }
}

#[test]
fn vvc_ts_preserves_every_au_pes_and_nal_fragment_for_all_packet_strides() {
    use analyzer_inputs::{
        TrackCapabilityReason, codecs,
        ingest::{elementary::assemblies, mpegts::vvc_source},
        record_preview_compatible,
    };
    use mpegts_formats::{PesHeader, TS_204_PACKET_LEN, Ts204Packet};
    use vvc_fixture::*;

    let raw = crossing();
    for stride in [TS_PACKET_LEN, M2TS_PACKET_LEN, TS_204_PACKET_LEN] {
        let mut wire = BytesMut::new();
        for (i, bytes) in raw.as_chunks::<TS_PACKET_LEN>().0.iter().enumerate() {
            let packet = TsPacket::decode_exact(Bytes::copy_from_slice(bytes)).unwrap();
            match stride {
                M2TS_PACKET_LEN => M2tsPacket {
                    copy_permission_indicator: 0,
                    arrival_time_stamp: i as u32 * 1000,
                    packet,
                }
                .encode(&mut ByteWriter::new(&mut wire))
                .unwrap(),
                TS_204_PACKET_LEN => Ts204Packet { packet }
                    .encode(&mut ByteWriter::new(&mut wire))
                    .unwrap(),
                _ => wire.extend_from_slice(bytes),
            }
        }
        let s = Inputs::from_bytes("crossing.ts", wire.freeze(), None).unwrap();
        let track = &s.tracks[0];
        assert_eq!(track.codec, codecs::VVC);
        assert_eq!(track.width.zip(track.height), Some((128, 96)));
        assert_eq!(
            track.source_track_id,
            Some(mpegts_adapter::DEFAULT_VIDEO_PID.into())
        );
        assert_eq!(s.indexed_samples(track.id), 3);
        assert_eq!(s.packets.len(), raw.len() / TS_PACKET_LEN);
        assert_eq!(s.frames.len(), 4);
        let caps = s.track_capabilities(track.id).unwrap();
        assert!(caps.discovered && caps.demux_supported && caps.indexed && caps.syntax_inspectable);
        assert!(!caps.preview_compatible);
        assert_eq!(
            caps.reason,
            Some(TrackCapabilityReason::NoPreviewDecoder { codec: codecs::VVC })
        );
        let cfg = &s.frames[0];
        assert!(cfg.payload_range.is_empty());
        assert_eq!(cfg.kind, FrameKind::Config);
        let first = &s.frames[1];
        let second = &s.frames[2];
        let third = &s.frames[3];
        let au = vvc_source(&s, first.id).unwrap();
        let b = vvc_source(&s, second.id).unwrap();
        assert_eq!(first.kind, FrameKind::VideoKey);
        assert_eq!(second.kind, FrameKind::VideoDelta);
        assert_eq!(first.cts_ms, 10);
        assert_eq!(second.cts_ms, -5);
        assert_eq!((au.pts_ticks_rel, au.dts_ticks_rel), (900, 0));
        assert_eq!((b.pts_ticks_rel, b.dts_ticks_rel), (3900, 4350));
        assert_eq!(s.decode_time_us(first.id), Some(0));
        assert_eq!(s.frame_time(first.id).unwrap().ticks, BASE);
        assert_eq!(s.frame_time(second.id).unwrap().elapsed_ticks, 3900);
        assert_eq!(au.pes[0].header.ranges.len(), 2);
        assert_eq!(au.pes[0].au_range, 0..CUT);
        assert_eq!(au.pes[1].au_range, CUT..FIRST_END);
        assert_eq!(au.pes[1].pes_range, 0..FIRST_END - CUT);
        assert_eq!(b.pes[0].pes_range, FIRST_END - CUT..SECOND_END - CUT);
        assert_eq!(au.pes[1].header.ranges, b.pes[0].header.ranges);
        assert_eq!(vvc_source(&s, third.id).unwrap().pes[0].dts, None);
        assert_eq!(s.packets[2].frame_id, Some(first.id));
        assert!(s.packets[3].all_frame_ids().next().is_none());
        let shared = s.packet(au.pes[1].header.packet.unwrap()).unwrap();
        assert!(shared.all_frame_ids().any(|id| id == first.id));
        assert!(shared.all_frame_ids().any(|id| id == second.id));
        let hinted = s.resolve_lineage_for(EntityAnchor::Packet(shared.id), Some(first.id));
        assert_eq!(hinted.slots[1].active_idx, 1);
        let hinted = s.resolve_lineage_for(EntityAnchor::Packet(shared.id), Some(second.id));
        assert_eq!(hinted.slots[1].active_idx, 0);

        for (f, raw_au) in [
            (first, &VTM[..FIRST_END]),
            (second, &VTM[FIRST_END..SECOND_END]),
            (third, &VTM[SECOND_END..]),
        ] {
            let source = vvc_source(&s, f.id).unwrap();
            assert!(!record_preview_compatible(&s, f));
            assert_eq!(s.sample_binding(f).configuration, Some(cfg.id));
            assert_eq!(s.sample_bytes(f, raw_au.len()).unwrap().as_ref(), raw_au);
            assert!(s.sample_bytes(f, raw_au.len() - 1).is_err());
            assert!(
                s.frame_spans(f.id)
                    .map(|span| span.range)
                    .eq(s.sample_ranges(f).iter().cloned())
            );
            let stack = s.resolve_lineage(EntityAnchor::Frame(f.id));
            assert!(stack.slots.iter().map(|slot| slot.role).eq([
                LayerRole::Transport,
                LayerRole::Container,
                LayerRole::Frame,
                LayerRole::CodecUnit,
            ]));
            let view = inspect_lineage_node(&s, stack.slots[2].active_node().unwrap()).unwrap();
            assert_eq!(view.target, targets::ANNEX_B);
            assert!(view.error_message.is_none(), "{:?}", view.error_message);
            assert_eq!(view.raw_bytes.as_ref(), raw_au);
            assert_eq!(stack.slots[1].siblings.len(), source.pes.len());
            for (part, node) in source.pes.iter().zip(&stack.slots[1].siblings) {
                let view = inspect_lineage_node(&s, node).unwrap();
                assert!(view.error_message.is_none(), "{:?}", view.error_message);
                assert_eq!(view.target, targets::MPEGTS_PES_HEADER);
                assert_eq!(
                    view.tree.find_by_path("pts").unwrap().span.byte_range(),
                    9..14
                );
                let header = PesHeader::decode_exact(view.raw_bytes).unwrap();
                assert_eq!(header.pts.map(|v| v.get()), part.pts);
                assert_eq!(header.dts.map(|v| v.get()), part.dts);
                let sub = s.sub_unit(node.sub_unit_id.unwrap()).unwrap();
                assert_eq!(s.unit_ranges(sub), part.header.ranges);
                let nested = s.resolve_lineage(EntityAnchor::SubUnit(sub.id));
                assert_eq!(
                    nested.active_node().unwrap().target,
                    targets::MPEGTS_PES_HEADER
                );
                if part.dts.is_some() {
                    assert_eq!(
                        view.tree.find_by_path("dts").unwrap().span.byte_range(),
                        14..19
                    );
                }
            }
            assert_eq!(stack.slots[3].siblings.len(), source.nals.len());
            for (nal, node) in source.nals.iter().zip(&stack.slots[3].siblings) {
                let sub = s.sub_unit(node.sub_unit_id.unwrap()).unwrap();
                let nested = s.resolve_lineage(EntityAnchor::SubUnit(sub.id));
                let view = inspect_lineage_node(&s, nested.active_node().unwrap()).unwrap();
                assert_eq!(view.target, targets::VVC_NALU);
                assert!(view.error_message.is_none(), "{:?}", view.error_message);
                assert_eq!(view.raw_bytes.as_ref(), &raw_au[nal.nal_range.clone()]);
                assert_eq!(
                    view.tree
                        .find_by_path("nal_unit_type")
                        .unwrap()
                        .span
                        .byte_range(),
                    1..2
                );
                assert_eq!(
                    s.source
                        .gather_bytes(s.unit_ranges(sub), raw_au.len())
                        .unwrap(),
                    view.raw_bytes
                );
            }
        }
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 3);
        let idr = &s.sub_units[index.frames()[0].coded.start];
        let parts = s.unit_ranges(idr);
        assert_eq!(parts.len(), 2);
        assert_eq!(
            s.source.gather_bytes(parts, 116).unwrap().as_ref(),
            &VTM[190..306]
        );
        let action = s.presentation().action_for_unit(idr.id).unwrap();
        assert!(
            s.action_spans(action.id)
                .map(|span| span.range)
                .eq(parts.iter().cloned())
        );
    }
}

#[test]
fn vvc_ts_redundant_aud_and_sets_stay_physical_but_bind_only_the_selected_sets() {
    use analyzer_inputs::ingest::{elementary::assemblies, mpegts::vvc_source};
    use vvc_fixture::*;
    let mut outer = VTM[..144].to_vec();
    outer[6] = 0xa8;
    let raw = [&[0, 0][..], &outer, &VTM[..FIRST_END], &[0, 0, 0]].concat();
    let ts = transport(
        mpegts_formats::stream_type::VVC,
        &[(&raw[..60], Some(BASE), None), (&raw[60..], None, None)],
    );
    let s = Inputs::from_bytes("redundant.ts", ts.into(), None).unwrap();
    let picture = &assemblies(&s).unwrap().frames()[0];
    let frame = s.frame(picture.record).unwrap();
    let au = vvc_source(&s, frame.id).unwrap();
    assert_eq!(s.sample_bytes(frame, raw.len()).unwrap().as_ref(), &raw);
    assert_eq!(picture.group.len(), 10);
    assert!(au.nals[..3].iter().all(|nal| nal.unit_index.is_none()));
    assert!(
        au.nals[3..]
            .iter()
            .map(|n| n.unit_index)
            .eq((0..7).map(Some))
    );
    assert_eq!(au.nals[0].packet.start, 2);
    assert_eq!(au.nals[9].packet.end, raw.len());
    assert_eq!(au.nals[9].nal_range.end, raw.len() - 3);
    let duplicate = &s.sub_units[picture.group.start + 1];
    let active = &s.sub_units[picture.group.start + 4];
    assert_ne!(s.unit_ranges(duplicate), s.unit_ranges(active));
    assert_eq!(s.unit_ranges(duplicate).len(), 2);
    // The synthetic track configuration has no wire bytes. Follow the
    // picture's actual binding to its in-band parameter declarations.
    let graph = s.presentation();
    let action = graph
        .action_for_unit(s.sub_units[picture.coded.start].id)
        .unwrap();
    let config = graph.configuration(action.configuration.unwrap()).unwrap();
    assert_eq!(config.units[0], active.id);
    assert!(!config.units.contains(&duplicate.id));
    let config_stack = s.resolve_lineage(EntityAnchor::TrackConfig(frame.track_id));
    assert_eq!(
        config_stack.active_node().unwrap().sub_unit_id,
        Some(active.id)
    );
}

#[test]
fn vvc_temporal_subset_and_missing_au_time_are_never_delivered_as_standalone_video() {
    use mpegts_formats::stream_type;
    use vvc_fixture::*;
    for (kind, data, pts) in [
        (
            stream_type::VVC_TEMPORAL_SUBSET,
            &VTM[..FIRST_END],
            Some(BASE),
        ),
        (stream_type::VVC, &VTM[..SECOND_END], Some(BASE)),
        (stream_type::VVC, &VTM[..FIRST_END], None),
    ] {
        let raw = transport(kind, &[(data, pts, None)]);
        let error = Inputs::from_bytes("unsupported.ts", raw.into(), None).unwrap_err();
        assert!(
            matches!(error, analyzer_inputs::AnalyzerError::Container(_)),
            "{error:?}"
        );
        assert!(std::error::Error::source(&error).is_some());
    }
}

#[test]
fn vvc_ts_keeps_wrapped_wire_ticks_distinct_from_elapsed_pts() {
    use mpegts_formats::{TIMESTAMP_33_MAX, stream_type};
    use vvc_fixture::*;
    let first = TIMESTAMP_33_MAX - 1_999;
    let raw = transport(
        stream_type::VVC,
        &[
            (&VTM[..FIRST_END], Some(first), None),
            (&VTM[FIRST_END..SECOND_END], Some(1_000), None),
        ],
    );
    let s = Inputs::from_bytes("wrap.ts", raw.into(), None).unwrap();
    let pts: Vec<_> = s
        .frames
        .iter()
        .filter(|frame| frame.kind != FrameKind::Config)
        .map(|f| {
            let time = s.frame_time(f.id).unwrap();
            (time.ticks, time.elapsed_ticks, time.denominator)
        })
        .collect();
    assert_eq!(pts, [(first, 0, 90_000), (1_000, 3_000, 90_000)]);
}

#[test]
fn vvc_epoch_tracks_video_recovery_without_losing_parameter_sources_or_marking_the_idr_damaged() {
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
    use vvc_fixture::*;
    for (raw, epoch) in [
        (unrelated_pmt_gap(), 0),
        (unrelated_audio_gap(), 0),
        (recovered(), 1),
    ] {
        let session = Inputs::from_bytes("cc.ts", raw.into(), None).unwrap();
        let pictures = assemblies(&session).unwrap().frames();
        assert_eq!(pictures.len(), 3);
        let params = |picture: &analyzer_inputs::ingest::elementary::FrameAssembly| {
            let FrameSyntax::Vvc { parameters, .. } = &picture.syntax else {
                panic!()
            };
            parameters.clone().unwrap()
        };
        let active = params(&pictures[0]);
        for picture in pictures {
            let frame = session.frame(picture.record).unwrap();
            assert_eq!(params(picture), active);
            assert_eq!(session.sample_binding(frame).discontinuity, Some(epoch));
            assert!(!frame.is_corrupted && !frame.is_error_propagated);
        }
        let key = session.frame(pictures[0].record).unwrap();
        assert_eq!(key.kind, FrameKind::VideoKey);
        assert_eq!(
            session.sample_bytes(key, FIRST_END).unwrap().as_ref(),
            &VTM[..FIRST_END]
        );
        assert_eq!(
            session.frame_time(key.id).unwrap().ticks,
            BASE + epoch * 3_000
        );
    }
}
