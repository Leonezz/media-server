//! AVM v1.0.0 --sb-size=64 --tile-columns=1 --disable-loopfilters-across-tiles=1.
//! 128x16, --cpu-used=9 --qp=140 unless noted. The ramp is 80 + (x + y)/8.
//! Keep tile data fixed when changing a control. Every variant is independently
//! decoded by the optional avmdec test.
use super::*;
use codec_av2::{
    decode::check_unit,
    frame::{Av2FrameContext, Av2FrameInfo, Av2ReferenceSources},
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncode, WireInspect, WireInspectWith};

// 96x96 ramp, --tile-rows=1 --num-tile-groups=2. Both axes end in a
// partial 64x64 superblock. One group per row, two tiles per group.
const PARTIAL_GROUPS: &[u8] = &[
    0x01, 0x08, 0x0d, 0x04, 0x82, 0x0a, 0x66, 0xbf, 0x7c, 0x70, 0xe7, 0x77, 0x91, 0xba, 0x08, 0x80,
    0x1f, 0x10, 0xf1, 0xf8, 0xc0, 0x08, 0x80, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x93, 0xbf, 0xef, 0xc9,
    0x02, 0xd7, 0x7d, 0x92, 0xf9, 0xc0, 0x02, 0x54, 0xcd, 0x03, 0x0d, 0xe9, 0xb6, 0xc0, 0x19, 0xe8,
    0x1a, 0x10, 0x36, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x56, 0x1d, 0x7b, 0x15, 0x09, 0x3b, 0x32, 0xfb,
    0xf1, 0xc0, 0x02, 0xf7, 0xbd, 0xd9, 0x48, 0x96, 0x46, 0xbe, 0x38,
];

fn explicit_partial_groups() -> Vec<u8> {
    let mut bytes = PARTIAL_GROUPS.to_vec();
    // uniform_tile_spacing_flag=0 and two ns(2) codes for 1+1 SB.
    bytes[18..20].copy_from_slice(&[0xf0, 0x38]);
    bytes
}

// Monochrome, one group, two columns. The last two bits of byte 18 are the Y passes.
const COLUMNS: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x98, 0xff, 0xf8, 0xc3, 0xf7, 0x78, 0xc1, 0x10, 0x12, 0x10,
    0xf1, 0x91, 0x83, 0x00, 0x05, 0x01, 0x64, 0x53, 0x7c, 0x94, 0xc0, 0x27, 0x45, 0xe3, 0x7e, 0x05,
    0x78,
];

// 16x128, --tile-rows=1. Two gently stepped tiles.
const ROWS: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x8d, 0xbf, 0xf8, 0xc3, 0xf7, 0x78, 0xc1, 0x10, 0x12, 0x10,
    0xf1, 0x91, 0x83, 0x00, 0x05, 0xa9, 0xb8, 0xc9, 0xf5, 0xb9, 0x50, 0xa9, 0xb8, 0xc9, 0xf5, 0xb8,
    0x70,
];

// 4:2:0, no deblocking. Enable one chroma plane independently of the luma pass.
const COLOR: &[u8] = &[
    0x01, 0x08, 0x0c, 0x04, 0x82, 0x0a, 0x63, 0xff, 0xe3, 0x87, 0x3b, 0xbc, 0x8d, 0xd0, 0x44, 0x1b,
    0x10, 0xf1, 0x91, 0x80, 0x00, 0x09, 0x01, 0x64, 0x53, 0x7c, 0x95, 0x4e, 0x54, 0xcb, 0x64, 0x3a,
    0x27, 0x45, 0xe3, 0x7e, 0x05, 0x86, 0x32, 0xb6, 0x27, 0xb0, 0xc0,
];

// The same 4:2:0 input with --num-tile-groups=2, both luma and chroma filtered.
const GROUPS: &[u8] = &[
    0x01, 0x08, 0x0c, 0x04, 0x82, 0x0a, 0x63, 0xff, 0xe3, 0x87, 0x3b, 0xbc, 0x8d, 0xd0, 0x44, 0x10,
    0x10, 0xf1, 0xf1, 0x83, 0xc0, 0x40, 0x01, 0x64, 0x53, 0x7c, 0x95, 0x4e, 0x54, 0xcb, 0x64, 0x3a,
    0x0d, 0x10, 0x38, 0x27, 0x45, 0xe3, 0x7e, 0x05, 0x86, 0x32, 0xb6, 0x27, 0xb0, 0xc0,
];

