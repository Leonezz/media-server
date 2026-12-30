pub const RAS_START: &[u8] = include_bytes!("../data/avm-ras-start.obu");
pub const RAS_CUT: usize = 115;

// §7.4.1, step 3.3. This is an ordinary non-output intra frame in
// the same M0 as the switch. No §7.3.9.1 long-term keys are supplied.
// Reuse an AVM flat tile at value 71, refreshing only slot 1.
pub fn hidden_intra_ras(source: &[u8]) -> Vec<u8> {
    [
        &source[..141],
        &[0x14, 0x1c, 0xe0, 4, 8, 0x23, 0, 0],
        &include_bytes!("../data/avm-olk-warm.obu")[33..46],
        &source[141..],
    ]
    .concat()
}

pub const LAYERED_CUT: usize = 211;

pub fn layered_hidden_intra_ras() -> Vec<u8> {
    let switch_tile = &RAS_START[145..164];
    [
        &include_bytes!("../data/avm-mlayer-ras-m7.obu")[..246],
        &[0x15, 0x1c, 0xc2, 0, 4, 8, 0x23, 0, 0],
        &include_bytes!("../data/avm-olk-warm.obu")[33..46],
        &[0x18, 0x54, 0xc2, 0x11, 2, 6], // M0 replaces slots 0 and 1
        switch_tile,
        &[0x19, 0xd4, 0xe0, 0xc2, 0x11, 3, 0], // M7 replaces slot 7
        switch_tile,
    ]
    .concat()
}

// Same M0 intra tile, now itself the lower layer's output at OrderHint 1.
// Only M7 carries RAS. Both layers must be reconstructed at the entry.
pub fn lower_output_ras(implicit: bool) -> Vec<u8> {
    let mut bytes = layered_hidden_intra_ras();
    bytes.drain(268..293); // omit the M0 switch
    bytes[249..253].copy_from_slice(if implicit {
        &[4, 4, 8, 0x23]
    } else {
        &[8, 8, 0x10, 0x46]
    });
    bytes
}

// Reuse the P tile twice before RAS. The first hidden P reads the local
// intra in slot 1. The next inherits its size from that P, with either an
// explicit primary and list or an implicit list after replacing every slot.
pub fn local_predictions_ras(explicit: bool) -> Vec<u8> {
    let bytes = hidden_intra_ras(RAS_START);
    let tile = &RAS_START[177..];
    let (mask, second): (u8, &[u8]) = if explicit {
        (
            4,
            &[0x0f, 0x1c, 0xf2, 0x0f, 1, 0x12, 0xb1, 7, 0x70, 0xf0, 3, 0],
        )
    } else {
        (
            0xff,
            &[0x0e, 0x1c, 0xf2, 0x0d, 8, 0x62, 0x0e, 0xe1, 0xe0, 6, 0],
        )
    };
    [
        &bytes[..162],
        &[0x0e, 0x1c, 0xf0, 8, mask, 0x93, 0x10, 0x77, 0x0f, 0, 0x30],
        tile,
        second,
        tile,
        &bytes[162..],
    ]
    .concat()
}

pub fn unresolved_predictions_ras(explicit: bool) -> Vec<u8> {
    let mut bytes = local_predictions_ras(explicit);
    if explicit {
        bytes[167] ^= 2; // first P now selects the old CLK in slot 0
    } else {
        bytes[166] = 0x7f; // slot 7 is unknown when ranking the second P
    }
    bytes
}

// Resize the local intra in slot 1 to 32x32 before RAS replaces it.
pub fn local_bridge_ras() -> Vec<u8> {
    let mut bytes = hidden_intra_ras(RAS_START);
    bytes.splice(162..162, [4, 0x4c, 0x93, 0xef, 0xc0]);
    bytes
}

// Replace the second P with a hidden TIP. It reads the first P and the
// intra (slots 2 and 1) and refreshes slot 3.
pub fn local_tip_ras() -> Vec<u8> {
    let mut bytes = local_predictions_ras(true);
    bytes.splice(177..193, [6, 0x38, 0xc0, 0x30, 0x45, 0x23, 0x0d]);
    bytes
}

// M0 shows its own slot 1 with explicit OrderHint 1, shared with M7 RAS.
// The optional bridge replaces that slot before the SEF.
pub fn lower_redisplay_ras(bridge: bool) -> Vec<u8> {
    let mut bytes = layered_hidden_intra_ras();
    bytes.splice(268..293, [4, 0x30, 0x84, 8, 0x0c]);
    if bridge {
        bytes.splice(268..268, [5, 0x4c, 8, 0x13, 0xef, 0xc0]);
    }
    bytes
}
