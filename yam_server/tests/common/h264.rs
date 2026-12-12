use codec_common::video::VideoConfig;
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

const TEST_SPS_NALU: &[u8] = &[
    0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x01, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xc0, 0xf1, 0x42, 0x99, 0x60,
];
const TEST_PPS_NALU: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];
const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const TEST_NON_IDR_NALU: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];

pub(super) fn make_test_video_config() -> (NalUnit, NalUnit, NalUnit, NalUnit, VideoConfig) {
    let sps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let idr_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let p_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nalu).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
    let vcfg = VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap());
    (sps_nalu, pps_nalu, idr_nalu, p_nalu, vcfg)
}