// 4:2:0, one tile, deblocking on.
const SINGLE: &[u8] = &[
    0x01, 0x08, 0x0c, 0x04, 0x82, 0x0a, 0x63, 0xff, 0xe3, 0x87, 0x3b, 0xbc, 0x8d, 0xd0, 0x44, 0x15,
    0x10, 0xf1, 0x46, 0x0f, 0x00, 0x01, 0x64, 0x53, 0x7c, 0x95, 0x4e, 0x54, 0xcb, 0x64, 0x37, 0x42,
    0x0b, 0x2f, 0x14, 0x80, 0x08,
];

// Solid 10-bit 4:2:0 --lossless=1.
const LOSSLESS: &[u8] = &[
    0x01, 0x08, 0x0c, 0x04, 0x82, 0x0d, 0x8f, 0xff, 0x8e, 0x1c, 0xee, 0xc2, 0x37, 0x41, 0x10, 0x29,
    0x10, 0xe3, 0x00, 0x00, 0x11, 0x00, 0x08, 0x28, 0x1b, 0xd9, 0x28, 0xfb, 0x7b, 0x5f, 0x40, 0x9a,
    0xbf, 0xc1, 0x05, 0x3f, 0xdb, 0xdc, 0x40, 0x00, 0x08, 0x28, 0x1b, 0xd9, 0x28, 0xfb, 0x7b, 0x5f,
    0x40, 0x9a, 0xbf, 0xc1, 0x05, 0x3f, 0xdb, 0xdc, 0x40,
];

// Monochrome with a single CDEF strength.
const CDEF: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x98, 0xff, 0xf8, 0xc3, 0xf7, 0x78, 0xe1, 0x10, 0x14, 0x10,
    0xf1, 0x91, 0x80, 0x84, 0x50, 0x00, 0x05, 0x01, 0x64, 0x53, 0x7c, 0x94, 0xc0, 0x27, 0x45, 0xe3,
    0x7e, 0x05, 0x78,
];

// --qp=150. Only guided detail, Y = 48 + ((x + 2*y) % 113)/4*4.
const GDF: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x98, 0xff, 0xf8, 0xc3, 0xf7, 0x78, 0xd0, 0x88, 0x2d, 0x10,
    0xee, 0xc9, 0x60, 0x38, 0x00, 0x07, 0x0a, 0x3d, 0xc7, 0x4f, 0xfe, 0x11, 0x6d, 0xd4, 0x60, 0x69,
    0xfa, 0x46, 0x96, 0x30, 0xcd, 0x6d, 0x92, 0x87, 0xdd, 0xcc, 0xdc, 0x58, 0x99, 0xb8, 0x14, 0x4c,
    0x83, 0xb9, 0x4b, 0x62, 0xe8, 0xf7, 0x07, 0xd0, 0x48, 0xb3, 0xd4, 0x32,
];

// 128x32 at --cpu-used=2 --qp=150. Only PC Wiener.
const RESTORE: &[u8] = &[
    0x01, 0x08, 0x0d, 0x04, 0x82, 0x0a, 0x64, 0xff, 0xf1, 0xc3, 0x9d, 0xde, 0x46, 0xe9, 0x04, 0x40,
    0x2a, 0x10, 0xe3, 0x25, 0x80, 0x80, 0x00, 0x11, 0xa7, 0xc6, 0x76, 0xf3, 0x3f, 0xff, 0xd6, 0x88,
    0xd3, 0x4b, 0x2b, 0xf4, 0xff, 0xff, 0xff, 0x3d, 0x82, 0xf8, 0xa7, 0xc6, 0x76, 0xf3, 0x3f, 0xff,
    0xd6, 0x87, 0xab, 0xb4, 0x82, 0x7f, 0xff, 0xfc, 0x74, 0xed, 0x80,
];

// Restoration allowed by the sequence but every plane selects RESTORE_NONE.
const RESTORE_NONE: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x98, 0xff, 0xf8, 0xc3, 0xf7, 0x78, 0xc8, 0x22, 0x14, 0x10,
    0xe3, 0x25, 0x80, 0x00, 0x07, 0x30, 0xc1, 0x7a, 0xff, 0xf8, 0x25, 0x32, 0xd0, 0x30, 0xc1, 0x7a,
    0xff, 0xec, 0x1d,
];

