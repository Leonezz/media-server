//! Normative Zero-I/O Opus codec structures built on [`wire_codec`]:
//! - **RFC 6716 §3.1**: Table of Contents (`TOC`) byte ([`toc::OpusToc`], [`toc::OpusMode`], [`toc::OpusBandwidth`], [`toc::OpusFrameDuration`])
//! - **RFC 6716 §3.2 & §4.2.3**: Packet framing (`Codes 0..=3`, CBR/VBR, 2-byte frame length coding, padding, 120 ms bound, zero-copy [`packet::OpusPacket`], O(1) [`packet::OpusPacketSummary`], SILK LBRR In-Band FEC & DTX detection)
//! - **RFC 7845 §5.1**: Identification Header ([`head::OpusHead`], [`head::OpusChannelMapping`])
//! - **RFC 7845 §5.2**: Comment Header ([`tags::OpusTags`])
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
    use tokio_util::bytes::{Bytes, BytesMut};
    use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

    use crate::{
        dops::OpusSpecificBox,
        errors::OpusCodecError,
        head::{DEFAULT_OPUS_PRE_SKIP, OpusChannelMapping, OpusHead},
        packet::{
            MAX_CODED_FRAME_LEN, OpusPacket, OpusPacketSummary, read_frame_length,
            write_frame_length,
        },
        tags::OpusTags,
        toc::{OpusBandwidth, OpusFrameCountCode, OpusFrameDuration, OpusMode, OpusToc},
    };

    #[test]
    fn test_toc_all_32_configs_and_256_bytes_roundtrip() {
        for raw in 0u8..=255 {
            let toc = OpusToc::from_byte(raw);
            assert_eq!(toc.to_byte(), raw);
            let rebuilt = OpusToc::from_parameters(
                toc.mode,
                toc.bandwidth,
                toc.frame_duration,
                toc.stereo,
                toc.frame_count_code,
            )
            .unwrap();
            assert_eq!(rebuilt, toc);
        }

        // CELT-only does not support Mediumband or 40ms/60ms frames
        assert!(matches!(
            OpusToc::from_parameters(
                OpusMode::CeltOnly,
                OpusBandwidth::Mediumband,
                OpusFrameDuration::Ms20,
                true,
                OpusFrameCountCode::SingleFrame
            ),
            Err(OpusCodecError::UnsupportedTocConfiguration { .. })
        ));
        assert!(matches!(
            OpusToc::from_parameters(
                OpusMode::Hybrid,
                OpusBandwidth::Fullband,
                OpusFrameDuration::Ms40,
                false,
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
            if len < 252 {
                assert_eq!(buf.len(), 1);
            } else {
                assert_eq!(buf.len(), 2);
            }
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
        let toc_fb20 = OpusToc::from_byte(0xFC);
        assert_eq!(toc_fb20.mode, OpusMode::CeltOnly);
        assert_eq!(toc_fb20.bandwidth, OpusBandwidth::Fullband);
        assert_eq!(toc_fb20.frame_duration, OpusFrameDuration::Ms20);
        assert!(toc_fb20.stereo);

        let p0 =
            OpusPacket::new(toc_fb20, vec![Bytes::from_static(b"CELT_FRAME_0")], None).unwrap();
        let b0 = p0.encode_to_bytes().unwrap();
        assert_eq!(b0[0], 0xFC);
        let summary0 = OpusPacketSummary::inspect(&b0).unwrap();
        assert_eq!(summary0.frame_count, 1);
        assert_eq!(summary0.total_samples_48k(), 960);

        let d0 = OpusPacket::decode_from_bytes(b0.clone()).unwrap();
        assert_eq!(d0, p0);
        // Verify zero-copy pointer identity into `b0`
        assert_eq!(d0.frames[0].as_ptr(), unsafe { b0.as_ptr().add(1) });

        // Code 0 DTX (1-byte TOC-only packet)
        let dtx = OpusPacket::decode_from_slice(&[0xFC]).unwrap();
        assert!(dtx.is_dtx());
        assert_eq!(dtx.total_samples_48k(), 960);

        // Code 1: Two equal-sized frames (2 * 20ms = 40ms = 1920 samples)
        let p1 = OpusPacket::new(
            toc_fb20,
            vec![Bytes::from_static(b"AAAA"), Bytes::from_static(b"BBBB")],
            None,
        )
        .unwrap();
        let b1 = p1.encode_to_bytes().unwrap();
        assert_eq!(
            OpusToc::from_byte(b1[0]).frame_count_code,
            OpusFrameCountCode::TwoEqualFrames
        );
        let d1 = OpusPacket::decode_from_bytes(b1).unwrap();
        assert_eq!(d1.frames, p1.frames);
        assert_eq!(d1.total_samples_48k(), 1920);

        // Code 1 [R1] violation: odd remaining bytes must fail
        assert!(matches!(
            OpusPacket::decode_from_slice(&[0xFD, 1, 2, 3]),
            Err(OpusCodecError::OddCode1PayloadLength(3))
        ));

        // Code 2: Two differently-sized frames (first frame 300 bytes -> 2-byte length coding!)
        let f_300 = Bytes::from(vec![0x55; 300]);
        let f_40 = Bytes::from(vec![0xAA; 40]);
        let p2 = OpusPacket::new(toc_fb20, vec![f_300.clone(), f_40.clone()], None).unwrap();
        let b2 = p2.encode_to_bytes().unwrap();
        assert_eq!(
            OpusToc::from_byte(b2[0]).frame_count_code,
            OpusFrameCountCode::TwoDifferentFrames
        );
        let d2 = OpusPacket::decode_from_bytes(b2).unwrap();
        assert_eq!(d2.frames, vec![f_300, f_40]);

        // Code 3 CBR with multi-byte padding (3 frames of 12 bytes + 300 bytes padding data)
        let p3_cbr = OpusPacket::new(
            toc_fb20,
            vec![
                Bytes::from_static(b"111111111111"),
                Bytes::from_static(b"222222222222"),
                Bytes::from_static(b"333333333333"),
            ],
            Some(300),
        )
        .unwrap();
        let b3_cbr = p3_cbr.encode_to_bytes().unwrap();
        let s3_cbr = OpusPacketSummary::inspect(&b3_cbr).unwrap();
        assert_eq!(s3_cbr.frame_count, 3);
        assert!(!s3_cbr.is_vbr);
        assert!(s3_cbr.has_padding);
        assert_eq!(s3_cbr.total_samples_48k(), 2880);
        assert_eq!(OpusPacket::decode_from_bytes(b3_cbr).unwrap(), p3_cbr);

        // Code 3 VBR (4 frames of varying lengths)
        let p3_vbr = OpusPacket::new(
            OpusToc::from_parameters(
                OpusMode::Hybrid,
                OpusBandwidth::Fullband,
                OpusFrameDuration::Ms10,
                true,
                OpusFrameCountCode::ArbitraryFrames,
            )
            .unwrap(),
            vec![
                Bytes::from_static(b"A"),
                Bytes::from(vec![0x77; 260]),
                Bytes::new(),
                Bytes::from_static(b"LAST_FRAME"),
            ],
            Some(0),
        )
        .unwrap();
        let b3_vbr = p3_vbr.encode_to_bytes().unwrap();
        let d3_vbr = OpusPacket::decode_from_bytes(b3_vbr).unwrap();
        assert_eq!(d3_vbr, p3_vbr);

        // RFC 6716 [R5]: > 120ms (e.g. 3 * 60ms = 180ms = 8640 samples) must be rejected!
        let toc_silk60 = OpusToc::from_parameters(
            OpusMode::SilkOnly,
            OpusBandwidth::Wideband,
            OpusFrameDuration::Ms60,
            false,
            OpusFrameCountCode::ArbitraryFrames,
        )
        .unwrap();
        assert!(matches!(
            OpusPacket::new(
                toc_silk60,
                vec![
                    Bytes::from_static(b"1"),
                    Bytes::from_static(b"2"),
                    Bytes::from_static(b"3")
                ],
                None,
            ),
            Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: 8640
            })
        ));
    }

    #[test]
    fn test_silk_lbrr_inband_fec_detection() {
        // SILK 20ms mono (`config = 9`, `s = 0`, `c = 0`): 1 VAD bit (MSB bit 7) + 1 LBRR bit (bit 6)
        let toc_silk20_mono = OpusToc::from_parameters(
            OpusMode::SilkOnly,
            OpusBandwidth::Wideband,
            OpusFrameDuration::Ms20,
            false,
            OpusFrameCountCode::SingleFrame,
        )
        .unwrap();

        let pkt_with_fec = OpusPacket::new(
            toc_silk20_mono,
            vec![Bytes::from_static(&[0b1100_0000])],
            None,
        )
        .unwrap();
        assert!(pkt_with_fec.has_inband_fec());

        let pkt_without_fec = OpusPacket::new(
            toc_silk20_mono,
            vec![Bytes::from_static(&[0b1000_0000])],
            None,
        )
        .unwrap();
        assert!(!pkt_without_fec.has_inband_fec());

        // CELT-only never has LBRR even with all 1 bits
        let toc_celt = OpusToc::from_byte(0xFC);
        let pkt_celt =
            OpusPacket::new(toc_celt, vec![Bytes::from_static(&[0xFF, 0xFF])], None).unwrap();
        assert!(!pkt_celt.has_inband_fec());
    }

    #[test]
    fn test_rfc7845_opus_head_dops_and_opus_tags_roundtrip() {
        // 1. Stereo Family 0 OpusHead + dOps roundtrip
        let mut head = OpusHead::stereo_48k(DEFAULT_OPUS_PRE_SKIP);
        head.output_gain = -256; // -1.0 dB in Q7.8
        let encoded = head.encode_to_bytes().unwrap();
        assert_eq!(encoded.len(), 19);
        assert_eq!(&encoded[..8], b"OpusHead");
        assert_eq!(OpusHead::decode_from_bytes(encoded).unwrap(), head);

        let dops = OpusSpecificBox::from(&head);
        let dops_bytes = dops.encode_to_bytes().unwrap();
        assert_eq!(dops_bytes.len(), 11);
        let decoded_dops = OpusSpecificBox::decode_from_bytes(dops_bytes).unwrap();
        assert_eq!(decoded_dops, dops);
        assert_eq!(OpusHead::from(&decoded_dops), head);

        // 2. 5.1 Surround Family 1 OpusHead + dOps roundtrip
        let surround = OpusHead::with_channels_and_sample_rate(6, 48_000, 312).unwrap();
        assert!(matches!(
            surround.channel_mapping,
            OpusChannelMapping::Family1 {
                stream_count: 4,
                coupled_count: 2,
                ..
            }
        ));
        let sur_bytes = surround.encode_to_bytes().unwrap();
        assert_eq!(sur_bytes.len(), 19 + 2 + 6);
        assert_eq!(OpusHead::decode_from_bytes(sur_bytes).unwrap(), surround);

        // 3. Reject invalid version (major version != 0) and Family 0 with >2 channels
        let mut bad = head.clone();
        bad.version = 0x10;
        assert!(matches!(
            bad.encode_to_bytes(),
            Err(OpusCodecError::UnsupportedVersion(0x10))
        ));
        let mut bad_ch = head;
        bad_ch.output_channel_count = 6;
        assert!(matches!(
            bad_ch.encode_to_bytes(),
            Err(OpusCodecError::InvalidChannelMapping { family: 0, .. })
        ));

        // 4. OpusTags roundtrip
        let tags = OpusTags::new("yams/0.1.0")
            .with_comment("TITLE", "Live Opus Stream")
            .with_comment("ENCODER", "YAMS Media Server");
        let tags_bytes = tags.encode_to_bytes().unwrap();
        assert_eq!(tags_bytes.len(), tags.encoded_len());
        assert_eq!(OpusTags::decode_from_bytes(tags_bytes).unwrap(), tags);
    }
}
