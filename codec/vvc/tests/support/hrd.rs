pub const VTM_T2: &[u8; 3562] = include_bytes!("../vtm-hrd-t2.vvc");

/// VTM 24.0, Htid 2. §D.3.2: POC 32 is sixteen ticks after
/// the preceding T0 reference. Set delta_minus1 to 15 in the
/// second BP, leaving the nonuniform presentation times intact.
pub const fn corrected_t2() -> [u8; 3562] {
    let mut data = *VTM_T2;
    assert!(data[1705] == 0x80 && data[1706] == 0x24);
    data[1705] = 0x83;
    data[1706] = 0xe4;
    data
}