// --cpu-used=2 --qp=150 --monochrome. One textured tile with RESTORE_NONE.
const MONO_SINGLE: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x98, 0xff, 0xf8, 0xc3, 0xf7, 0x78, 0xc8, 0x22, 0x44, 0x10,
    0xee, 0xa5, 0x80, 0x40, 0xae, 0x23, 0x8b, 0xbe, 0x1f, 0xd0, 0xb4, 0x2e, 0xfd, 0x2a, 0x4b, 0xb7,
    0x92, 0x97, 0xdf, 0x3b, 0x4f, 0xa7, 0x09, 0x4e, 0xc9, 0x70, 0x38, 0x5d, 0x4c, 0x6a, 0x22, 0x6a,
    0xff, 0x19, 0xcf, 0x6f, 0x64, 0x86, 0xfa, 0xa1, 0x9b, 0x13, 0x13, 0xd3, 0xf1, 0xc6, 0x3e, 0x18,
    0x29, 0x81, 0xcd, 0x93, 0xe1, 0xd3, 0x88, 0x67, 0xb0, 0xd2, 0x4f, 0x8f, 0x78, 0x9c, 0x52, 0x16,
    0x42, 0x58, 0x80,
];

// The same settings with two stepped tiles and no active restoration.
const MONO_COLUMNS: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x04, 0x98, 0xff, 0xf8, 0xc3, 0xf7, 0x78, 0xc8, 0x22, 0x29, 0x10,
    0xee, 0xc9, 0x60, 0x00, 0x07, 0x2f, 0xbf, 0xda, 0x3f, 0xf8, 0x45, 0xb7, 0x50, 0xe5, 0x5a, 0x7a,
    0x7c, 0xd5, 0xd3, 0x6b, 0xc7, 0xbc, 0xe4, 0x15, 0x85, 0x87, 0x7a, 0x79, 0x80, 0x8f, 0xb0, 0xd3,
    0x0b, 0x5c, 0xf0, 0x56, 0x51, 0xf9, 0x13, 0x80,
];

// Two stepped 10-bit tiles with active nonseparable luma Wiener.
const MONO_NONSEP: &[u8] = &[
    0x01, 0x08, 0x0b, 0x04, 0x82, 0x05, 0x63, 0xff, 0xe3, 0x0f, 0xdd, 0xe3, 0x20, 0x88, 0x2c, 0x10,
    0xee, 0xc6, 0x30, 0x20, 0x00, 0x08, 0x0d, 0x6e, 0xe2, 0xdf, 0xff, 0x7d, 0x50, 0xe0, 0x80, 0x57,
    0xfa, 0x4e, 0x2c, 0x5d, 0x75, 0x35, 0x4e, 0xfa, 0x32, 0x0f, 0xf5, 0x5a, 0x3a, 0xcb, 0x35, 0x0c,
    0x3f, 0xba, 0xf7, 0x01, 0x14, 0xcf, 0xbe, 0x80, 0xdb, 0x18, 0x40,
];

// 4:2:0 with diagonal luma CCSO and band offsets only on U and V.
const CCSO: &[u8] = &[
    0x01, 0x08, 0x0c, 0x04, 0x82, 0x0a, 0x63, 0xff, 0xe3, 0x87, 0x3b, 0xbc, 0x8d, 0xd1, 0x22, 0x39,
    0x10, 0xf1, 0x91, 0x80, 0x8e, 0x60, 0x00, 0x00, 0x00, 0x02, 0x02, 0x00, 0x00, 0x00, 0x06, 0xe0,
    0x00, 0x00, 0x4a, 0x00, 0x00, 0x00, 0x00, 0x01, 0x98, 0x00, 0x00, 0x16, 0xa0, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x0a, 0x46, 0x0a, 0xa2, 0xee, 0xb4, 0x9b, 0x03, 0x03, 0xdd, 0x2a, 0x50, 0x47, 0x6c,
    0x59, 0xa7, 0x16, 0x73, 0x55, 0xaf, 0x33, 0x38, 0x7a,
];

