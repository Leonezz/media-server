/// VVenC 1.14.0 signals Main tier level 2 for a 512×256 SPS, exceeding
/// MaxLumaPs (122 880). Raise just the active general_level_idc to 3.0.
/// Keep the original as a conformance regression and the VCL unchanged.
pub fn compliant_wpp() -> Vec<u8> {
    let mut bytes = include_bytes!("../vvenc-wpp.vvc").to_vec();
    assert_eq!(&bytes[..10], b"\0\0\0\x01\x00\x79\x00\xab\x02\x20");
    bytes[9] = 0x30;
    bytes
}
