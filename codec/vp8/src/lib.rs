//! Normative Zero-I/O VP8 codec structures built on [`wire_codec`]:
//! - **RFC 6386 §7.3**: Boolean arithmetic entropy decoder ([`bool_decoder::Vp8BoolDecoder`])
//! - **RFC 6386 §9.1 & §9.2**: Uncompressed frame tag, keyframe sync start code (`0x9D 0x01 0x2A`),
//!   14-bit dimensions & upscaling factors, `color_space` / `clamping_type`, O(1) [`frame::Vp8FrameHeader::inspect`],
//!   and zero-copy [`frame::Vp8Frame`]
//! - **WebM / ISO-BMFF / Enhanced FLV**: [`vpcc::VpCodecConfigurationRecord`] and [`vpcc::VpcCFullBox`] (`vpcC` v1)

pub mod bool_decoder;
pub mod errors;
pub mod frame;
pub mod vpcc;

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;
    use wire_codec::{
        WireDecode, WireEncode,
        cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
    };

    use crate::{
        errors::Vp8CodecError,
        frame::{
            Vp8Clamping, Vp8ColorSpace, Vp8Dimension, Vp8Frame, Vp8FrameHeader, Vp8FrameKind,
            Vp8KeyFrameHeader, Vp8Partition0Size, Vp8UpscaleFactor, Vp8Version,
        },
        vpcc::{
            VpBitDepth, VpChromaSubsampling, VpCodecConfigurationRecord, VpLevel, VpProfile,
            VpcCFullBox,
        },
    };

    #[test]
    fn test_rfc6386_vp8_keyframe_and_interframe_roundtrip_and_zero_copy() {
        // Keyframe: 1280x720, version=0, show_frame=true, partition0=4 bytes ([0x00, 0x00, 0x11, 0x22] -> cs=0, clamp=0)
        let kf_hdr = Vp8FrameHeader {
            version: Vp8Version::BicubicNormalLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(4).unwrap(),
            kind: Vp8FrameKind::Key(Vp8KeyFrameHeader {
                width: Vp8Dimension::try_new("width", 1280).unwrap(),
                horizontal_scale: Vp8UpscaleFactor::None,
                height: Vp8Dimension::try_new("height", 720).unwrap(),
                vertical_scale: Vp8UpscaleFactor::FiveFourths,
                color_space: Some(Vp8ColorSpace::YuvRec601),
                clamping: Some(Vp8Clamping::ClampRequired),
            }),
        };
        let kf_payload = Bytes::from_static(&[0x00, 0x00, 0x11, 0x22, 0xAA, 0xBB, 0xCC]);
        let kf = Vp8Frame::new(kf_hdr, kf_payload).unwrap();
        let raw = kf.encode_to_bytes().unwrap();
        assert_eq!(raw.len(), 10 + 7);
        assert_eq!(&raw[3..6], &[0x9D, 0x01, 0x2A]);

        let inspected = Vp8FrameHeader::inspect(&raw).unwrap();
        assert!(inspected.is_keyframe());
        assert_eq!(inspected, kf_hdr);
        assert_eq!(
            inspected.keyframe().unwrap().display_dimensions(),
            (1280, 900)
        );

        let decoded = Vp8Frame::decode_from_bytes(raw.clone()).unwrap();
        assert_eq!(decoded, kf);
        assert_eq!(decoded.compressed_data.as_ptr(), unsafe {
            raw.as_ptr().add(10)
        });
        assert_eq!(
            &decoded.partition0().unwrap()[..],
            &[0x00, 0x00, 0x11, 0x22]
        );
        assert_eq!(
            &decoded.residual_partitions().unwrap()[..],
            &[0xAA, 0xBB, 0xCC]
        );

        // Interframe: version=2, show_frame=true, partition0=2 bytes
        let inter_hdr = Vp8FrameHeader {
            version: Vp8Version::BilinearNoLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(2).unwrap(),
            kind: Vp8FrameKind::Inter,
        };
        let inter = Vp8Frame::new(inter_hdr, Bytes::from_static(&[0x55, 0x66, 0x77])).unwrap();
        let inter_raw = inter.encode_to_bytes().unwrap();
        assert_eq!(inter_raw.len(), 6);
        assert!(!Vp8FrameHeader::inspect(&inter_raw).unwrap().is_keyframe());
        assert_eq!(Vp8Frame::decode_from_bytes(inter_raw).unwrap(), inter);
    }

    #[test]
    fn test_rfc6386_rejects_invalid_version_start_code_and_zero_dimensions() {
        // Version 5 (`(5 << 1) | 1 = 0x0B`) must fail
        assert!(matches!(
            Vp8FrameHeader::inspect(&[0x0B, 0x00, 0x00]),
            Err(Vp8CodecError::InvalidVersion(5))
        ));
        // Wrong keyframe start code
        assert!(matches!(
            Vp8FrameHeader::inspect(&[0x10, 0x00, 0x00, 0x9D, 0x01, 0x2B, 0x80, 0x02, 0x60, 0x01]),
            Err(Vp8CodecError::InvalidStartCode(0x9D, 0x01, 0x2B))
        ));
        // Zero width
        assert!(matches!(
            Vp8FrameHeader::inspect(&[0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x00, 0x00, 0x60, 0x01]),
            Err(Vp8CodecError::InvalidDimension {
                axis: "width",
                value: 0
            })
        ));
    }

    #[test]
    fn test_vpcc_bare_and_fullbox_flexible_roundtrip() {
        let rec = VpCodecConfigurationRecord {
            profile: VpProfile::Profile0,
            level: VpLevel::Undefined,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            video_full_range_flag: true,
            colour_primaries: CicpColorPrimaries::Bt709,
            transfer_characteristics: CicpTransferCharacteristics::Bt709,
            matrix_coefficients: CicpMatrixCoefficients::Bt709,
        };
        let bare = rec.encode_to_bytes().unwrap();
        assert_eq!(bare.len(), 8);
        assert_eq!(
            VpCodecConfigurationRecord::decode_vpcc_flexible(&bare).unwrap(),
            rec
        );

        let full_box = VpcCFullBox::from(rec);
        assert_eq!(VpCodecConfigurationRecord::from(full_box), rec);
        let full = full_box.encode_to_bytes().unwrap();
        assert_eq!(full.len(), 12);
        assert_eq!(&full[..4], &[1, 0, 0, 0]);
        assert_eq!(VpcCFullBox::decode_from_slice(&full).unwrap().record, rec);
        assert_eq!(
            VpCodecConfigurationRecord::decode_vpcc_flexible(&full).unwrap(),
            rec
        );

        assert_eq!(u8::from(VpProfile::try_from(2u8).unwrap()), 2);
        assert!(VpProfile::try_from(4u8).is_err());
        assert_eq!(u8::from(VpLevel::try_from(31u8).unwrap()), 31);
        assert!(VpLevel::try_from(12u8).is_err());
        assert_eq!(u8::from(VpBitDepth::try_from(10u8).unwrap()), 10);
        assert!(VpBitDepth::try_from(9u8).is_err());
        assert_eq!(u8::from(VpChromaSubsampling::try_from(3u8).unwrap()), 3);
        assert!(VpChromaSubsampling::try_from(4u8).is_err());
    }
}