// Three 128x16 monochrome frames, --enable-tip=0 --lag-in-frames=0.
// The key selects vertical CCSO. Both inter frames use the preceding parameters.
const INHERIT: &[u8] = &[
    0x01, 0x08, 0x15, 0x04, 0x80, 0x04, 0x80, 0x06, 0x3f, 0xfe, 0x0c, 0xc0, 0x00, 0x00, 0x1f, 0x77,
    0x35, 0x04, 0xd3, 0xe5, 0xdf, 0xc7, 0x8a, 0xd9, 0x37, 0x10, 0xf0, 0x07, 0x0a, 0x20, 0xc6, 0x36,
    0xdb, 0x61, 0xb6, 0xd8, 0x00, 0x00, 0x00, 0xd2, 0x83, 0x14, 0x00, 0x2a, 0x80, 0x00, 0x10, 0xa8,
    0x23, 0xf7, 0xfd, 0xe7, 0x54, 0x1f, 0xf9, 0x18, 0x83, 0x36, 0xa5, 0xb8, 0xb6, 0x7a, 0x75, 0xb2,
    0xa8, 0x23, 0xf7, 0xfd, 0xe7, 0x54, 0x1f, 0xf9, 0x18, 0x83, 0x52, 0x68, 0x59, 0xe9, 0xd6, 0xd8,
    0x01, 0x08, 0x0d, 0x1c, 0xf8, 0x09, 0x32, 0x04, 0x60, 0x1c, 0x30, 0x01, 0x42, 0xc0, 0x42, 0xc0,
    0x01, 0x08, 0x0d, 0x1c, 0xf8, 0x11, 0x52, 0x04, 0x60, 0x1d, 0x18, 0x01, 0x4a, 0x40, 0x4a, 0x40,
];

// Replace just the middle inter frame with its original local diagonal CCSO.
const LOCAL: &[u8] = &[
    0x01, 0x08, 0x1a, 0x1c, 0xf8, 0x09, 0x32, 0x04, 0x60, 0x18, 0x37, 0xb6, 0xdb, 0x00, 0x0c, 0x20,
    0x00, 0x00, 0x80, 0x00, 0x01, 0x55, 0x40, 0xc0, 0x01, 0x42, 0xc0, 0x42, 0xc0,
];

fn change(bytes: &[u8], i: usize, value: u8) -> Vec<u8> {
    let mut data = bytes.to_vec();
    data[i] = value;
    data
}

// Replace only the key's CCSO controls and alignment. Both inter pictures
// retain their references to these parameters.
fn diagonal_ccso(controls: [u8; 15]) -> Vec<u8> {
    let mut bytes = INHERIT.to_vec();
    bytes[30..45].copy_from_slice(&controls);
    bytes
}

const EQUAL_CLASSES: [u8; 15] = [
    0xc7, 0x79, 0x24, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24,
];

