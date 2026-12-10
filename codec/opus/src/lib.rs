//! Normative Zero-I/O Opus codec structures built on [`wire_codec`]:
//! - **RFC 6716 §3.1**: Table of Contents (`TOC`) byte ([`toc::OpusToc`], [`toc::OpusTocConfig`], [`toc::OpusChannelMode`], [`toc::OpusMode`], [`toc::OpusBandwidth`], [`toc::OpusFrameDuration`])
//! - **RFC 6716 §3.2 & §4.2.3**: Packet framing ([`packet::OpusFramePacking`] `Codes 0..=3`, CBR/VBR, 2-byte frame length coding, padding, 120 ms bound, zero-copy [`packet::OpusPacket`], O(1) [`packet::OpusPacketSummary`], SILK LBRR In-Band FEC & DTX detection)
//! - **RFC 7845 §5.1 & RFC 8486**: Identification Header ([`head::OpusHead`], [`head::OpusHeadVersion`], [`head::Q7_8Db`], [`head::OpusChannelMapping`], [`head::VorbisSurroundLayout`], [`head::AmbisonicsLayout`])
//! - **RFC 7845 §5.2**: Comment Header ([`tags::OpusTags`], [`tags::OpusCommentTag`], R128 gain tags)
//! - **Opus in ISO BMFF §4.3.2**: `dOps` [`dops::OpusSpecificBox`]

pub mod dops;
pub mod errors;
pub mod head;
pub mod packet;
pub mod tags;
pub mod toc;

