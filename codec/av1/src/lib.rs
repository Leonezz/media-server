//! Normative Zero-I/O AV1 codec structures built on [`wire_codec`]:
//! - **AV1 Bitstream Specification §5.3**: Open Bitstream Unit framing ([`obu::Av1ObuHeader`], [`obu::Av1ObuType`], [`obu::Av1Obu`], zero-copy [`obu::split_av1_obus`])
//! - **AV1 Bitstream Specification §5.5**: [`seq::Av1SequenceHeader`], [`seq::Av1ColorConfig`], and temporal-unit keyframe inspection ([`seq::inspect_av1_obus`])
//! - **AV1-ISOBMFF v1.2.0 §2.3 & §2.4**: [`av1c::Av1CodecConfigurationRecord`] (`av1C`) and [`av1c::Av01CodecStringParams`] (`av01.<profile>.<level><tier>.<bitDepth>...`)

pub mod av1c;
pub mod errors;
pub mod obu;
pub mod seq;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use tokio_util::bytes::Bytes;
    use wire_codec::{WireDecode, WireEncode};

    use crate::{
        av1c::{Av1CodecConfigurationRecord, Av01CodecStringParams},
        errors::Av1CodecError,
        obu::{
            Av1Obu, Av1ObuExtensionHeader, Av1ObuHeader, Av1ObuType, encode_av1_obus,
            split_av1_obus,
        },
        seq::{
            Av1BitDepth, Av1ChromaSamplePosition, Av1ColorConfig, Av1Level, Av1Profile,
            Av1SequenceHeader, Av1Tier, inspect_av1_sample,
        },
    };

    #[test]
    fn test_av1_obu_framing_extension_and_forbidden_bit_validation() {
        assert!(matches!(
            Av1ObuHeader::decode_from_slice(&[0x80]),
            Err(Av1CodecError::NonZeroObuForbiddenBit)
        ));

        let td = Av1Obu::new(Av1ObuType::TemporalDelimiter, Bytes::new());
        let mut frame_hdr = Av1ObuHeader::new(Av1ObuType::Frame);
        frame_hdr.extension = Some(Av1ObuExtensionHeader::new(2, 1));
        // Payload starting with 0x00 => show_existing_frame=0, frame_type=00 (KEY_FRAME)
        let frame_obu = Av1Obu::with_header(frame_hdr, Bytes::from_static(&[0x00, 0xAA, 0xBB]));

        let stream = encode_av1_obus(&[td.clone(), frame_obu.clone()]);
        let parsed = split_av1_obus(stream).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], td);
        assert_eq!(parsed[1], frame_obu);
        assert_eq!(
            parsed[1].header.extension,
            Some(Av1ObuExtensionHeader {
                temporal_id: 2,
                spatial_id: 1
            })
        );
    }

    #[test]
    fn test_av1_sequence_header_av1c_and_rfc6381_codec_string_roundtrip() {
        let seq = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: false,
            seq_level_idx_0: Av1Level::try_new(13).unwrap(), // Level 5.1
            seq_tier_0: Av1Tier::High,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(3840).unwrap(),
            max_frame_height: NonZeroU32::new(2160).unwrap(),
            color_config: Av1ColorConfig {
                bit_depth: Av1BitDepth::Bit10,
                mono_chrome: false,
                color_description_present: true,
                color_primaries: 9,           // BT.2020
                transfer_characteristics: 16, // PQ
                matrix_coefficients: 9,       // BT.2020 NCL
                color_range: false,
                subsampling_x: true,
                subsampling_y: true,
                chroma_sample_position: Av1ChromaSamplePosition::Colocated,
                separate_uv_delta_q: false,
            },
            film_grain_params_present: false,
        };

        let seq_obu = seq.to_obu().unwrap();
        let parsed_seq = Av1SequenceHeader::from_obu(&seq_obu).unwrap();
        assert_eq!(parsed_seq, seq);

        let av1c = Av1CodecConfigurationRecord::from_parsed_sequence_header(&seq).unwrap();
        let av1c_bytes = av1c.encode_to_bytes().unwrap();
        let decoded_av1c = Av1CodecConfigurationRecord::decode_from_bytes(av1c_bytes).unwrap();
        assert_eq!(decoded_av1c, av1c);
        assert_eq!(decoded_av1c.parse_sequence_header().as_ref(), Some(&seq));

        let suffix = decoded_av1c.rfc6381_codec_suffix();
        assert_eq!(suffix, "0.13H.10.0.112.09.16.09.0");
        let parsed_params: Av01CodecStringParams = format!("av01.{suffix}").parse().unwrap();
        assert_eq!(parsed_params.to_string(), suffix);

        // Build a keyframe temporal unit: TemporalDelimiter + SequenceHeader + Frame(KEY_FRAME)
        let kf_sample = encode_av1_obus(&[
            Av1Obu::new(Av1ObuType::TemporalDelimiter, Bytes::new()),
            seq_obu,
            Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x00, 0x11, 0x22])),
        ]);
        let info = inspect_av1_sample(kf_sample).unwrap();
        assert!(info.is_keyframe);
        assert_eq!(info.sequence_header.as_ref(), Some(&seq));

        // Inter frame: show_existing_frame=0 (bit7=0), frame_type=01 (INTER_FRAME -> bits 6..5 = 01 -> 0x20)
        let inter_sample = encode_av1_obus(&[Av1Obu::new(
            Av1ObuType::Frame,
            Bytes::from_static(&[0x20, 0x55]),
        )]);
        let inter_info = inspect_av1_sample(inter_sample).unwrap();
        assert!(!inter_info.is_keyframe);
    }
}