fn accepted() -> Vec<(Vec<u8>, &'static str)> {
    let plain = "ca75153e0f1e11d14ab5f6166648a158eafd0640c229c53f14064f2a1afd4c0a";
    let rows = "9e608e1452ddc035d327e6cf50c3307489d8ca63549b7ce2c90a1591c1564646";
    let color = "dfae2c37c406111e330dd49c3fc655f620e3112508427996af6e9cbf9539a98f";
    let isolated_chroma = |plane| {
        let mut bytes = change(COLOR, 19, 0x81);
        bytes[20] = plane;
        bytes
    };
    let mut unequal = EQUAL_CLASSES;
    unequal[13..].copy_from_slice(&[0x44, 0x92]); // different offsets for the last class
    let mut cases = vec![
        (
            change(COLUMNS, 12, 0x81),
            "16da32c81c7331d4025ee4a18003158f3924043e614c59d5d2e098a22e51102c",
        ), // filtering across tiles allowed
        (change(COLUMNS, 18, 0x80), plain), // both Y passes off
        (change(COLUMNS, 18, 0x81), plain), // horizontal edges only
        (COLUMNS.to_vec(), plain),
        (
            GDF.to_vec(),
            "294f08583931988b5776d589cb58b8a273297bbfcb9ed1f6ef7e24bbc3a2855a",
        ),
        (
            RESTORE.to_vec(),
            "e5a2dbfa310236d056d34fcdacdd29788c009cd7fc8c496df40c8e0a8b14cc09",
        ),
        (
            MONO_NONSEP.to_vec(),
            "d182703b8a38c2388ae207e41c06458b0c3fe182930b6f6321a17219c0f75283",
        ),
        // AVM v1.0.0 --frame-hash=raw, 128x128. Chroma Wiener uses
        // undecimated luma rows at the first stripe boundary (row 56).
        (
            include_bytes!("../data/avm-tile-lr-422.obu").to_vec(),
            "351c8f0f54265fae8235d579f6d5500e6997045831a8b3e54c75900c1c98a9ca",
        ),
        (
            include_bytes!("../data/avm-tile-lr-444-10.obu").to_vec(),
            "ac7848ba9d5e945a41fe7af611ac73f90f726345f9d0f76889028a1888a8a875",
        ),
        (change(COLUMNS, 18, 0x82), plain), // vertical edges only
        (change(ROWS, 18, 0x82), rows),
        (change(ROWS, 18, 0x81), rows),
        (COLOR.to_vec(), color),
        (GROUPS.to_vec(), color),
        (
            PARTIAL_GROUPS.to_vec(),
            "88a472be53d3dbb1b40f70bea11a250702496d8452ca98e766695bf6590ca679",
        ),
        (
            explicit_partial_groups(),
            "88a472be53d3dbb1b40f70bea11a250702496d8452ca98e766695bf6590ca679",
        ),
        (isolated_chroma(0x40), color),
        (isolated_chroma(0x80), color),
        (
            CDEF.to_vec(),
            "ad4868462af1f699aca511064aa5e14f5fe81e50a2f0af2c0d8f7027d43a14d0",
        ),
        (
            CCSO.to_vec(),
            "9cd3b76b0c3d5f0ee32f7eed97a41ff3c0b345ccc97487197297241b5b76f637",
        ),
        (
            diagonal_ccso(unequal),
            "70258a2e59560f4c5e9eb07684af6acbdf3fa36095b44bb9934ec60ee3e7d6eb",
        ),
        (
            mixed_references(0),
            "6cf5ea0a68052a0ab04a0c7941cdda0bf22543231bbb4bcdc9c7bdfac9b56c10",
        ),
        (
            mixed_references(1),
            "94e3e3eb333cb6248c8ee9b030f6e6ccad01db3d93bb401b839f718e67c45708",
        ),
        (
            tip_chain(false),
            "3ae59dbb84a833c50e0a0660527881352ea85c024cd812a487d0c30db77d8f23",
        ),
        (
            tip_chain(true),
            "26d0636ef926f1ec4a84e4cae469273c8edb91b18752eaed0016d6567e5d2898",
        ),
        (
            SINGLE.to_vec(),
            "2f54a8ac5addeded892d21c62d732c721d2ca8b4b9fd677534f02a16f8bfe063",
        ),
        (
            LOSSLESS.to_vec(),
            "3748e80eb34fb05cc0b97c408bc0f1f40aa6f05103f4da9c17d50485332a25c7",
        ),
        (
            MONO_COLUMNS.to_vec(),
            "d9a2db4c48e990a857669613be25af170e0cf0f7d0addcfd720f61586af7f856",
        ),
        (
            change(MONO_NONSEP, 11, 0xe2),
            "7dbf7e03682727d9d10421bc81d8f02dc9e1fbcc3ef0542a0f17816bde9bed1d",
        ), // filtering across tiles allowed
        (change(CDEF, 20, 0), plain), // zero primary and secondary strengths
        (
            RESTORE_NONE.to_vec(),
            "57b7c617dac1185be5ae2b806d0215a967e3ad5cea72229859cf67acc8e8cd2b",
        ),
        (
            change(CCSO, 20, 0x8c),
            "ec6865af9b738a9493a3518aaa4bca4adea8ec288b2494ce6211a51015fd50d2",
        ), // vertical luma taps only
        // Step 256 exceeds every possible 8-bit difference.
        (
            diagonal_ccso([
                0xdf, 0x5b, 0x6d, 0xb0, 0xdb, 0x6c, 0x00, 0x00, 0x00, 0x69, 0x41, 0x8a, 0x00, 0x15,
                0x40,
            ]),
            "21fe8d7b6cad06872c41b9041fef02a1f4eebc29bbef8fff7069f703e5ab3281",
        ),
        // The band offsets are independent of both edge classes.
        (
            diagonal_ccso(EQUAL_CLASSES),
            "20fc3f5a77ef3550d11838264bd00c251e86b6be31b58e994ed8715843b33b8e",
        ),
        (
            INHERIT.to_vec(),
            "efda5453ff4291802641e1a267b0d704787da5d534ee1d096de5a0881779d82d",
        ),
    ];
    // AVM v1.0.0, 128x128 (120x104 for the partial case), --cpu-used=2
    // --qp=150 --tile-rows=1. Only the indicated restoration tools are
    // active. Flip just disable_loopfilters_across_tiles at byte 13.
    for (data, bit, isolated, across) in [
        (
            include_bytes!("../data/avm-tile-pc-wiener.obu").as_slice(),
            0x02,
            "ec8dc2df261433a9ff1203047549c130e4038705074aed5c4218ffb31ac0f0d9",
            "956214182988271729ccb44b1b2b08ce2a29954c47e416f9733b64c321545357",
        ),
        (
            include_bytes!("../data/avm-tile-lr-chroma.obu").as_slice(),
            0x02,
            "6d558928907f246d368a3de2f9cf25d8a40956abf368dcd3f19588a9457899a1",
            "7b96c178875b671b4da8274be860d2775b2069344f33b421785830d125310b2d",
        ),
        (
            include_bytes!("../data/avm-tile-lr-partial.obu").as_slice(),
            0x02,
            "fe29d67a19fd442a0d70b807adddedc21d66b135226a413cc1b1703aaad280c1",
            "b500d2e13229c0233ccfb85faebfe29b71754bc577c6fa6619cdddf4f51d8fa2",
        ),
        (
            include_bytes!("../data/avm-tile-gdf-wiener-10.obu").as_slice(),
            0x08,
            "056f30991e92afc3d496311b6961c81fe48e5067e937ca70ec870dcc68d340a7",
            "aec9affe23d022896b642177661f1279cefd5935c43053cd106a2596c9e1be2b",
        ),
    ] {
        cases.push((data.to_vec(), isolated));
        cases.push((change(data, 13, data[13] ^ bit), across));
    }
    cases
}

