/// VTM 24.0 declares L4 but uses two slices and two tiles at the
/// first 128×64 BP. A.4.2 c/i allow only one of each. Use level 15.5
/// for the timing tests without changing any clocks, offsets or VCL.
pub const fn compliant_du() -> [u8; 470] {
    let mut data = *include_bytes!("../vtm-du.vvc");
    let prefix = b"\0\0\0\x01\x00\x79\x00\x0b\x02\x40";
    let mut i = 0;
    while i < prefix.len() {
        assert!(data[i] == prefix[i]);
        i += 1;
    }
    data[9] = 255;
    data
}