/// Canonical Opus internal & RTP clock rate (`48_000` Hz, RFC 6716 / RFC 7587).
pub const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU8;

    use tokio_util::bytes::{Bytes, BytesMut};
    use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode, WireInspect};

    use crate::{
        dops::{DopsVersion, OpusSpecificBox},
        errors::OpusCodecError,
        head::{
            AmbisonicsLayout, ChannelMapEntry, DEFAULT_OPUS_PRE_SKIP, OpusChannelMapping, OpusHead,
            OpusHeadVersion, Q7_8Db, VorbisSpeaker, VorbisSurroundLayout,
        },
        packet::{
            MAX_CODED_FRAME_LEN, OpusFramePacking, OpusPacket, OpusPacketSummary,
            read_frame_length, write_frame_length,
        },
        tags::OpusTags,
        toc::{
            OpusBandwidth, OpusChannelMode, OpusFrameCountCode, OpusFrameDuration, OpusMode,
            OpusToc, OpusTocConfig,
        },
    };

    #[test]
    fn test_toc_all_32_configs_and_256_bytes_roundtrip() {
        for raw in 0u8..=255 {
            let toc = OpusToc::from(raw);
            assert_eq!(u8::from(toc), raw);
            let params: (OpusMode, OpusBandwidth, OpusFrameDuration) = toc.config.into();
            assert_eq!(OpusTocConfig::try_from(params).unwrap(), toc.config);
            assert_eq!(u8::from(toc.config), raw >> 3);
            let rebuilt = OpusToc::from_parameters(
                toc.mode(),
                toc.bandwidth(),
                toc.frame_duration(),
                toc.channel_mode,
                toc.frame_count_code,
            )
            .unwrap();
            assert_eq!(rebuilt, toc);
        }

        for code in 0u8..=3 {
            let fc = OpusFrameCountCode::try_from(code).unwrap();
            assert_eq!(u8::from(fc), code);
        }
        assert!(matches!(
            OpusFrameCountCode::try_from(4),
            Err(OpusCodecError::InvalidFrameCountCode(4))
        ));

        for raw in 0u8..=255 {
            let entry = ChannelMapEntry::from(raw);
            assert_eq!(u8::from(entry), raw);
        }

        assert!(matches!(
            OpusTocConfig::try_from_index(32),
            Err(OpusCodecError::InvalidTocConfigIndex(32))
        ));
        assert!(matches!(
            OpusToc::from_parameters(
                OpusMode::CeltOnly,
                OpusBandwidth::Mediumband,
                OpusFrameDuration::Ms20,
                OpusChannelMode::Stereo,
                OpusFrameCountCode::SingleFrame
            ),
            Err(OpusCodecError::UnsupportedTocConfiguration { .. })
        ));
    }

    #[test]
    fn test_rfc6716_two_byte_frame_length_coding_all_values() {
        for len in 0..=MAX_CODED_FRAME_LEN {
            let mut buf = BytesMut::with_capacity(2);
            write_frame_length(&mut ByteWriter::new(&mut buf), len).unwrap();
            assert_eq!(buf.len(), if len < 252 { 1 } else { 2 });
            let decoded = read_frame_length(&mut ByteReader::from_slice(&buf)).unwrap();
            assert_eq!(decoded, len);
        }
        let mut buf = BytesMut::new();
        assert!(matches!(
            write_frame_length(&mut ByteWriter::new(&mut buf), MAX_CODED_FRAME_LEN + 1),
            Err(OpusCodecError::FrameLengthTooLarge(1276))
        ));
    }

    #[test]
    fn test_opus_packet_codes_0_1_2_3_cbr_vbr_padding_and_zero_copy() {
        // Code 0: Single 20ms Fullband CELT stereo frame (config=31, s=1, c=0 -> 0xFC)
        let p0 = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![Bytes::from_static(b"CELT_FRAME_0")],
        )
        .unwrap();
        let b0 = p0.encode_to_bytes().unwrap();
        assert_eq!(b0[0], 0xFC);
        let summary0 = OpusPacketSummary::inspect(&b0).unwrap();
        assert_eq!(summary0.frame_count.get(), 1);
        assert_eq!(summary0.total_samples_48k(), 960);

        let d0 = OpusPacket::decode_from_bytes(b0.clone()).unwrap();
        assert_eq!(d0, p0);
        assert_eq!(d0.frames[0].as_ptr(), unsafe { b0.as_ptr().add(1) });

        // Code 0 DTX (1-byte TOC-only packet)
        let dtx = OpusPacket::decode_from_slice(&[0xFC]).unwrap();
        assert!(dtx.is_dtx());
        assert_eq!(dtx.total_samples_48k(), 960);

        // Code 1: Two equal-sized frames (2 * 20ms = 40ms = 1920 samples)
        let p1 = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![Bytes::from_static(b"AAAA"), Bytes::from_static(b"BBBB")],
        )
        .unwrap();
        assert_eq!(p1.packing, OpusFramePacking::TwoEqualFrames);
        let b1 = p1.encode_to_bytes().unwrap();
        assert_eq!(OpusPacket::decode_from_bytes(b1).unwrap(), p1);

        // Code 1 [R1] violation: odd remaining bytes must fail
        assert!(matches!(
            OpusPacket::decode_from_slice(&[0xFD, 1, 2, 3]),
            Err(OpusCodecError::OddCode1PayloadLength(3))
        ));

        // Code 2: Two differently-sized frames (first frame 300 bytes -> 2-byte length coding)
        let f_300 = Bytes::from(vec![0x55; 300]);
        let f_40 = Bytes::from(vec![0xAA; 40]);
        let p2 = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![f_300, f_40],
        )
        .unwrap();
        assert_eq!(p2.packing, OpusFramePacking::TwoVariableFrames);
        let b2 = p2.encode_to_bytes().unwrap();
        assert_eq!(OpusPacket::decode_from_bytes(b2).unwrap(), p2);

        // Code 3 CBR with multi-byte padding (3 frames of 12 bytes + 300 bytes padding data)
        let p3_cbr = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![
                Bytes::from_static(b"111111111111"),
                Bytes::from_static(b"222222222222"),
                Bytes::from_static(b"333333333333"),
            ],
        )
        .unwrap()
        .with_padding_data_len(300);
        let b3_cbr = p3_cbr.encode_to_bytes().unwrap();
        let s3_cbr = OpusPacketSummary::inspect(&b3_cbr).unwrap();
        assert_eq!(s3_cbr.frame_count.get(), 3);
        assert!(!s3_cbr.is_vbr());
        assert!(s3_cbr.has_padding());
        assert_eq!(OpusPacket::decode_from_bytes(b3_cbr).unwrap(), p3_cbr);

        // Code 3 VBR preserves `vbr = true` even when all frames happen to have identical size!
        let p3_vbr_equal = OpusPacket::with_packing(
            OpusTocConfig::HybridFb10Ms,
            OpusChannelMode::Stereo,
            OpusFramePacking::ArbitraryFrames {
                vbr: true,
                padding_data_len: Some(0),
            },
            vec![Bytes::from_static(b"ABCD"), Bytes::from_static(b"EFGH")],
        )
        .unwrap();
        let b3_vbr_eq = p3_vbr_equal.encode_to_bytes().unwrap();
        assert_eq!(
            OpusPacket::decode_from_bytes(b3_vbr_eq).unwrap(),
            p3_vbr_equal
        );

        // RFC 6716 [R5]: > 120ms (3 * 60ms = 180ms = 8640 samples) must be rejected!
        assert!(matches!(
            OpusPacket::from_frames(
                OpusTocConfig::SilkWb60Ms,
                OpusChannelMode::Mono,
                vec![
                    Bytes::from_static(b"1"),
                    Bytes::from_static(b"2"),
                    Bytes::from_static(b"3")
                ],
            ),
            Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: 8640
            })
        ));
    }

    #[test]
    fn test_silk_lbrr_inband_fec_detection() {
        let pkt_with_fec = OpusPacket::from_frames(
            OpusTocConfig::SilkWb20Ms,
            OpusChannelMode::Mono,
            vec![Bytes::from_static(&[0b1100_0000])],
        )
        .unwrap();
        assert!(pkt_with_fec.has_inband_fec());

        let pkt_without_fec = OpusPacket::from_frames(
            OpusTocConfig::SilkWb20Ms,
            OpusChannelMode::Mono,
            vec![Bytes::from_static(&[0b1000_0000])],
        )
        .unwrap();
        assert!(!pkt_without_fec.has_inband_fec());

        let pkt_celt = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![Bytes::from_static(&[0xFF, 0xFF])],
        )
        .unwrap();
        assert!(!pkt_celt.has_inband_fec());
    }

    #[test]
    fn test_rfc7845_opus_head_rfc8486_ambisonics_dops_and_opus_tags() {
        // 1. Stereo Family 0 OpusHead + Q7_8Db + dOps roundtrip
        let mut head = OpusHead::stereo_48k(DEFAULT_OPUS_PRE_SKIP);
        head.output_gain = Q7_8Db::try_from_db(-1.0).unwrap();
        assert_eq!(head.output_gain.raw(), -256);
        let encoded = head.encode_to_bytes().unwrap();
        assert_eq!(encoded.len(), 19);
        assert_eq!(OpusHead::decode_from_bytes(encoded).unwrap(), head);

        let dops = OpusSpecificBox::from(&head);
        let dops_bytes = dops.encode_to_bytes().unwrap();
        assert_eq!(dops_bytes.len(), 11);
        let decoded_dops = OpusSpecificBox::decode_from_bytes(dops_bytes).unwrap();
        assert_eq!(decoded_dops, dops);
        assert_eq!(OpusHead::from(&decoded_dops), head);

        // 2. 5.1 Surround Family 1 Vorbis layout + speaker table
        let surround = OpusHead::with_channels_and_sample_rate(6, 48_000, 312).unwrap();
        assert!(matches!(
            surround.channel_mapping,
            OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::Surround5_1,
                ..
            }
        ));
        assert_eq!(
            VorbisSurroundLayout::Surround5_1.speakers().last(),
            Some(&VorbisSpeaker::Lfe)
        );
        let sur_bytes = surround.encode_to_bytes().unwrap();
        assert_eq!(OpusHead::decode_from_bytes(sur_bytes).unwrap(), surround);

        // 3. RFC 8486 First-Order Ambisonics (FOA, order=1 -> 4 ACN channels) Family 2 & Family 3
        let foa_layout = AmbisonicsLayout {
            order: 1,
            non_diegetic_stereo: false,
        };
        let foa_head_f2 = OpusHead {
            version: OpusHeadVersion::V1,
            output_channel_count: NonZeroU8::new(4).unwrap(),
            pre_skip: 312,
            input_sample_rate: Some(OpusHead::SAMPLE_RATE_48K),
            output_gain: Q7_8Db::UNITY,
            channel_mapping: OpusChannelMapping::Family2Ambisonics {
                layout: foa_layout,
                stream_count: NonZeroU8::new(2).unwrap(),
                coupled_count: 2,
                mapping: vec![
                    ChannelMapEntry::DecodedChannel(0),
                    ChannelMapEntry::DecodedChannel(1),
                    ChannelMapEntry::DecodedChannel(2),
                    ChannelMapEntry::Silence,
                ],
            },
        };
        let f2_bytes = foa_head_f2.encode_to_bytes().unwrap();
        let f2_report = OpusHead::inspect_bytes(f2_bytes.clone());
        assert!(f2_report.is_ok(), "tree:\n{}", f2_report.tree);
        assert_eq!(
            f2_report
                .tree
                .find_by_path("magic_signature")
                .unwrap()
                .role(),
            wire_codec::FieldRole::Transient
        );
        assert_eq!(
            f2_report
                .tree
                .find_by_path("output_gain")
                .unwrap()
                .meaning
                .as_deref(),
            Some("0.00 dB")
        );
        assert_eq!(OpusHead::decode_from_bytes(f2_bytes).unwrap(), foa_head_f2);

        // Family 3 Projection Ambisonics: C=4, N=2, M=2 => N+M=4 => 4*4 = 16 S16LE Q15 matrix entries
        let foa_head_f3 = OpusHead {
            version: OpusHeadVersion::V1,
            output_channel_count: NonZeroU8::new(4).unwrap(),
            pre_skip: 312,
            input_sample_rate: None,
            output_gain: Q7_8Db::UNITY,
            channel_mapping: OpusChannelMapping::Family3ProjectionAmbisonics {
                layout: foa_layout,
                stream_count: NonZeroU8::new(2).unwrap(),
                coupled_count: 2,
                demixing_matrix_q15: (0..16).map(|i| (i * 1024) as i16).collect(),
            },
        };
        let f3_bytes = foa_head_f3.encode_to_bytes().unwrap();
        assert_eq!(f3_bytes.len(), 19 + 2 + 16 * 2);
        assert_eq!(OpusHead::decode_from_bytes(f3_bytes).unwrap(), foa_head_f3);

        // 4. Reject invalid OpusHead & dOps versions
        assert!(matches!(
            OpusHeadVersion::try_from_byte(0x10),
            Err(OpusCodecError::UnsupportedVersion(0x10))
        ));
        assert!(matches!(
            DopsVersion::try_from_byte(1),
            Err(OpusCodecError::UnsupportedVersion(1))
        ));

        // 5. OpusTags structured FIELD=VALUE & RFC 7845 §5.2.1 R128 Q7.8 gain tags
        let tags = OpusTags::new("yams/0.1.0")
            .try_with_comment("TITLE", "Live Opus Stream")
            .unwrap()
            .with_r128_track_gain(Q7_8Db::from_raw(-512))
            .with_r128_album_gain(Q7_8Db::from_raw(128));
        let tags_bytes = tags.encode_to_bytes().unwrap();
        assert_eq!(tags_bytes.len(), tags.encoded_len());
        let decoded_tags = OpusTags::decode_from_bytes(tags_bytes).unwrap();
        assert_eq!(decoded_tags, tags);
        assert_eq!(decoded_tags.get("title"), Some("Live Opus Stream"));
        assert_eq!(
            decoded_tags.r128_track_gain().unwrap(),
            Some(Q7_8Db::from_raw(-512))
        );
        assert_eq!(
            decoded_tags.r128_album_gain().unwrap(),
            Some(Q7_8Db::from_raw(128))
        );
    }
}