// Five §7.16 pictures use the earlier key and inter after ordinary
// isolated CDEF (8-bit) or deblocking (10-bit, explicit TIP Q).
fn tip_chain(ten_bit: bool) -> Vec<u8> {
    let (mut bytes, suffix): (_, &[u8]) = if ten_bit {
        let mut b = include_bytes!("../data/avm-tip-explicit-q.obu")[..134].to_vec();
        b[23] |= 4;
        (b, &[0x8a, 0x9f, 0xff, 0x40, 0x70])
    } else {
        let mut b = include_bytes!("../data/avm-tip-chroma-deltas.obu")[..135].to_vec();
        b[25] |= 0x10;
        (b, &[0x9b, 0xc0])
    };
    for order_hint in 2..=6 {
        bytes.extend([
            1,
            8,
            4 + suffix.len() as u8,
            0x38,
            0xe0,
            (order_hint << 5) | 5,
            3,
        ]);
        bytes.extend_from_slice(suffix);
    }
    bytes
}

fn units(bytes: &[u8]) -> Vec<Av2TemporalUnit> {
    assemble(bytes, &[(0, bytes.len())])
}

fn pixels(units: &[Av2TemporalUnit]) -> Vec<u8> {
    decode(units)
        .iter()
        .flat_map(grain::visible_bytes)
        .collect()
}

#[test]
fn partial_superblocks_keep_both_rows_and_columns_across_groups() {
    use codec_av2::{assembly::Av2AssemblyError, errors::Av2CodecError, seq::Av2TileLayout};

    let mut parser = Av2TemporalAssembler::default();
    let mut feed = |bytes: &[u8]| {
        let mut offset = 0;
        for obu in Av2ObuStream::decode_exact(bytes).unwrap().obus {
            let len = obu.encoded_len();
            assert!(parser.push(offset, obu).unwrap().is_none());
            offset += len;
        }
        parser.finish()
    };
    assert!(matches!(
        feed(&PARTIAL_GROUPS[..48]),
        Err(Av2CodecError::Assembly {
            offset: 16,
            problem: Av2AssemblyError::TileRange,
        })
    ));
    for (bytes, uniform) in [
        (PARTIAL_GROUPS.to_vec(), true),
        (explicit_partial_groups(), false),
    ] {
        let unit = feed(&bytes).unwrap().unwrap();
        let info = unit.frames()[0].info();
        let tiles = info.tile_info.as_ref().unwrap();
        assert_eq!((tiles.grid().columns(), tiles.grid().rows()), (2, 2));
        assert_eq!(
            matches!(tiles.layout, Some(Av2TileLayout::Uniform(_))),
            uniform
        );
        assert_eq!(info.tile_groups.len(), 2);
        for (group, start) in info.tile_groups.iter().zip([0, 2]) {
            assert_eq!((group.tg_start, group.tg_end), (start, start + 1));
            assert_eq!(group.tiles.len(), 2);
        }
        assert!(info.has_all_tiles());
    }
}

#[test]
fn chroma_restoration_restarts_at_both_tile_axes_without_touching_luma() {
    use codec_av2::frame::Av2RestorationType::{None as Off, WienerNonsep};
    let data = include_bytes!("../data/avm-tile-lr-chroma.obu");
    let mut decoder = Decoder::default();
    let mut render = |bytes: &[u8], isolated| {
        let stream = units(bytes);
        let frame = &stream[0].frames()[0];
        let info = frame.info();
        let planes = &info
            .tools
            .as_ref()
            .unwrap()
            .restoration
            .as_ref()
            .unwrap()
            .planes;
        assert_eq!(
            planes
                .iter()
                .map(|p| p.restoration_type)
                .collect::<Vec<_>>(),
            [Off, WienerNonsep, WienerNonsep]
        );
        let cfg = frame.config();
        assert_eq!(
            cfg.syntax()
                .sequence_filter_config
                .disable_loopfilters_across_tiles,
            isolated
        );
        assert_eq!(cfg.sequence().encode_to_vec().unwrap(), &bytes[2..16]);
        grain::visible_bytes(&decoder.decode_frame(&stream[0], 0).unwrap().unwrap())
    };
    let isolated = render(data, true);
    let across = render(&change(data, 13, 0xb8), false);
    let y = 128 * 128;
    assert_eq!(&isolated[..y], &across[..y]);
    let diffs = |plane: usize| {
        let start = y + plane * 64 * 64;
        isolated[start..start + 64 * 64]
            .iter()
            .zip(&across[start..start + 64 * 64])
            .filter(|(a, b)| a != b)
            .count()
    };
    assert_eq!((diffs(0), diffs(1)), (113, 44));
    assert_eq!(render(data, true), isolated);
}

#[test]
fn tile_isolation_uses_the_current_grid_and_the_configured_passes() {
    for (bytes, digest) in accepted() {
        let stream = units(&bytes);
        for unit in &stream {
            check_unit(unit).unwrap();
        }
        assert_eq!(format!("{:x}", Sha256::digest(pixels(&stream))), digest);
    }
    // Changing just disable_loopfilters_across_tiles changes 106 samples.
    let across = pixels(&units(&change(COLUMNS, 12, 0x81)));
    assert_eq!(
        pixels(&units(COLUMNS))
            .iter()
            .zip(across)
            .filter(|(a, b)| **a != *b)
            .count(),
        106
    );
}

fn mono_single(chroma_disabled: Option<bool>) -> Vec<u8> {
    let mut bytes = MONO_SINGLE.to_vec();
    if let Some(disabled) = chroma_disabled {
        // §5.4.10 lr_tools_uv_present followed by the explicit UV disable.
        bytes[12..14].copy_from_slice(&[0xc9, if disabled { 0x91 } else { 0x11 }]);
    }
    bytes
}

#[test]
fn monochrome_restoration_reads_only_luma_for_all_sequence_chroma_flags() {
    for disabled in [None, Some(false), Some(true)] {
        let bytes = mono_single(disabled);
        let stream = units(&bytes);
        assert_eq!(
            format!("{:x}", Sha256::digest(pixels(&stream))),
            "c29457dc2b785ae9532cf033efb8ba37fb34011d57773cc4eb4cbd6cede1b592"
        );
        let frame = &stream[0].frames()[0];
        let lr = frame
            .info()
            .tools
            .as_ref()
            .unwrap()
            .restoration
            .as_ref()
            .unwrap();
        assert_eq!(lr.planes.len(), 1);
        assert_eq!(lr.lr_chroma_use_half_size, None);
        let config = frame.config();
        let tools = config
            .syntax()
            .sequence_filter_config
            .lr_tools_disable
            .unwrap();
        assert_eq!(tools.lr_tools_uv_present, disabled.is_some());
        assert_eq!(tools.chroma_nonsep_disabled, disabled.unwrap_or(false));
        let raw = config.sequence().encode_to_vec().unwrap();
        assert_eq!(raw, &bytes[2..14]);
        let report = Av2Obu::inspect_slice(&raw);
        assert_eq!(&report.parsed.unwrap(), config.sequence());
        let prefix =
            "open_bitstream_unit.sequence_header_obu.sequence_filter_config.lr_tools_disable";
        for (field, bit, expected) in [
            ("lr_tools_uv_present", 87, Some(disabled.is_some())),
            ("chroma_nonsep_disabled", 88, disabled),
        ] {
            let node = report.tree.find_by_path(&format!("{prefix}.{field}"));
            if let Some(value) = expected {
                let node = node.unwrap();
                assert_eq!(node.value, SyntaxValue::Bool(value));
                assert_eq!(node.span.start, BitPos::from_total_bits(0, bit));
                assert_eq!(node.span.end, BitPos::from_total_bits(0, bit + 1));
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
            } else {
                assert!(node.is_none());
            }
        }
    }
}

fn mixed_references(index: u8) -> Vec<u8> {
    let mut bytes = [&INHERIT[..80], LOCAL, &INHERIT[96..]].concat();
    bytes[118] = (bytes[118] & !1) | index;
    bytes
}

#[test]
fn ccso_reuse_follows_the_selected_reference_and_keeps_the_wire_syntax() {
    // Slot 0 retains the key, slot 1 has local diagonal taps. The last
    // picture differs by one bit, the reference list index.
    for index in [0u8, 1] {
        let stream = units(&mixed_references(index));
        let mut refs = Av2ReferenceSources::default();
        let mut decoder = Decoder::default();
        for (i, unit) in stream.iter().enumerate() {
            let frame = &unit.frames()[0];
            let state = refs.snapshot().restore();
            let report = Av2FrameInfo::inspect_bytes_with(
                unit.obus()[frame.obu_range().start].obu.payload().clone(),
                Av2FrameContext {
                    header: frame.header(),
                    sequence: frame.config().sequence(),
                    multi_frame: None,
                    references: Some(&state),
                    first_picture_in_tu: true,
                },
            );
            assert_eq!(&report.parsed.unwrap(), frame.info());
            if i == 2 {
                let plane = frame
                    .info()
                    .tools
                    .as_ref()
                    .unwrap()
                    .ccso
                    .as_ref()
                    .unwrap()
                    .planes[0]
                    .as_ref()
                    .unwrap();
                assert_eq!(plane.ccso_ref_idx, Some(index));
                assert!(plane.parameters.is_none());
                let node = report
                    .tree
                    .find_by_path("frame_header_info.tools.ccso.plane[0].planes.ccso_ref_idx")
                    .unwrap();
                assert_eq!(node.value, SyntaxValue::UInt(u64::from(index)));
                assert_eq!(node.span.start, BitPos::from_total_bits(0, 47));
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
            }
            refs.observe(frame, true, i).unwrap();
            check_unit(unit).unwrap();
        }
        decoder.decode_frame(&stream[0], 0).unwrap().unwrap();
        // A skipped producer invalidates both inherited parameters and
        // references. Replaying the key must restore the complete chain.
        assert!(matches!(
            decoder.decode_frame(&stream[2], 0),
            Err(DecodeError::MissingReference)
        ));
        let mut replayed = Vec::new();
        for unit in &stream {
            replayed.extend(grain::visible_bytes(
                &decoder.decode_frame(unit, 0).unwrap().unwrap(),
            ));
        }
        assert_eq!(replayed, pixels(&stream));
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn tile_filter_samples_match_avm() {
    for (bytes, _) in accepted() {
        let stream = units(&bytes);
        let reference = grain::avm_output(&stream, OutputMode::Reconstruction);
        assert_eq!(pixels(&stream), reference);
    }
    for disabled in [None, Some(false), Some(true)] {
        let stream = units(&mono_single(disabled));
        assert_eq!(
            pixels(&stream),
            grain::avm_output(&stream, OutputMode::Reconstruction)
        );
    }
}
