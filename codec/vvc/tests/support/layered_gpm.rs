//! Shared VTM 24.0 layered fixtures. All ranges are in bytes.
pub const CHAIN_COL: &[u8] = include_bytes!("../vtm-ilrp-chain-col.vvc");
// Unmodified VTM 24.0 EncoderApp streams, two native 64×64 layers.
// An animated texture at QPs 35/27, OLS 1. Both use the independent
// layer as ColPic. The low-delay stream signals OLS 1 and HTid 0
// in the OPI. The reordered stream decodes POC 2 before POC 1.
pub const NATIVE_STRPS: &[u8] = include_bytes!("../vtm-ilrp-native-strps.vvc");
pub const FUTURE_STRPS: &[u8] = include_bytes!("../vtm-ilrp-future-strps.vvc");

pub fn unavailable_future_strp() -> Vec<u8> {
    let mut data = FUTURE_STRPS.to_vec();
    data[1236] |= 0x20; // ph_non_ref_pic_flag on upper POC 2 only.
    data
}

// Original VTM 24.0, two 64×64 layers, QPs 33/24. A blend of two
// moving textures gives a bidirectional ColPic at POC 1. Index N is
// sh_collocated_from_l0_flag, hence the producing list for both MVPs.
// Include the final upper L0 vector in 1/16 units and the display digest.
pub const BIDIRECTIONAL_STRPS: [(&[u8], [i32; 2], &str); 2] = [
    (
        include_bytes!("../vtm-ilrp-bidir-l0.vvc"),
        [32, 0],
        "935586e35392111abde458a86514268d749ec0e23d4c566bbf6f1266a408da0a",
    ),
    (
        include_bytes!("../vtm-ilrp-bidir-l1.vvc"),
        [64, -32],
        "87b8a94f70ca31f06a091a9fdbc2116cafb9168b08d2cf2cb507b7ee349f3bb0",
    ),
];

// Same prediction as above, but the independent producer switches
// to a coded 56×56 (visible 52×52) picture at POC 0 or 2. At POC 1
// its collocated slot is native and the upper layer reads motion
// pointing to that resized picture on L0 or L1 respectively.
pub const RESAMPLED_STRPS: [(&[u8], [i32; 2], &str); 2] = [
    (
        include_bytes!("../vtm-ilrp-colpic-rpr-l0.vvc"),
        [32, 0],
        "b55a121ae8742a35d33bea7592b59f772fc1e14c8e436dd4896c63e39a32a6b2",
    ),
    (
        include_bytes!("../vtm-ilrp-colpic-rpr-l1.vvc"),
        [64, -32],
        "f780e813912cd017a1fb306a1237f1d3bef3d45c3b9cb2277b1fbf422d0247b4",
    ),
];

pub fn wrong_producer_colpic() -> Vec<u8> {
    let mut data = RESAMPLED_STRPS[1].0.to_vec();
    // Lower POC 1 sh_collocated_from_l0_flag. Select the resized
    // POC 2 at L0[1] instead of native POC 0 at L1[1].
    data[728] |= 1;
    data
}

// Original VTM 24.0, OLS 2. Layer N is a native 64×64 ColPic.
// The other independent layer is 48×48. At POC 1 its two repeated
// slots precede ColPic on the list opposite to the producing list N.
pub const BIDIRECTIONAL_RPR: [(&[u8], [i32; 2], &str); 2] = [
    (
        include_bytes!("../vtm-ilrp-bidir-rpr-l0.vvc"),
        [32, 0],
        "03188f01cc9a884e00628a852e27448a7882add4570683a83e00f14ea8915431",
    ),
    (
        include_bytes!("../vtm-ilrp-bidir-rpr-l1.vvc"),
        [64, -32],
        "f216b2dd4c6d0c7060d35c159d80f1df912cc92d2fb0d22b70c28b162c9f6ee1",
    ),
];

// Three layers assembled from original VTM 24.0 NAL units. An
// independent layer with resolution changes replaces the entire
// ColPic layer. Its POC 0 or 2 is 52×52 or 42×42 before padding.
// The 48×48 companion and every original DPH are retained.
pub const MULTI_LAYER_STRPS: [(&[u8], [i32; 2], &str); 2] = [
    (
        include_bytes!("../vtm-ilrp-bidir-strp-rpr-l0.vvc"),
        [32, 0],
        "7f1790f0470d8d24c695c03e575a202934e2bba04adbc30302aee1be14451e5a",
    ),
    (
        include_bytes!("../vtm-ilrp-bidir-strp-rpr-l1.vvc"),
        [64, -32],
        "9b42ebf899b0cf1fa7acb4da70c48790e4e967be227ce85f9dc85d4aa91a390a",
    ),
];

// Producer layer, upper ColPic slot, Q14 scale of the producer's
// selected STRP, and the bitstream with expected motion and display.
type ColPicCase = (usize, u8, u32, (&'static [u8], [i32; 2], &'static str));
pub const MULTI_LAYER_COLPICS: [ColPicCase; 4] = [
    (0, 2, 16384, BIDIRECTIONAL_RPR[0]),
    (1, 2, 16384, BIDIRECTIONAL_RPR[1]),
    (0, 1, 13312, MULTI_LAYER_STRPS[0]),
    (1, 2, 10752, MULTI_LAYER_STRPS[1]),
];

pub fn wrong_colpic_with_scaled_strps() -> Vec<u8> {
    let mut data = MULTI_LAYER_STRPS[1].0.to_vec();
    // Upper POC 1 sh_collocated_ref_idx. Select the 48×48 layer 0
    // at L0[1] instead of the native layer 1 at L0[2].
    data[1173] &= !1;
    data
}

pub fn scaled_colpic_instead_of_native() -> Vec<u8> {
    let mut data = BIDIRECTIONAL_RPR[0].0.to_vec();
    data[1126] &= !1; // Upper POC 1 sh_collocated_ref_idx, ue(v) 011 → 010.
    data
}

const LEFT_WINDOW: [u8; 9] = [0x0a, 0xba, 0xe0, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88];

const SHIFTED_WINDOW_X: [u8; 9] = [0x0a, 0x9e, 0xb8, 0x02, 0x07, 0xb2, 0x16, 0x59, 0x62];

// Both upper POC 0 lists refer only to layer 2.
const MIDDLE_ONLY_AT_POC_ZERO: [u8; 29] = [
    0xd5, 0x3a, 0xaa, 0x46, 0xfd, 0x84, 0x90, 0x19, 0x98, 0x17, 0x51, 0x98, 0x0a, 0x54, 0x07, 0xcf,
    0x20, 0x7d, 0x81, 0x95, 0x01, 0xc8, 0xa5, 0x40, 0x6e, 0x60, 0x23, 0xc7, 0xf8,
];

pub fn scaled_gpm_chain() -> Vec<u8> {
    // Change only the base PPS left scaling offset to +1 (62×64).
    let mut data = CHAIN_COL.to_vec();
    data.splice(152..160, LEFT_WINDOW);
    data
}

// VTM 24.0, disable upper TMVP and use a 62×64 scaling window.
// Retain all CABAC bytes and signal a weight table in each B slice.
pub fn weighted_gpm_upper(explicit: bool) -> Vec<u8> {
    let (first, later): (&[u8], &[u8]) = if explicit {
        (
            &[
                0x68, 0x91, 0x6b, 0x37, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xee, 0x40, 0xfb, 0x03, 0x2a,
                0x03, 0x90, 0xff,
            ],
            &[
                0xd1, 0x25, 0xac, 0xde, 0xc2, 0x48, 0x0c, 0xcc, 0x0b, 0xb9, 0x03, 0xec, 0x0c, 0xa8,
                0x0e, 0x46, 0xf0,
            ],
        )
    } else {
        (
            &[0x68, 0x91, 0x6b, 0x36, 0x03, 0xfc],
            &[0xd1, 0x25, 0xac, 0xd8, 0x1b, 0xc0],
        )
    };
    let mut data = CHAIN_COL.to_vec();
    data[531] = 0x7a;
    for start in [1172, 882] {
        data.splice(start..start + 5, later.iter().copied());
    }
    data.splice(582..587, first.iter().copied());
    data.splice(
        549..557,
        [0x0a, 0xba, 0xe4, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88],
    );
    data
}

pub fn weighted_ciip_upper(explicit: bool) -> Vec<u8> {
    let mut data = weighted_gpm_upper(explicit);
    // VTM 24.0 BinEncoder_Std, B slice, QP 35. Recode (24,0) as
    // CIIP with merge_idx 0. Omit the GPM indices and cu_sbt_flag
    // per §§7.3.11.5 and 7.3.11.7. Keep the residual bins.
    let start = if explicit { 610 } else { 599 };
    data.splice(
        start..start + 25,
        [
            0xae, 0x98, 0xb9, 0xf2, 0xfd, 0x28, 0x05, 0x30, 0xed, 0xab, 0x8f, 0xa0, 0x1e, 0xb6,
            0xf2, 0x03, 0x72, 0x03, 0xd1, 0x14, 0x90, 0xd9, 0x0d, 0xe0,
        ],
    );
    data
}

// Restore the 64×64 window, keeping pps_weighted_bipred_flag.
pub fn native_upper_window(data: &mut Vec<u8>) {
    data.splice(549..558, [0x08, 0xb9, 0x02, 0x07, 0xb2, 0x16, 0x59, 0x62]);
}

// VTM 24.0, B slice, QP 35. Both lists name layers [0, 2] at POC 0.
// Four different weight entries. (12,0) selects L0[1] and L1[0],
// inherited by the CIIP at (24,0) and the affine merge at (32,0).
fn dual_ciip_upper() -> Vec<u8> {
    let mut data = weighted_gpm_upper(false);
    data[25] = 0x67;
    data.splice(
        583..624,
        [
            0x68, 0x91, 0xf4, 0xfa, 0xa4, 0x6f, 0xd8, 0x49, 0x01, 0x99, 0x81, 0x75, 0x19, 0x80,
            0xa5, 0x40, 0x7c, 0xf2, 0x07, 0xd8, 0x19, 0x50, 0x1c, 0x8a, 0x54, 0x06, 0xe6, 0x02,
            0x3c, 0x7f, 0x80, 0xf9, 0x3e, 0x08, 0x9c, 0x91, 0x18, 0x01, 0xd4, 0x52, 0xfd, 0xcb,
            0x94, 0xf6, 0x8b, 0x46, 0xfe, 0x94, 0x02, 0x98, 0x76, 0xb3, 0xc7, 0xc0, 0x0f, 0x5b,
            0xc8, 0xff, 0x72, 0xaa, 0x0c, 0xcf, 0xa7, 0x1f, 0x31, 0x70,
        ],
    );
    data
}

pub fn native_dual_ciip_upper() -> Vec<u8> {
    let mut data = dual_ciip_upper();
    native_upper_window(&mut data);
    data
}

// Layer 0 has a 64×62 window, layer 2 has 64×64, layer 3 has 62×64.
// Both active references are scaled, with different vertical ratios.
pub fn scaled_dual_ciip_upper() -> Vec<u8> {
    let mut data = dual_ciip_upper();
    data.splice(
        152..160,
        [0x0b, 0xaa, 0xe0, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88],
    );
    data
}

pub fn mixed_dual_ciip_upper(disable_prof: bool) -> Vec<u8> {
    mixed_window(native_dual_ciip_upper(), 152, disable_prof)
}

pub fn mixed_temporal_dual_ciip_upper(middle_colpic: bool) -> Vec<u8> {
    // Only the reference other than ColPic has a 62×64 window.
    let offset = if middle_colpic { 152 } else { 359 };
    mixed_window(temporal_dual_ciip_upper(middle_colpic), offset, true)
}

pub fn shifted_temporal_dual_ciip_upper(middle_colpic: bool) -> Vec<u8> {
    // The base has a unit ratio but different offsets (+1, −1).
    let mut data = temporal_dual_ciip_upper(middle_colpic);
    data[583] |= 0x40;
    data.splice(152..=152, [0x0a, 0x9e]);
    data
}

fn mixed_window(mut data: Vec<u8>, offset: usize, disable_prof: bool) -> Vec<u8> {
    if disable_prof {
        data[583] |= 0x40; // ph_prof_disabled_flag at POC 0
    }
    data.splice(offset..offset + 8, LEFT_WINDOW);
    data
}

pub fn scaled_dual_gpm_upper() -> Vec<u8> {
    dual_gpm(scaled_dual_ciip_upper(), 626)
}

pub fn mixed_temporal_dual_gpm_upper() -> Vec<u8> {
    dual_gpm(mixed_temporal_dual_ciip_upper(true), 625)
}

fn dual_gpm(mut data: Vec<u8>, start: usize) -> Vec<u8> {
    // VTM 24.0 BinEncoder_Std, B slice, QP 35. Replace CIIP at
    // (24,0) with GPM, split 36, merge candidates 0 and 3.
    data.splice(
        start..start + 24,
        [
            0x40, 0x29, 0xc7, 0x15, 0xdc, 0x9b, 0xd2, 0x80, 0x53, 0x0e, 0xd5, 0x78, 0xf5, 0x1d,
            0x9e, 0x5f, 0x90, 0x90, 0xa4, 0x00, 0x4b, 0x93, 0xbf, 0x34, 0x8c,
        ],
    );
    data
}

pub fn temporal_dual_ciip_upper(middle_colpic: bool) -> Vec<u8> {
    // VTM 24.0. Signal layer 2 at L1[1] or layer 0 at L0[0] as ColPic.
    // Preserve all four weight entries and the complete CABAC data.
    let mut temporal = native_dual_ciip_upper();
    temporal[582] = 0x6a;
    let header = if middle_colpic {
        [
            0x26, 0xfd, 0x84, 0x90, 0x19, 0x98, 0x17, 0x51, 0x98, 0x0a, 0x54, 0x07, 0xcf, 0x20,
            0x7d, 0x81, 0x95, 0x01, 0xc8, 0xa5, 0x40, 0x6e, 0x60, 0x23, 0xc7, 0xf8,
        ]
    } else {
        [
            0xdb, 0xf6, 0x12, 0x40, 0x66, 0x60, 0x5d, 0x46, 0x60, 0x29, 0x50, 0x1f, 0x3c, 0x81,
            0xf6, 0x06, 0x54, 0x07, 0x22, 0x95, 0x01, 0xb9, 0x80, 0x8f, 0x1f, 0xe0,
        ]
    };
    temporal[587..613].copy_from_slice(&header);
    temporal
}

// VTM 24.0 BinEncoder_Std, QP 35. With the original CIIP vector,
// (32,0) selects Const6 at index 1 after SbCol. Changing only CIIP's
// merge index to 1 moves the centre onto an intra CU and leaves
// Const6 at index 0. No other syntax bins change in either version.
pub fn temporal_affine_upper(sbcol_available: bool) -> Vec<u8> {
    let mut data = mixed_temporal_dual_ciip_upper(true);
    let suffix = if sbcol_available {
        [
            0x94, 0xf6, 0x8d, 0x55, 0xaf, 0xd2, 0x80, 0x53, 0x0e, 0xd6, 0x78, 0xf8, 0x01, 0xeb,
            0x79, 0x1f, 0xee, 0x55, 0x41, 0x99, 0xf4, 0xe3, 0xe6, 0x2e,
        ]
    } else {
        [
            0xa3, 0xe9, 0x68, 0xb4, 0x6f, 0xe9, 0x40, 0x29, 0x87, 0x69, 0xdc, 0x7a, 0x8e, 0xcf,
            0x27, 0xc8, 0x20, 0x52, 0x00, 0x25, 0xc9, 0xcf, 0x8a, 0x46,
        ]
    };
    data[625..649].copy_from_slice(&suffix);
    data
}

// Take the first two PUs of CHAIN_SBCOL, scaling only the base.
// The upper B slice selects L0[0] = base and L1[0] = middle (ColPic).
// At (12,0) merge index 1 selects Const3 between SbCol and Const6.
pub fn temporal_const3_upper(chain_sbcol: &[u8]) -> Vec<u8> {
    let mut data = chain_sbcol[..477].to_vec();
    data[25] = 0x67;
    data.splice(
        151..159,
        [0x0a, 0xba, 0xe0, 0x1c, 0x7b, 0x21, 0x65, 0x96, 0x20],
    );
    data.extend_from_slice(&native_dual_ciip_upper()[499..580]);
    data.extend_from_slice(&[
        0xc9, 0x80, 0x6a, 0xd1, 0x6a, 0x86, 0xf6, 0x12, 0x40, 0x66, 0x60, 0x5d, 0xc8, 0x1f, 0x60,
        0x65, 0x40, 0x72, 0x1f, 0xe0, 0xf9, 0x3e, 0x08, 0x9c, 0x8a, 0x92, 0xd4, 0x16, 0xa1, 0xb2,
        0xe7, 0x80, 0x66, 0x16, 0x87, 0x8d, 0xe9, 0x40, 0x29, 0x87, 0x6b, 0x7c, 0x7b, 0x8e, 0xcf,
        0x31, 0xc8, 0x68, 0xb8, 0xb4, 0x25, 0xc9, 0xdb, 0x8a, 0x46,
    ]);
    data
}

// VTM 24.0 BinEncoder_Std, B slice, QP 35. Replace only layer 3's
// first CABAC payload. ColPic stays at L1[1] and layer 0 is scaled.
#[derive(Clone, Copy)]
pub enum TemporalAffine {
    Const2,
    Const4,
    Amvp,
}

impl TemporalAffine {
    // SHA-256 of the three upper Y/Cb/Cr pictures from DecoderApp -p 2.
    pub const VTM: [(Self, &str); 3] = [
        (
            Self::Const2,
            "4b629e67ae0a10b83cfb6f553e8101498b3ed4e3d256def623d07871b10babb6",
        ),
        (
            Self::Const4,
            "f0dcfb6e261c1513c01b4550c1e7bd1511df5e39adbd1679b40dc35465304faf",
        ),
        (
            Self::Amvp,
            "ca3324914191e41e231b837c6f08139204fcf1f3464c7927709ccd8c8c7991cb",
        ),
    ];

    pub fn upper(self, disable_prof: bool) -> Vec<u8> {
        let mut data = mixed_window(temporal_dual_ciip_upper(true), 152, disable_prof);
        let payload: &[u8] = match self {
            // (0,36) uses merge index 1. Only L1 matches BR (32,56).
            Self::Const2 => &[
                0xf9, 0x3e, 0x08, 0x9c, 0x91, 0x18, 0x01, 0xd4, 0x52, 0xfd, 0xcb, 0x94, 0xf6, 0x8b,
                0x46, 0xfe, 0x94, 0x02, 0x98, 0x78, 0xf7, 0xdc, 0xa8, 0xad, 0xac, 0x61, 0xc1, 0x35,
                0xe2, 0x06, 0x74, 0x3b, 0x9e, 0xfc, 0xe8, 0xc0,
            ],
            // (16,16) selects slot 1. Only TL uses the other reference index.
            Self::Const4 => &[
                0xfa, 0xc5, 0x03, 0xce, 0xf4, 0x9f, 0xd0, 0x49, 0x30, 0x3b, 0xa8,
            ],
            // (0,0) selects the temporal predictor on L0 and padding on L1.
            // Six-parameter MVDs on L0 are (+1,0), (0,+1) and (−1,0).
            Self::Amvp => &[0xf5, 0x29, 0xe1, 0x94, 0x73, 0x89, 0xa2, 0xe5, 0x60],
        };
        data.splice(614..649, payload.iter().copied());
        data
    }
}

// Keep the AMVP bins and use a PH and slice header without TMVP.
pub fn prof_amvp_without_tmvp() -> Vec<u8> {
    let mut data = TemporalAffine::Amvp.upper(false);
    data[581..614].copy_from_slice(&mixed_dual_ciip_upper(false)[581..614]);
    data
}

// The list in the name uses the native middle picture at slot 0.
// The other list selects the base with a 62×64 scaling window.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MixedProf {
    WeightedL0,
    WeightedL1,
    DefaultL1,
    CroppedL1,
}

impl MixedProf {
    // VTM 24.0 DecoderApp -p 2. SHA-256 over all three upper pictures
    // (PROF off, on) and the number of changed luma samples at POC 0.
    pub const VTM: [(Self, [&str; 2], usize); 4] = [
        (
            Self::WeightedL0,
            [
                "de6cb1af1a6dff75c99360f05a3499e0dd2b9da66167d1fd75ed3a725e80bb3c",
                "37283ad59257f9abd8ccf5d7717f5b8e9ce69a73b30d0a14d252ae5f869793f8",
            ],
            80,
        ),
        (
            Self::WeightedL1,
            [
                "0fbb5ed2b505e0104c90ffc5995098c93ee120dc146811ca9c38ead7c1f7a25d",
                "c7e9949f3dd6cf260d3b74b07e5d8b80606e185356d6efed7782626e47fc7369",
            ],
            103,
        ),
        (
            Self::DefaultL1,
            [
                "668587485ecc807cdd472fbe0fe91f21d94044c5897b66538ffcbfb3776dd40a",
                "ab0738ab7ade52d90359917d93d22c206d3db7fc0bd08221adc338ffabb4533f",
            ],
            100,
        ),
        (
            Self::CroppedL1,
            [
                "f2aec234353256b4de50e3e885f57097c8b30a8b9ad4627104190b7d04f0f01e",
                "d760eee743884d5ad130affd3f31355a6c7d8e8de322e90d49e1dfc59d796bc5",
            ],
            103,
        ),
    ];

    pub fn upper(self, disable_prof: bool) -> Vec<u8> {
        let mut data = TemporalAffine::Const4.upper(disable_prof);
        // Exchange the two reference entries in one list. Keep ColPic
        // on layer 2 in slot 1 of the other list and preserve weight order.
        if self == Self::WeightedL0 {
            data[585] = 0xd6;
        } else {
            data[586] = 0xeb;
            data[588] = 0xa6;
        }
        match self {
            Self::DefaultL1 => {
                // Clear pps_weighted_bipred_flag, remove the three weight
                // tables and recode the POC 0 BCW bins with BinEncoder_Std.
                data[551] = 0xb8;
                for start in [1179, 888] {
                    data.splice(start..start + 3, [0x6f]);
                }
                data.splice(
                    588..625,
                    [
                        0xa1, 0xfe, 0xfa, 0xc5, 0x02, 0x0e, 0x04, 0x85, 0x2e, 0xb0, 0x65, 0x09,
                        0x35,
                    ],
                );
            }
            Self::CroppedL1 => {
                // Visible 60×58 at (2,4). Explicit zero scaling offsets
                // preserve the native ColPic and the original coded grid.
                data.splice(
                    550..558,
                    [0x0b, 0xeb, 0x90, 0x20, 0x7b, 0x21, 0x65, 0x96, 0x20],
                );
                data.splice(
                    515..540,
                    [
                        0x0d, 0x26, 0x8d, 0x40, 0x2f, 0x44, 0x6e, 0x88, 0x46, 0x88, 0x52, 0x64,
                        0x66, 0x13, 0x65, 0x63, 0x04, 0x08, 0x27, 0xaf, 0x71, 0xfd, 0xf5, 0xd8,
                        0xc4, 0x08,
                    ],
                );
            }
            Self::WeightedL0 | Self::WeightedL1 => {}
        }
        data
    }
}

// VTM 24.0 BinEncoder_Std, QP 35. At (0,0) a six-parameter AMVP
// selects the native middle picture at slot 1 on the indicated list.
// The scaled base uses slot 0 on the other list. Both later B pictures
// reference the previous upper picture on both lists (STRP, delta −1).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SpatialProf {
    L0,
    L1,
}

type LocalTranslationCase = (SpatialProf, usize, Option<usize>, bool, [&'static str; 2]);

impl SpatialProf {
    // DecoderApp -p 2. All three Y/Cb/Cr pictures with PROF off/on,
    // then the number of changed luma samples per picture.
    pub const VTM: [(Self, [&str; 2], [usize; 3]); 2] = [
        (
            Self::L0,
            [
                "843640de584f803c9e65ef25f7e178ce7f88c0b410afa12a9c7992c46c91c658",
                "2d5e1a7eb4effe61e182a1a2820e529eb7f12f538fa6112b8080e111de886df5",
            ],
            [350, 350, 350],
        ),
        (
            Self::L1,
            [
                "9ea34c7098cff6c06048e8da74c818f6343201669d9a42ed48e3a1ad302b903d",
                "a8a477a885087866ed1aabe095608747342ebaee6781d7c4e9582d8328ac1c51",
            ],
            [311, 311, 324],
        ),
    ];

    // VTM 24.0, same hash and difference convention as VTM above.
    // The indicated list is now the native STRP at POC 1 and POC 2.
    pub const LOCAL_VTM: [(Self, [&str; 2], [usize; 3]); 2] = [
        (
            Self::L0,
            [
                "01741498589c7f9355bf6a0fb57ba99e89d1a779f595d9d8b3ca3a7c6441f928",
                "354b53813fe00db1c18a154821fe9fdf0791ec428bc1bc9fa63aff085c729b14",
            ],
            [0, 422, 247],
        ),
        (
            Self::L1,
            [
                "988f7b18cbbf3aaa48e41aa21b23c4cd24cb0407b78cfc7bd20a3905d2eb63ed",
                "b8a74fb6acc9018797a5671fda40e45abe30150fbede7a5a4501054aff882049",
            ],
            [0, 478, 352],
        ),
    ];

    // VTM 24.0. Same CABAC as LOCAL_VTM, with TMVP enabled at POC 1.
    // Native L0 leaves the available temporal candidate unselected.
    // Native L1 supplies the scaled L0 predictor (−24, 28) from ColPic.
    pub const LOCAL_TEMPORAL_VTM: [(Self, [&str; 2], [usize; 3]); 2] = [
        Self::LOCAL_VTM[0],
        (
            Self::L1,
            [
                "b102010d8db9449c87fae64768a8c7616d97a6f50aecb70786060f1a3aee28ef",
                "6a56854b806203138408c6250c081f19271bb6c6aa090a8c448becddecbc6d00",
            ],
            [0, 475, 350],
        ),
    ];

    // DecoderApp 24.0 -p 2. POC 1 has no TMVP. At POC 2 both
    // lists choose temporal AMVP index 0. Only POC 2 toggles PROF.
    pub const EXPORTED_VTM: [(Self, [&str; 2], [usize; 3]); 2] = [
        (
            Self::L0,
            [
                "d7d106b165e3acc7df5a19190ad7464f5998a5ee52707aea37c5fe5bc8888776",
                "e5539651db07ff363b210e09efd087b4fdf13fc41c29142fbcaf667402728590",
            ],
            [0, 0, 464],
        ),
        (
            Self::L1,
            [
                "b17c8c1c9c1a8f7a119f1d53ff8a2e452dad9a89196d8333b8c42fb5e4c713ec",
                "beccda4595d1e45a49bf0733e5e3e11a44fc994c2f1abe29b6be1f463243c726",
            ],
            [0, 0, 513],
        ),
    ];

    // BinEncoder_Std at QP 45. Opposite MVDs on the two lists of
    // POC 1 produce (24, −28) and (−24, 28) at ColPic's (32, 32).
    pub fn exported_upper(self, disable_prof: bool) -> Vec<u8> {
        let mut data = self.local_upper(false);
        let mut header = data[884..901].to_vec();
        self.enable_tmvp_header(&mut header);
        if disable_prof {
            header[1] |= 0x80;
        }
        let (end, last): (usize, &[u8]) = match self {
            Self::L0 => (910, &[0xf5, 0x4e, 0x63, 0x56, 0xea, 0x60, 0x6d, 0x50, 0x68]),
            Self::L1 => (
                912,
                &[
                    0xf5, 0x51, 0xfb, 0xb0, 0x1d, 0x26, 0x23, 0x52, 0xd4, 0xe6, 0x80,
                ],
            ),
        };
        data[884] &= !1; // ph_mvd_l1_zero_flag
        data.splice(
            901..end,
            [
                0xf5, 0x4e, 0xd3, 0x73, 0xa5, 0x32, 0x3f, 0xad, 0x94, 0x79, 0x19, 0x05, 0xf0,
            ],
        );
        data.splice(1188..1222, header.into_iter().chain(last.iter().copied()));
        data
    }

    // DecoderApp 24.0 -p 2. Replace both POC 1 lists with the
    // same native STRP. POC 2 can use only its short-term candidate.
    pub const SHARED_STRP_VTM: [(Self, [&str; 2], [usize; 3]); 2] = [
        (
            Self::L0,
            [
                "ffcc23d1885980a98adaef54f1b66a6c7557e95f3193a451c53ca85c212b3c3e",
                "7fdd06525e84cb855f31968373906c7249715eeb0d52342d76685e7eb1fd1507",
            ],
            [0, 0, 468],
        ),
        (
            Self::L1,
            [
                "87a72fa8035ac61645e59641c0caeaa0a20ea3b80ab3605d37025045819eceb8",
                "1a09f4bc1cc66c8193a80be76523cf8fbcabd2f21fe6cbe2987c7ee6e70a6062",
            ],
            [0, 0, 540],
        ),
    ];

    pub fn shared_strp_upper(self, disable_prof: bool) -> Vec<u8> {
        let mut data = self.exported_upper(disable_prof);
        data[885..888].copy_from_slice(&[0x24, 0xd3, 0x37]);
        // The two STRPs need one extra RPL bit. The rest of the
        // weighted header now has the same alignment as POC 2.
        data.copy_within(1192..1205, 888);
        data
    }

    // VTM 24.0, OLS 2. POC 1 uses PROF on both native lists,
    // first without TMVP, then with the independent base as ColPic.
    // POC 2 selects SbCol and POC 3 Const4.
    pub const NATIVE_MIXED_VTM: [(Self, &str, &str); 2] = [
        (
            Self::L0,
            "fb141326a9dc392c27bd0515eb5ee0d9a2651d64484332d873b3724bfac83d96",
            "255ea035567679f8c02f4915b88fc5173342f935af13b712636531a3d77864b3",
        ),
        (
            Self::L1,
            "7e9535c210a3dcf3ba6e0f4b8762c09c3b1ab5d8664028311a2df9c20610c6fd",
            "3a522ea9e6e5420ecfdc619b12711ef4ad602cce6502a698b59c2ddcaff907d0",
        ),
    ];

    pub fn native_mixed_chain(self, direct_colpic: bool) -> Vec<u8> {
        let mut data = shared_tmvp_chain();
        unscale_base(&mut data);
        // Restore POC 1's mixed RPLs.
        data[884..901].copy_from_slice(&self.exported_upper(false)[884..901]);
        if self == Self::L1 {
            reverse_const4(&mut data);
        }
        if direct_colpic {
            // Enable TMVP and select the only ILRP instead of the STRP.
            let [_, direct] = self.pair(Self::L0, Self::L1);
            direct.enable_tmvp_header(&mut data[884..901]);
            if self == Self::L1 {
                // BinEncoder_Std QP 45. Change only the first affine
                // mvp_l1_flag to select candidate zero on the ST list.
                data[908..914].copy_from_slice(&[0xaa, 0xf7, 0x78, 0x1e, 0xf7, 0xe0]);
            }
        }
        data
    }

    // VTM 24.0, OLS 2. The independent layer at POC 1 uses
    // its own POC 0 in both lists. The upper layer borrows its
    // motion at (32, 32) for the short-term affine predictor.
    pub fn independent_smvd(self) -> (Vec<u8>, &'static str) {
        let mut data = self.native_mixed_chain(true);
        data[136] |= 0x04; // sps_smvd_enabled_flag on layer 0
        data[696] &= !0x08; // ph_mvd_l1_zero_flag
        // BinEncoder_Std, QP 45. The first 8×64 CU uses PRED_BI,
        // with independent MVDs (-8, 28) and (4, -4) in quarter samples.
        data.splice(
            701..726,
            [
                0x0a, 0x4d, 0x7d, 0xbf, 0xbf, 0xe0, 0x0e, 0x7f, 0xe3, 0x70, 0x8b, 0x68, 0x36, 0xd2,
                0x50, 0x1f, 0xf3, 0x67, 0xbb, 0xdb, 0x3a, 0xc0, 0x39, 0x78, 0xbe, 0x30,
            ],
        );
        let hash = match self {
            Self::L0 => "39aa50276e7bd99d8c091c51fb6cdee73b3496313980353561a21dc71135ad85",
            Self::L1 => "4739087b4d158d117259795487500cff081531f098e1060f1f1eb393dd9d14a2",
        };
        (data, hash)
    }

    fn repeated_independent_colpic(self) -> Vec<u8> {
        let mut data = self.native_mixed_chain(true);
        // At POC 2, select the independent ColPic again.
        data.copy_within(884..901, 1188);
        data
    }

    // VTM 24.0, OLS 2. The independent layer selects the intra
    // POC 0, then the inter POC 1 on the opposite list. The latter
    // supplies a nonzero temporal AMVP and a merge candidate.
    pub fn independent_tmvp(self) -> (Vec<u8>, &'static str) {
        let mut data = self.repeated_independent_colpic();
        // Enable temporal MVP and SMVD in the base SPS. Repack the
        // embedded PH and SH for POCs 1 and 2, with TMVP off at POC 3.
        data[136..142].copy_from_slice(&[0xaa, 0xfe, 0xfa, 0xec, 0x62, 0x04]);
        data[696..700].copy_from_slice(&[0x54, 0x8b, self.pair(0x58, 0x5a)[0], 0x6f]);
        data.splice(1282..1286, [0x21, 0x22, 0xd6, 0x37, 0x80]);
        data.splice(988..992, [0x25, 0x22, 0xd6, self.pair(0x9b, 0x1b)[0], 0xc0]);
        let upper = match self {
            Self::L0 => "1e5a538bf3046026055da7398fd70a78814c5d21fdce5d25c1a5a2d4914cff87",
            Self::L1 => "b7b23fc77a46a0c1aff265a39b3d8537f3925e4eba3c1f4c834140a552aebf55",
        };
        (data, upper)
    }

    // Same motion and output. POC 2 selects L1[14] as ColPic while
    // the first CU uses L0[0]. Equation (150) uses the SPS flag for
    // the repeated zero deltas even with the PPS flag clear.
    pub fn last_independent_colpic(self, pps_weighted_pred: bool) -> Vec<u8> {
        let mut data = self.repeated_independent_colpic();
        if pps_weighted_pred {
            data[154] |= 0x20;
        }
        // Remove the SPS RPL indices from POCs 1 and 3, with TMVP off.
        data[696..698].copy_from_slice(&[0x44, 0x96]);
        data[1282..1284].copy_from_slice(&[0x21, 0x25]);
        data.splice(
            988..992,
            [0x25, 0x25, 0x84, 0x3f, 0xff, 0xe3, 0xc1, 0xe6, 0xf0],
        );
        // Enable weighted prediction and TMVP. Carry both RPLs inline.
        data.splice(86..142, [0x7c, 0x1a, 0xaf, 0xef, 0xae, 0xc6, 0x20, 0x40]);
        data
    }

    // Upper three-plane digest and its first SbCol mvX at POC 2.
    pub fn split_independent_strps(self) -> [(Vec<u8>, &'static str, i32); 2] {
        let mut data = self.repeated_independent_colpic();
        data[136] |= 0x04; // sps_smvd_enabled_flag on layer 0
        // The producer keeps POC 1 on L0 but refers to POC 0 on L1.
        data.splice(990..992, [0xa5, 0x1b, 0xc0]);
        let mut temporal = self.independent_tmvp().0;
        temporal[990..993].copy_from_slice(&[0xd2, self.pair(0xa6, 0x86)[0], 0xf0]);
        let plain = self.pair(
            "967892be18930eb735908e6d771f509f8dfcbb4a2f709f2ba2317602a23d00a4",
            "db9886e5381d61542936f61bb79cf2b12c142c78296215aacd0cb47b4b05dbd5",
        )[0];
        // L1 selects intra POC 0, so enabling TMVP adds no candidate.
        let (digest, dx) = match self {
            Self::L0 => (
                "f13798816627aed9b2721bc0da82a63e308e45690a9a2e1ca5435a365e1f1648",
                0,
            ),
            Self::L1 => (plain, 48),
        };
        [(data, plain, 48), (temporal, digest, dx)]
    }

    // DecoderApp 24.0, OLS 2. With each base window, compare the
    // upper POC 1 PH PROF switch off/on and count changed luma samples
    // through the two following pictures. Both AMVP slots are native.
    pub const DEPENDENT_AMVP_VTM: [(Self, bool, [&str; 2], [usize; 4]); 4] = [
        (
            Self::L0,
            false,
            [
                "d4ed140ba1ee6c9ddad3f3d5cebb850b0031b493500079e6c94ff1f2b91aabf4",
                "acce554077dda36731f0d4613d70471d113f8e9c4cd0c1beee6c5a9ba384c418",
            ],
            [0, 515, 584, 449],
        ),
        (
            Self::L1,
            false,
            [
                "93caa73a7bd352e70a3c7e38c9a6c2adc7dce80ab806831a8d852c88767b96c1",
                "1b3ec8238b273b775cf23de8ab9572b6cf986dc2295ee7b551eb712e09757cf7",
            ],
            [0, 466, 499, 481],
        ),
        (
            Self::L0,
            true,
            [
                "500cf6f240fc4af1e998413b6c9b8c3f3c2d0536651eb89bf653093128f722da",
                "475109bb3c6c9e0f76e6cd7804b61c844503c9b27ae319b361bfc1767feb72c4",
            ],
            [0, 566, 594, 453],
        ),
        (
            Self::L1,
            true,
            [
                "8fbe60bcc61eced2f331e8c5b629bdb013b574d357a10e668b795e2c13714199",
                "1c4a1304502d1286fb17b86a6009b1bd43425de8be22d07898a69cd8004d7d04",
            ],
            [0, 509, 558, 514],
        ),
    ];

    pub fn dependent_amvp_chain(self, scaled_base: bool, disable_prof: bool) -> Vec<u8> {
        let mut data = self.native_mixed_chain(false);
        if scaled_base {
            data[152..161].copy_from_slice(&LEFT_WINDOW);
        }
        // Select layer 2 instead of layer 0 at the same POC and slot.
        self.dependent_colpic_header(&mut data[884..901]);
        if disable_prof {
            data[885] |= 0x80; // ph_prof_disabled_flag
        }
        data
    }

    fn dependent_colpic_header(self, header: &mut [u8]) {
        let prefix = match self {
            Self::L0 => [0xd4, 0x24, 0xd5, 0x0d],
            Self::L1 => [0xd4, 0x25, 0x49, 0xad],
        };
        header[..4].copy_from_slice(&prefix);
        header[4..].copy_from_slice(&[
            0xec, 0x24, 0x80, 0xcc, 0xc0, 0xbb, 0x90, 0x3e, 0xc0, 0xca, 0x80, 0xe4, 0x6f,
        ]);
    }

    // VTM 24.0, OLS 2. POC 3 uses the middle layer's field.
    // POC 4 uses POC 3 as ColPic on the same list as the STRP.
    pub const DEPENDENT_EXPORT_VTM: [(Self, [&str; 2]); 2] = [
        (
            Self::L0,
            [
                UNSCALED_MIDDLE,
                "bb182ae1c3002e53734e66425220b5e7fb92f96f144ce0e24214ad577bea6383",
            ],
        ),
        (
            Self::L1,
            [
                UNSCALED_MIDDLE,
                "65f2d0cb8059fa108ffd4d19347eb80c26b94c40c3024ca74e1d344d74b22038",
            ],
        ),
    ];

    pub fn dependent_export_chain(self) -> Vec<u8> {
        let mut data = mixed_export_chain(true);
        self.dependent_colpic_header(&mut data[1482..1499]);
        data[1483] |= 0x80; // ph_prof_disabled_flag
        if self == Self::L1 {
            reverse_const4(&mut data);
        }
        data
    }

    // VTM 24.0, OLS 2. Select layer 2 at slot 5 on the indicated
    // list. The same merge index 0 picks Const6 on L0 (missing
    // centre) and SbCol on L1. POC 4 uses this upper PU as ColPic.
    // Each order is decoded with both native and scaled production.
    pub const DEPENDENT_MERGE_VTM: [(Self, bool, [&str; 2]); 4] = [
        (
            Self::L0,
            false,
            [
                UNSCALED_MIDDLE,
                "74ee74628b2d720429bbc764a7582095ef6a000ab5d276448fe41ebec9f41e13",
            ],
        ),
        (
            Self::L1,
            false,
            [
                UNSCALED_MIDDLE,
                "3857e5dabf25439c00c146649ddfc31034f1fcae422736557f3215b945c1a93e",
            ],
        ),
        (
            Self::L0,
            true,
            [
                RETAINED_TMVP_HASHES[0],
                "0de24106cc6b7c883649720072774444992f86c929fa28f14a8543d7950f3bc2",
            ],
        ),
        (
            Self::L1,
            true,
            [
                RETAINED_TMVP_HASHES[0],
                "d9f99dccdf430f1e3df37963255beecf3382fe724014dc76fd3aa2cf7599b473",
            ],
        ),
    ];

    pub fn dependent_merge_chain(self, scaled_base: bool) -> Vec<u8> {
        // Change the two 15-entry lists to one STRP and 29 ILRPs
        // naming layer 2. Keep the weighted CABAC payload intact.
        let mut current = RepeatedIlrp::DirectSbCol.payload();
        current.splice(
            ..41,
            [
                0xd4, 0xa0, 0x85, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x04, 0x1d, 0x55, 0x55,
                0x55, 0x55, 0x55, 0x55, 0x54, 0x78, 0xf4, 0xcd, 0xc0, 0x01, 0x80, 0x02, 0xc2, 0x48,
                0x0c, 0xcc, 0x0b, 0xac, 0x24, 0x80, 0xcc, 0xc0, 0xbb, 0x00, 0x02, 0x00, 0x01, 0x03,
                0xec, 0x0c, 0xa8, 0x0e, 0x46, 0xf0,
            ],
        );
        if self == Self::L1 {
            current[2] = 0x83;
            current[3..10].fill(0xaa);
            current[10..12].copy_from_slice(&[0x08, 0x55]);
            current[20] = 0xf0;
        }
        let mut data = mixed_const4_chain(&current, false);
        if !scaled_base {
            unscale_base(&mut data);
        }
        data
    }

    const TRANSLATED_MIDDLE_X: &str =
        "5e160750452b7bd1357223a368046c3ae1e36ec634ff701f1e157e1f7b0ff73d";
    const SHIFTED_MIDDLE_X: &str =
        "2b30d0152608a33dac0adfa01265b7580be34ae834ba792119b62612b564a43c";

    // VTM 24.0, OLS 2. Luma translation and ph_prof_disabled_flag
    // at POC 3, followed by the middle and upper output digests.
    pub const TRANSLATED_MERGE_VTM: [(Self, [i32; 2], bool, [&str; 2]); 9] = [
        (
            Self::L0,
            [2, 0],
            true,
            [
                Self::TRANSLATED_MIDDLE_X,
                "bf196e328aae9325910fb7ef6c5e2e1389629be934d10c5ad0db791f5a142e0d",
            ],
        ),
        (
            Self::L1,
            [2, 0],
            true,
            [
                Self::TRANSLATED_MIDDLE_X,
                "7b97f5443d2822b1039222336f2204489bf271cca5ed2bf66284b6e4f99173ff",
            ],
        ),
        (
            Self::L0,
            [0, 2],
            false,
            [
                "823485912311ec31740600071009604a12ecec88ddcb5428ef4f94f2e39391aa",
                "1644856495099f0e9fe324808cc8c516075f48fe01b1ddc1abb5c32fb36cd179",
            ],
        ),
        (
            Self::L1,
            [2, 2],
            false,
            [
                "7ae7132d5b8dffbfdfd09d3827b54b9f0791ca3a57ef9987a75a065461f14b54",
                "89b85c056db9addbc0519ec38c12bc5e195c4b8d2f0b4f2f751583c78de8bb38",
            ],
        ),
        (
            Self::L0,
            [-2, 0],
            true,
            [
                Self::SHIFTED_MIDDLE_X,
                "a7d7e78d5ec070060cd292276710a0e0ef1c8cc184da663c20d45d435bfb7d1c",
            ],
        ),
        (
            Self::L0,
            [-2, 0],
            false,
            [
                Self::SHIFTED_MIDDLE_X,
                "97b4fe4d23bd5bff533b5aa1b9cbdde07e031cc9cb3fce4208dbf8f9af1a6c23",
            ],
        ),
        (
            Self::L1,
            [-2, 0],
            false,
            [
                Self::SHIFTED_MIDDLE_X,
                "c514158c6fd0cdc1e6b4e3fe3fa95753095eff389f2533f4a70ace51647bae22",
            ],
        ),
        (
            Self::L0,
            [0, -2],
            false,
            [
                "e15338763402663216e016e547fdbbd5a2f1bbcdd3dbb31f27f1c951e5345485",
                "a3cfe358bec8e4eb4cb7bf0d3f43a6fa2e1037ad59f86a0e3188cb9d247fcb80",
            ],
        ),
        (
            Self::L0,
            [-2, -2],
            false,
            [
                "f1065436d5958126691d6a89d75a6cf3b3607e2735b5ffed079958a0edb1a50c",
                "34e8feddb411cd64137f13af1d4c06a4be69b8b8187304167a4d14cdd873ce8a",
            ],
        ),
    ];

    pub fn translated_merge_variants(
        self,
        offset: [i32; 2],
        disable_prof: bool,
    ) -> impl Iterator<Item = Vec<u8>> {
        let original = self.translated_dependent_merge_chain(offset, disable_prof);
        let enabled = (offset == [-2, 0]).then(|| {
            let mut data = original.clone();
            enable_middle_smvd(&mut data);
            data
        });
        std::iter::once(original).chain(enabled)
    }

    fn translated_dependent_merge_chain(
        self,
        translation: [i32; 2],
        disable_prof: bool,
    ) -> Vec<u8> {
        let mut data = self.dependent_merge_chain(true);
        if !disable_prof {
            data[1483] &= !0x80; // ph_prof_disabled_flag at POC 3
        }
        // POCs 0 and 4 bind only layer 2 as a direct source so that
        // the shifted base is used only by the ColPic producer.
        data[585..614].copy_from_slice(&MIDDLE_ONLY_AT_POC_ZERO);
        let start = data.len() - 28;
        Self::L0.dependent_colpic_header(&mut data[start..start + 17]);
        data[start] |= 1; // ph_mvd_l1_zero_flag
        data[start + 3] |= 0x20; // sh_collocated_from_l0_flag
        // The 64×64 base window keeps its size. Recode the PPS last
        // because a translation on both axes adds one byte.
        let pps: &[u8] = match translation {
            [2, 0] => &SHIFTED_WINDOW_X,
            [0, 2] => &[0x0b, 0xa6, 0xb8, 0x02, 0x07, 0xb2, 0x16, 0x59, 0x62],
            [2, 2] => &[0x0a, 0x9a, 0x6b, 0x80, 0x20, 0x7b, 0x21, 0x65, 0x96, 0x20],
            [-2, 0] => &[0x0a, 0xd6, 0xb8, 0x02, 0x07, 0xb2, 0x16, 0x59, 0x62],
            [0, -2] => &[0x0b, 0xb4, 0xb8, 0x02, 0x07, 0xb2, 0x16, 0x59, 0x62],
            [-2, -2] => &[0x0a, 0xd3, 0x4b, 0x80, 0x20, 0x7b, 0x21, 0x65, 0x96, 0x20],
            _ => panic!("unavailable base window"),
        };
        data.splice(152..161, pps.iter().copied());
        data
    }

    // VTM 24.0, OLS 2. The upper PU at POC 3 shares the middle
    // ColPic's translated base at one active slot. Slot 2 is unused.
    pub const SHARED_BASE_VTM: [(Self, i32, usize, [&str; 2]); 10] = [
        (
            Self::L0,
            2,
            14,
            [
                Self::TRANSLATED_MIDDLE_X,
                "d1ac7984a0a37f62abaf3301608b3258f95c74c8385e4cb005efda0c4589c6b5",
            ],
        ),
        (
            Self::L1,
            2,
            14,
            [
                Self::TRANSLATED_MIDDLE_X,
                "384389218a7a2d73e99c31b99903b124ffa32a986cea9033f0cb45955cd3a3c4",
            ],
        ),
        (
            Self::L0,
            2,
            0,
            [
                Self::TRANSLATED_MIDDLE_X,
                "deafa95e0791aebb31612e1701587c561cab4101f70992850076b988f346edf8",
            ],
        ),
        (
            Self::L1,
            2,
            0,
            [
                Self::TRANSLATED_MIDDLE_X,
                "9643f5a83ffd5f714600f9eaab68664deec550c4bcfbaaf1fa98869b51f28f01",
            ],
        ),
        (
            Self::L0,
            2,
            2,
            [
                Self::TRANSLATED_MIDDLE_X,
                "bf196e328aae9325910fb7ef6c5e2e1389629be934d10c5ad0db791f5a142e0d",
            ],
        ),
        (
            Self::L0,
            -2,
            14,
            [
                Self::SHIFTED_MIDDLE_X,
                "5486c4600370b021745c7571eadff94b5146f36158ca540ebe090b0081d76be9",
            ],
        ),
        (
            Self::L1,
            -2,
            14,
            [
                Self::SHIFTED_MIDDLE_X,
                "61b38aac0b6c19b0243d81419997dbf6196b35d84b9a73d795348f716b42173e",
            ],
        ),
        (
            Self::L0,
            -2,
            0,
            [
                Self::SHIFTED_MIDDLE_X,
                "43b39f1120d1a9ce3e6010c2bc49999cbf6709ba1a3ae87c1cf83b4cac035847",
            ],
        ),
        (
            Self::L1,
            -2,
            0,
            [
                Self::SHIFTED_MIDDLE_X,
                "6cb497c7a5f28b0eadafc27cf95f90fb4c987758c6d713158106273199ac200e",
            ],
        ),
        (
            Self::L1,
            -2,
            2,
            [
                Self::SHIFTED_MIDDLE_X,
                "c514158c6fd0cdc1e6b4e3fe3fa95753095eff389f2533f4a70ace51647bae22",
            ],
        ),
    ];

    pub fn shared_translated_base(self, left: i32, slot: usize) -> Vec<u8> {
        // Enable PROF for the leading-slot cases. Recode only the
        // chosen ilrp_idx from ue(1) to ue(0) and realign the weighted
        // slice header. Its 15+15 active slots and CABAC stay intact.
        assert!(slot < 15);
        let mut data = self.translated_dependent_merge_chain([left, 0], slot != 0);
        let header = &mut data[1480..1530];
        let bit = self.pair(38, 106)[0] + 4 * slot;
        let start = bit / 8;
        let one = 0x80 >> (bit % 8);
        let prefix = (header[start] & !(one - 1)) | one;
        for i in start..header.len() - 1 {
            header[i] = header[i] << 2 | header[i + 1] >> 6;
        }
        header[start] = prefix | (header[start] & (one - 1));
        header[49] <<= 2;
        data
    }

    // VTM 24.0. Direct list, translated ILRP slot, local STRP
    // ColPic slot (None disables TMVP), SPS SMVD, and YUV hashes.
    // With SMVD enabled, one list contains only same-POC ILRPs.
    pub const LOCAL_TRANSLATION_VTM: [LocalTranslationCase; 6] = [
        (
            Self::L0,
            0,
            Some(1),
            false,
            [
                Self::TRANSLATED_MIDDLE_X,
                "8293f9fc51508f1fa6ee337c9f21fc6086eeb3c03d2ba8da8b04ca83f04bff72",
            ],
        ),
        (
            Self::L1,
            14,
            Some(0),
            false,
            [
                Self::SHIFTED_MIDDLE_X,
                "74be0539e7718a09cb65f787624d5c715e67744cab59f8b53f514f008ec92b87",
            ],
        ),
        (
            Self::L0,
            14,
            None,
            false,
            [
                Self::TRANSLATED_MIDDLE_X,
                "dbe19cca365ea49cef84d6a763b21d94a6cefa7970be56cf971a4a6973931904",
            ],
        ),
        (
            Self::L1,
            0,
            None,
            false,
            [
                Self::SHIFTED_MIDDLE_X,
                "8a978caed571f7cd7de8e1c3bf76c17f08bc0a1052c7d274e53a0dddcbadef05",
            ],
        ),
        (
            Self::L1,
            0,
            Some(0),
            true,
            [
                Self::SHIFTED_MIDDLE_X,
                "b71a4bc06d3cbec19d055d878276b7ee64567861d04afabb1d964917096e63cf",
            ],
        ),
        (
            Self::L0,
            0,
            None,
            true,
            [
                Self::TRANSLATED_MIDDLE_X,
                "24a013582fa71cc6a4b5f0d49ad1ae40f0e0e0a8e12fc40ac9edefd83ed61f35",
            ],
        ),
    ];

    pub fn local_translation(self, slot: usize, col: Option<usize>, smvd: bool) -> Vec<u8> {
        let mut data = self.shared_translated_base(self.pair(2, -2)[0], slot);
        let header = &mut data[1480..1530];
        header[3] |= 0x80; // ph_prof_disabled_flag
        // POC 3. Replace the middle ILRP ColPic at index 5 with
        // an STRP in the opposite list, or remove the selection.
        // Preserve the weights and CABAC payload after byte alignment.
        let shift = match col {
            Some(0) => {
                header[22] = self.pair(0xcb, 0xdb)[0];
                4
            }
            Some(1) => {
                assert!(self == Self::L0);
                // Repeat L1[0] with abs_delta_poc_st = 0, then
                // select L1[1] instead of L1[0].
                header[13] = 0x6d;
                header[20..23].copy_from_slice(&[0x47, 0x8f, 0x13]);
                4
            }
            None => {
                header[2] &= !0x04; // ph_temporal_mvp_enabled_flag
                header[22] = 0xcd;
                6
            }
            _ => unreachable!(),
        };
        for i in 23..header.len() - 1 {
            header[i] = header[i] << shift | header[i + 1] >> (8 - shift);
        }
        data.remove(1529);
        if smvd {
            data[534] |= 0x40; // sps_smvd_enabled_flag on layer 3
        }
        data
    }

    // Index 4 with one entry per list selects zero padding at POC 3.
    pub const DEPENDENT_ZERO_VTM: [(Self, &str); 2] = [
        (
            Self::L0,
            "3ee75494f9d6ce4cf3662b73dc0b1f9cc281faedc93955c44c0f3cea0ec64a4d",
        ),
        (
            Self::L1,
            "7658702c83741b4919f54c220f8c8ab92e1955051aeba14294afdd12b32afc30",
        ),
    ];

    pub fn dependent_zero_chain(self) -> Vec<u8> {
        let mut data = self.native_mixed_chain(false);
        let start = data.len() - if self == Self::L0 { 28 } else { 29 };
        let ph = data[start]; // preserve ph_mvd_l1_zero_flag
        self.dependent_colpic_header(&mut data[start..start + 17]);
        data[start] = ph;
        data[start + 1] |= 0x80; // ph_prof_disabled_flag
        data
    }

    pub fn local_temporal_upper(self, disable_prof: bool) -> Vec<u8> {
        let mut data = self.local_upper(disable_prof);
        self.enable_tmvp_header(&mut data[884..901]);
        data
    }

    pub fn enable_tmvp_header(self, header: &mut [u8]) {
        header[0] |= 0x04;
        let col = if self == Self::L0 { 0xb7 } else { 0x37 };
        header[3..].copy_from_slice(&[
            col, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xee, 0x40, 0xfb, 0x03, 0x2a, 0x03, 0x91, 0xbc,
        ]);
    }

    pub fn pair<T>(self, native: T, scaled: T) -> [T; 2] {
        match self {
            Self::L0 => [native, scaled],
            Self::L1 => [scaled, native],
        }
    }

    // POC 1 is a weighted B slice recoded with BinEncoder_Std at QP 45.
    // One entry per list. The six-parameter AMVP uses the STRP at −1
    // and the scaled base ILRP. POC 2 keeps the original GPM payload.
    pub fn local_upper(self, disable_prof: bool) -> Vec<u8> {
        let mut data = Self::L0.upper(false);
        let ([ph, a, b], cabac): ([u8; 3], &[u8]) = match self {
            Self::L0 => (
                [0xd1, 0x24, 0xd6],
                &[0xf5, 0x4e, 0x63, 0x56, 0xed, 0xdd, 0xd6, 0x45, 0xd6],
            ),
            Self::L1 => (
                [0xd0, 0x25, 0xa6],
                &[
                    0xf5, 0x51, 0xfb, 0xb0, 0x1d, 0x29, 0x16, 0xed, 0xf9, 0x9e, 0x40,
                ],
            ),
        };
        data[1176..1181].copy_from_slice(&[a, b, 0x6c, 0x0d, 0xe0]);
        let header = [
            ph, a, b, 0x6f, 0x61, 0x24, 0x06, 0x66, 0x05, 0xdc, 0x81, 0xf6, 0x06, 0x54, 0x07, 0x23,
            0x78,
        ];
        data.splice(884..901, header.into_iter().chain(cabac.iter().copied()));
        if disable_prof {
            data[885] |= 0x80;
        }
        data
    }

    pub fn direct_smvd(self, disable_prof: bool) -> Vec<u8> {
        let mut data = self.upper(disable_prof);
        // The L1 variant omits sps_sbtmvp_enabled_flag.
        data[534] |= self.pair(0x40, 0x80)[0]; // sps_smvd_enabled_flag
        data
    }

    pub fn upper(self, disable_prof: bool) -> Vec<u8> {
        let mut data = prof_amvp_without_tmvp();
        match self {
            Self::L0 => {
                // PH explicitly disables TMVP. Keep ph_mvd_l1_zero_flag.
                if disable_prof {
                    data[584] |= 0x40;
                }
                for start in [884, 1175] {
                    data[start..start + 5].copy_from_slice(&[0x24, 0xd3, 0x36, 0x06, 0xf0]);
                }
                data.splice(
                    614..623,
                    [0xf5, 0x34, 0x0a, 0xdd, 0xb1, 0x46, 0x85, 0x53, 0xa0, 0x1c],
                );
            }
            Self::L1 => {
                // Disable TMVP in the SPS and remove the flag from all
                // three picture headers. Signal the nonzero MVDs on L1.
                for start in [883, 1174] {
                    data[start..start + 6].copy_from_slice(&[0xd2, 0x49, 0xa6, 0x6c, 0x0d, 0xe0]);
                }
                let ph = if disable_prof { 0xa3 } else { 0x23 };
                data.splice(
                    584..623,
                    [
                        ph, 0xe9, 0xf5, 0x48, 0xdf, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xea, 0x33, 0x01,
                        0x4a, 0x80, 0xf9, 0xe4, 0x0f, 0xb0, 0x32, 0xa0, 0x39, 0x14, 0xa8, 0x0d,
                        0xcc, 0x04, 0x78, 0xff, 0xf5, 0x2f, 0x79, 0x58, 0xb2, 0xae, 0xa4, 0xac,
                        0x32, 0xd1, 0x06,
                    ],
                );
                data.splice(533..540, [0xf2, 0x3f, 0xbe, 0xbb, 0x18, 0x81]);
            }
        }
        data
    }
}

// VTM 24.0 BinEncoder_Std, B slice at QP 45. The POC 1 CIIP and
// following affine merge inherit L0[0] (scaled base) and L1[0]
// (previous upper). Keep both weights and POC 2's GPM payload.
pub fn mixed_spatial_ciip_upper() -> Vec<u8> {
    let mut data = SpatialProf::L1.local_upper(false);
    data[884] |= 0x01; // ph_mvd_l1_zero_flag
    data.splice(
        901..912,
        [
            0xfa, 0x08, 0x07, 0x1d, 0x6b, 0x7f, 0xd7, 0xe0, 0x63, 0xd0, 0x7c, 0x9a, 0x22, 0x69,
            0x1c, 0xad, 0xd9, 0x3c, 0xc1, 0x50, 0xcd, 0x74, 0x1c, 0x3b, 0x3f, 0xa9, 0x2e, 0x00,
            0xdf, 0xa1, 0x6a, 0xa8, 0xd2, 0xb0, 0xd5, 0x80,
        ],
    );
    data
}

// DecoderApp -p 2, all three upper Y/Cb/Cr pictures.
pub const MIXED_SPATIAL_CIIP_HASH: &str =
    "ec3989ab849d1491bfa871c74c20eb364c1d2c2ef19508d49af402d4bcb0043d";

// VTM 24.0 BinEncoder_Std at QP 45. The two payloads differ only
// in the CIIP merge index at (24,0). The next 32×32 CU uses regular
// merge in both. DecoderApp -p 2 checks all three upper pictures.
pub const MIXED_TEMPORAL_CIIP_VTM: [(bool, &str); 2] = [
    (
        false,
        "30be4cf2086e83f989895cf3eaae67cf13d30c97a829ac805f34e6e6a40a8f85",
    ),
    (
        true,
        "57512af01cf50556957ace9212855c312cce41f9d0559f0aa67ceb57fab118ae",
    ),
];

pub fn mixed_temporal_ciip_upper(temporal: bool) -> Vec<u8> {
    let mut data = mixed_spatial_ciip_upper();
    SpatialProf::L1.enable_tmvp_header(&mut data[884..901]);
    let tail = if temporal {
        [
            0xa4, 0x5d, 0x82, 0x68, 0x9e, 0xec, 0x9e, 0x60, 0xa8, 0x63, 0x3a, 0x14, 0x7b, 0x3f,
            0xba, 0x03, 0x9f, 0x37, 0xb6, 0xd5, 0x51, 0xb6, 0x35, 0x5a,
        ]
    } else {
        [
            0x9a, 0x22, 0x39, 0xcb, 0xbb, 0x27, 0x98, 0x2a, 0x19, 0xad, 0x0b, 0x0d, 0x85, 0x42,
            0xe0, 0x35, 0x6f, 0xd0, 0xb5, 0x54, 0x6d, 0x91, 0x56, 0x80,
        ]
    };
    data.splice(912..937, tail);
    data
}

// DecoderApp 24.0 -p 2. Native L1 ColPic, scaled L0 SbCol
// after CIIP. At POC 1 only L0 is available at the centre.
pub const MIXED_SBCOL_HASH: &str =
    "ec8b68416bdd1bab9351e021317f8603c1daa3c9c1a170fafea3d02a48248dd6";

pub fn mixed_sbcol_upper() -> Vec<u8> {
    let mut data = mixed_spatial_ciip_upper();
    data[885] |= 0x80; // Disable PROF.
    SpatialProf::L1.enable_tmvp_header(&mut data[884..901]);
    data
}

// VTM 24.0 BinEncoder_Std, QP 45. POC 2 has native L0, scaled
// L1 and A1 displacement (−21, −2) from the preceding CIIP.
pub const DISPLACED_SBCOL_HASH: &str =
    "7994cd948af9c4833939552b444a8122618c87a0d292b854ba6b9d533b5f575e";

pub fn displaced_sbcol_upper() -> Vec<u8> {
    let mut data = SpatialProf::L0.exported_upper(false);
    data.splice(
        1205..1214,
        [
            0xfa, 0x08, 0x07, 0x1d, 0x6b, 0x5d, 0x5b, 0xde, 0x8a, 0x14, 0x42, 0x8f, 0xe5, 0xe1,
            0xe8, 0xe7, 0x3d, 0xd9, 0x3c, 0xc1, 0x50, 0xcd, 0x74, 0x1c, 0x3b, 0x3f, 0xa9, 0x2e,
            0x00, 0xdf, 0xa1, 0x6a, 0xa8, 0xd2, 0xb0, 0xd5, 0x80,
        ],
    );
    data
}

// VTM 24.0 BinEncoder_Std at QP 45. The right-hand skip CU
// inherits six-parameter motion from the left after SbCol. Both
// lists have non-constant motion. Only native L0 can use PROF.
pub const INHERITED_MIXED_HASHES: [&str; 2] = [
    "520c9be9fd024645744dfa6eb36d8e7c9f3d97ed1d974a0729beb65f41f948f2",
    "7a5788439b7eb520be0489f02c52f8a4071735adf6bb14fd8868fec15031ee99",
];

pub fn inherited_mixed_upper(disable_prof: bool) -> Vec<u8> {
    let mut data = SpatialProf::L0.local_temporal_upper(disable_prof);
    data[884] &= !1; // ph_mvd_l1_zero_flag
    data.splice(
        901..910,
        [
            0xf5, 0x4e, 0xd3, 0x73, 0xa5, 0x32, 0x3f, 0xad, 0xf0, 0x8e, 0x54, 0xf2, 0xcc,
        ],
    );
    data
}

// VTM 24.0, OLS 2. Recode just the final B slice data at QP 45.
// (16,16) selects Const4 after SbCol and Const1–3. Its bottom-right
// corner uses both of ColPic's opposite vectors at (32,32).
pub const MIXED_CONST4_HASHES: [&str; 2] = [
    "8763462f1b46957c85cc85aff5ea062191503ff86940c32df0a9bad3f15bef2c",
    "be27c4f69faad4189907418823fdc4511d16dd4b46b2ead121de259d202ffa32",
];

const CONST4_CABAC: [u8; 11] = [
    0xfa, 0xe9, 0x56, 0xcf, 0xaf, 0x45, 0xf0, 0xc3, 0x29, 0xd4, 0x80,
];

pub fn mixed_const4_upper(disable_prof: bool) -> Vec<u8> {
    let mut data = SpatialProf::L0.exported_upper(disable_prof);
    data.splice(1205..1214, CONST4_CABAC);
    data
}

// Both native lists name the preceding upper picture. TMVP uses L0[0].
pub const SHARED_TMVP_HEADER: [u8; 17] = [
    0xd4, 0x24, 0xd3, 0x5b, 0xd8, 0x49, 0x01, 0x99, 0x81, 0x77, 0x20, 0x7d, 0x81, 0x95, 0x01, 0xc8,
    0xde,
];

pub const SHARED_TMVP_HASHES: [&str; 2] = [
    "c41c4175d6ee890243fe179d30740d90ac73258990e19121b679e3c3554a28cb",
    "fe87d328ea0a02b33e90b7f588e7bdf71645ff3e8572974f9789331f87a0f453",
];

fn append_const4(data: &mut Vec<u8>, poc: u8) {
    let next = data.len();
    data.extend_from_within(972..1205);
    data[next + 13] = (poc << 2) | 2;
    data[next + 119] = poc;
    data[next + 215] = poc;
    data.extend_from_slice(&CONST4_CABAC);
}

// VTM 24.0, OLS 2. Insert a native SbCol picture before Const4.
// The last AU keeps the mixed RPLs, with all three POCs advanced.
pub fn shared_tmvp_chain() -> Vec<u8> {
    let mut data = SpatialProf::L0.shared_strp_upper(false);
    append_const4(&mut data, 3);
    // QP 45. Quad split, then four 32×32 skip CUs selecting SbCol.
    data.splice(
        1188..1214,
        SHARED_TMVP_HEADER.into_iter().chain([0xf9, 0x4e, 0xd2]),
    );
    data
}

// VTM 24.0, OLS 2. At POC 3, L1[0] is the scaled base and
// L1[1] is inactive. Keep POC 1 for POC 4 or name a missing POC 5.
pub const RETAINED_TMVP_HASHES: [&str; 2] = [
    "c46e9bb3984036400698dd3623aeee1b93496e84f99f03eecae31875347edd52",
    "a142d000a1f8491846456eb93f1c8ad6a60bf64a9d99c9fdb4dd236247c15653",
];

pub fn inactive_tmvp_chain(keep: bool) -> Vec<u8> {
    let mut data = shared_tmvp_chain();
    let end = data.len() - CONST4_CABAC.len();
    let delta = if keep { 0x72 } else { 0x62 };
    data.splice(
        end - 17..end,
        [
            0xd5, 0x24, 0xde, delta, 0xde, 0xc2, 0x48, 0x0c, 0xcc, 0x0b, 0xb9, 0x03, 0xec, 0x0c,
            0xa8, 0x0e, 0x46, 0xf0,
        ],
    );
    if keep {
        append_const4(&mut data, 4);
        let end = data.len() - CONST4_CABAC.len();
        data[end - 17..end].copy_from_slice(&[
            0xd5, 0x24, 0x75, 0xad, 0xec, 0x24, 0x80, 0xcc, 0xc0, 0xbb, 0x90, 0x3e, 0xc0, 0xca,
            0x80, 0xe4, 0x6f,
        ]);
    }
    data
}

// VTM 24.0, OLS 2. POC 3 selects an STRP behind a scaled ILRP
// as ColPic. POC 4 uses the original POC 3 field, including its
// nonzero reference indices. The middle layer matches RETAINED_TMVP_HASHES.
pub const MIXED_SLOT_VTM: [(bool, &str); 2] = [
    (
        false,
        "9003de8f8fa0efb9510c9a6584dec88b7150e0aad17fdad2067ca39cf7b6623d",
    ),
    (
        true,
        "49551970015ffc79184bbd873d00ad97299993f2c9b4b61c480c5a0f1122e1a0",
    ),
];

pub fn mixed_slot_chain(full: bool) -> Vec<u8> {
    let current: &[u8] = if full {
        // Both lists have 15 active and 14 inactive slots. ColPic is
        // L0[14]. All six explicit CUs select index 14 in both lists.
        &[
            0xd4, 0x20, 0xf6, 0x75, 0x55, 0x55, 0x54, 0x50, 0xb2, 0x08, 0x16, 0x41, 0x02, 0xc8,
            0x20, 0x59, 0x04, 0x0b, 0x0f, 0x32, 0xaa, 0xaa, 0xaa, 0xa2, 0x85, 0x90, 0x40, 0xb2,
            0x08, 0x16, 0x41, 0x02, 0xc8, 0x20, 0x5c, 0x78, 0xf4, 0x7b, 0x70, 0x00, 0x20, 0x00,
            0x30, 0x92, 0x03, 0x33, 0x02, 0xec, 0x00, 0x08, 0x00, 0x04, 0x0f, 0xb0, 0x32, 0xa0,
            0x39, 0x1b, 0xc0, 0xfa, 0xe9, 0x65, 0x7f, 0xf8, 0x6f, 0xf9, 0x6f, 0x87, 0xf3, 0x47,
            0xf5, 0xa3, 0xff, 0xcb, 0xbe, 0xed, 0x1f, 0x55, 0x5f, 0x95, 0x8f, 0x5c, 0x2c, 0xf6,
            0x93, 0xea, 0xc2, 0x7c, 0xc8, 0xf8, 0xd1,
        ]
    } else {
        // L1[1] is ColPic and carries the explicit weight. Alternate
        // between the scaled base and POC 1 in the six explicit CUs.
        &[
            0xd5, 0x24, 0xde, 0x7a, 0x13, 0x7b, 0x09, 0x20, 0x33, 0x30, 0x2e, 0xa9, 0x03, 0xec,
            0x0c, 0xa8, 0x0e, 0x46, 0xf0, 0xfa, 0xe9, 0x56, 0x63, 0x70, 0x0f, 0x3e, 0xbc, 0xa3,
            0x1b, 0x0c, 0x80,
        ]
    };
    mixed_const4_chain(current, full)
}

fn mixed_const4_chain(current: &[u8], col_from_l1: bool) -> Vec<u8> {
    let mut data = shared_tmvp_chain();
    let original = data.split_off(data.len() - 28);
    data.extend_from_slice(current);
    append_const4(&mut data, 4);
    // Keep POC 3 as ColPic on the same list as the leading STRP.
    if col_from_l1 {
        reverse_const4(&mut data);
    } else {
        data.splice(data.len() - 28.., original);
    }
    data
}

fn reverse_const4(data: &mut Vec<u8>) {
    data.splice(
        data.len() - 28..,
        [
            0xd4, 0x25, 0xa6, 0x37, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xee, 0x40, 0xfb, 0x03, 0x2a,
            0x03, 0x91, 0xbc, 0xfa, 0xe9, 0x5f, 0x56, 0x21, 0x32, 0x6f, 0xc3, 0xcc, 0x51, 0xc0,
            0xc0,
        ],
    );
}

const UNSCALED_MIDDLE: &str = "ba579d737884b9595ab368c189fbe556cba2ef8783906bb00d541d811d4f8ded";

fn unscale_base(data: &mut [u8]) {
    // All four base PPS scaling offsets are zero.
    assert_eq!(data[152..161], LEFT_WINDOW);
    data[152..161].copy_from_slice(&[0x0b, 0xeb, 0x80, 0x20, 0x7b, 0x21, 0x65, 0x96, 0x20]);
}

// VTM 24.0, OLS 2. POC 3 disables TMVP and PROF and predicts
// four 32×32 CUs from POC 2 and the native base. POC 4 selects
// POC 3 as ColPic and uses both the ST and LT motion at (32,32).
pub const MIXED_EXPORT_VTM: [&str; 2] = [
    UNSCALED_MIDDLE,
    "22300ef692988cdf4b136406b8628b4cf7002b3806fb41d170002117ae5a6198",
];

pub fn mixed_export_chain(mmvd: bool) -> Vec<u8> {
    let mut data = mixed_const4_chain(
        &[
            0xd0, 0xa4, 0xd6, 0x6f, 0x61, 0x24, 0x06, 0x66, 0x05, 0xdc, 0x81, 0xf6, 0x06, 0x54,
            0x07, 0x23, 0x78, 0xf5, 0x1b, 0x57, 0xe1, 0x3e, 0x5a, 0x1e, 0x06, 0x51,
        ],
        false,
    );
    unscale_base(&mut data);
    if !mmvd {
        // Remove ph_fpel_mmvd_enabled_flag from each upper picture
        // header. Only POC 0 loses an alignment byte. Keep CABAC intact.
        for (start, end, first) in [
            (583, 614, 0x69),
            (884, 901, 0xd0),
            (1188, 1205, 0xd4),
            (1482, 1499, 0xd1),
            (1724, 1741, 0xd6),
        ] {
            data[start] = first;
            for i in start + 1..end - 1 {
                data[i] = data[i] << 1 | data[i + 1] >> 7;
            }
            data[end - 1] <<= 1;
        }
        assert_eq!(data.remove(613), 0);
        // Clear sps_mmvd_enabled_flag and omit sps_mmvd_fullpel_only_enabled_flag.
        data.splice(534..540, [0x0f, 0xbe, 0xbb, 0x18, 0x81]);
    }
    data
}

// VTM 24.0, OLS 2. L0[0] is the previous upper picture. The two
// weight controls repeat the scaled base in all 29 remaining slots.
// OtherLayer selects the native middle layer at L1[14]. NativeFirst
// exchanges that binding with L1[0], leaving the weights in place.
#[derive(Clone, Copy)]
pub enum RepeatedIlrp {
    WeightFirst,
    WeightLast,
    OtherLayer,
    NativeFirst,
    DirectColPic,
    DirectSbCol,
    UnscaledSbCol,
}

impl RepeatedIlrp {
    // SHA-256 over the five upper pictures in display order.
    pub const VTM: [(Self, &str); 4] = [
        (
            Self::WeightFirst,
            "70aa803bf8a454b5173b5e1deb66d2dbb82380413e8994c28fd43c536707ed5f",
        ),
        (
            Self::WeightLast,
            "867422a283c8b99ca3439a96acc409d203d9ab9640fcc7dd22287aa31a83067d",
        ),
        (
            Self::OtherLayer,
            "0225b265c69668f0b55d68baf2a7c905eecf4859d396fd85d4399bbd012ab9c5",
        ),
        (
            Self::NativeFirst,
            "1426db9af41e73376021c8b781627447a96ff45a0e35b0aaffc9e23dcd292c2d",
        ),
    ];

    // VTM 24.0. Both SbCol cases displace the centre from
    // intra (24,24) to (24,8) with non-zero long-term motion.
    pub const DIRECT_COLPIC_VTM: [(Self, [&str; 2]); 3] = [
        (
            Self::DirectColPic,
            [
                RETAINED_TMVP_HASHES[0],
                "a2ed14395856fb8f825c22586c884c12c6f9ab030ce89f65ed96783a1d7be942",
            ],
        ),
        (
            Self::DirectSbCol,
            [
                RETAINED_TMVP_HASHES[0],
                "5510d0726faccbb99c34f33a2361a58eda51f8256d825d5f03e94053f8b4c14a",
            ],
        ),
        (
            Self::UnscaledSbCol,
            [
                UNSCALED_MIDDLE,
                "1850f5cdabe4bbbe8614894874a0dbb7920172b700ce11f5d7d670a230116ef0",
            ],
        ),
    ];

    pub fn chain(self) -> Vec<u8> {
        let mut data = mixed_const4_chain(&self.payload(), false);
        if matches!(self, Self::UnscaledSbCol) {
            unscale_base(&mut data);
        }
        data
    }

    fn payload(self) -> Vec<u8> {
        let mut current = vec![
            0xd4, 0x20, 0x83, 0xff, 0xff, 0xff, 0xf0, 0x87, 0xff, 0xff, 0xff, 0xf1, 0xe3, 0xdb,
            0x70, 0x00, 0x60, 0x00, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xeb, 0x09, 0x20, 0x33, 0x30,
            0x2e, 0xc0, 0x00, 0x80, 0x00, 0x40, 0xfb, 0x03, 0x2a, 0x03, 0x91, 0xbc, 0xfa, 0xe9,
            0x1b, 0xcb, 0x8e, 0xff, 0xea, 0x95, 0xfe, 0x79, 0x79, 0x36, 0xbf, 0xc8, 0x8d, 0xf9,
            0x6f, 0xff, 0x31, 0x8d, 0xa6, 0x01, 0x7b, 0xf1, 0x7f, 0x54, 0x38,
        ];
        match self {
            Self::WeightFirst => {}
            Self::WeightLast => current[29..33].copy_from_slice(&[0x80, 0x01, 0x00, 0x02]),
            // Change ilrp_idx of L1[14] to layer 2 and realign the
            // header. The other slots and the CABAC payload are intact.
            Self::OtherLayer
            | Self::NativeFirst
            | Self::DirectColPic
            | Self::DirectSbCol
            | Self::UnscaledSbCol => {
                current[11..40].copy_from_slice(&[
                    0xd4, 0x78, 0xf6, 0xdc, 0x00, 0x18, 0x00, 0x2c, 0x24, 0x80, 0xcc, 0xc0, 0xba,
                    0xc2, 0x48, 0x0c, 0xcc, 0x0b, 0xb0, 0x00, 0x20, 0x00, 0x10, 0x3e, 0xc0, 0xca,
                    0x80, 0xe4, 0x6f,
                ]);
                if matches!(self, Self::NativeFirst) {
                    // Exchange L1[0] and L1[14] while keeping L0[0] as ColPic.
                    current[7..9].copy_from_slice(&[0x85, 0x7f]);
                    current[11] = 0xfc;
                } else if matches!(
                    self,
                    Self::DirectColPic | Self::DirectSbCol | Self::UnscaledSbCol
                ) {
                    // Keep both lists intact and choose L1[14] as ColPic.
                    current.splice(
                        13..40,
                        [
                            0xf0, 0x7b, 0x70, 0x00, 0x60, 0x00, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xeb,
                            0x09, 0x20, 0x33, 0x30, 0x2e, 0xc0, 0x00, 0x80, 0x00, 0x40, 0xfb, 0x03,
                            0x2a, 0x03, 0x91, 0xbc,
                        ],
                    );
                    if matches!(self, Self::DirectSbCol | Self::UnscaledSbCol) {
                        // Recode the A1 displacement and select SbCol (index 0).
                        current.splice(
                            52..,
                            [
                                0x91, 0xb7, 0xb5, 0x45, 0xff, 0xef, 0x40, 0xfe, 0x2d, 0x1a, 0xfc,
                                0xb3, 0xf8, 0xc6, 0x7e, 0xef, 0x50,
                            ],
                        );
                    }
                }
            }
        }
        current
    }
}

// VTM 24.0, OLS 2. POC 3 has a 16x16 GPM merge with luma and
// joint CbCr residuals. With a local ColPic the same coded pair
// (0, 1) yields different spatial vectors. For pair (3, 0) the local ColPic
// supplies a temporal vector. Layer 2 gives two intra probes, leaving
// candidate 3 to HMVP. Layer 0 supplies (48,0) at (32,32) to
// the same-layer STRP only.
#[derive(Clone, Copy)]
pub enum MixedGpm {
    Horizontal,
    Native,
    Vertical,
    LocalColPic,
    LocalTemporal,
    UnscaledTemporal,
    UnscaledDual,
    UnscaledDirectColPic,
    UnscaledBaseColPic,
    UnscaledLateBase,
    UnscaledMiddleFirst,
    ScaledMiddleFirst,
}

impl MixedGpm {
    pub const VTM: [(Self, [&str; 2]); 8] = [
        (
            Self::Horizontal,
            [
                RETAINED_TMVP_HASHES[0],
                "c5af76e72bea6abbcec6b276020cca998c91db60fce95a54344fb294fb9a96bb",
            ],
        ),
        (
            Self::Native,
            [
                RETAINED_TMVP_HASHES[0],
                "be949db1c34bbe806842d42b0858ea1c67b91810b152ef480ae1b474d5a735bc",
            ],
        ),
        (
            Self::Vertical,
            [
                "01f0a03aff3ee5b6d1746f6993a277fc00a32e4e4055916bd6fe959e77072abe",
                "084868631fd7760513ce830a0e2ad4b8b6ad0efcdd10e8819e449f56c118c5da",
            ],
        ),
        (
            Self::UnscaledDirectColPic,
            [
                UNSCALED_MIDDLE,
                "8347466f83b06d7a5ed7ca05fa29614f6c9f4643cfdddd1d3b8d4b60d0283d8f",
            ],
        ),
        (
            Self::UnscaledBaseColPic,
            [
                UNSCALED_MIDDLE,
                "8184a42724a5c00151d4db7f5b479ad23aabcefe2ca6dc9cad84ea511ce9d7a2",
            ],
        ),
        (
            Self::UnscaledLateBase,
            [
                UNSCALED_MIDDLE,
                "95fb22e571249f17251719a9717b6957b0153e918250f9280e71ce05801dcbc7",
            ],
        ),
        (
            Self::UnscaledMiddleFirst,
            [
                UNSCALED_MIDDLE,
                "cb02ca9acbb041673b362e196084aaf915de3c8cd45b079bfd552858e8f861d4",
            ],
        ),
        (
            Self::ScaledMiddleFirst,
            [
                RETAINED_TMVP_HASHES[0],
                "3ffa409bba89aee34ec07f6dcefecd47f7d826a0ca295b1b1e261cb783c2ff06",
            ],
        ),
    ];

    pub const LOCAL_COLPIC_VTM: [(Self, [&str; 2]); 4] = [
        (
            Self::LocalColPic,
            [
                RETAINED_TMVP_HASHES[0],
                "7bfad32ba4569f05973843ac89dc8af46007adb1179cb9d643ce8c95d312fe36",
            ],
        ),
        (
            Self::LocalTemporal,
            [
                RETAINED_TMVP_HASHES[0],
                "ed47ddb6153735a158103c85f71ab1bda10f8a2a3cb219cb67f3f538c6590e72",
            ],
        ),
        (
            Self::UnscaledTemporal,
            [
                UNSCALED_MIDDLE,
                "478c130323d9b96af46830a6a1428386b1da2cac3c6ef4f1668db0ddb4972934",
            ],
        ),
        (
            Self::UnscaledDual,
            [
                UNSCALED_MIDDLE,
                "9d5ea6fa7910a0d81bc812adc03bde8d08d1a0969a410b84bc414e3035e66bb0",
            ],
        ),
    ];

    // Same active lists as UnscaledLateBase. Select L1[0] (layer 2)
    // instead of L0[0] in the NativeFirst slice header.
    fn middle_payload() -> Vec<u8> {
        let mut current = RepeatedIlrp::NativeFirst.payload();
        assert_eq!(current[13], 0xf6);
        current[13] = 0xf2;
        current
    }

    pub fn nonleading_base_without_tmvp() -> impl Iterator<Item = (Vec<u8>, bool, &'static str)> {
        // VTM 24.0. Disable TMVP at upper POC 3 and remove the two
        // collocated fields. Reuse the aligned weights and keep both
        // original active lists and all CABAC bytes.
        let weights = RepeatedIlrp::WeightFirst.payload();
        [
            (
                RepeatedIlrp::NativeFirst.payload(),
                false,
                "520deee8b5d761a59a46dc4d7b95f851e474318042a4b17618dc3afc017b3eab",
            ),
            (
                Self::ScaledMiddleFirst.payload(),
                true,
                "6e062b35ffe9c59177e998974bb021578495f303bfaef8d90e690d958a181aa7",
            ),
        ]
        .into_iter()
        .map(move |(mut current, geometric, hash)| {
            assert_eq!(current[0], 0xd4);
            current[0] = 0xd0;
            assert!(matches!(current[13], 0xf6 | 0xf2));
            current[13] = 0xf3;
            current[14..40].copy_from_slice(&weights[14..40]);
            (mixed_const4_chain(&current, false), geometric, hash)
        })
    }

    pub const TEMPORAL_MIDDLE_VTM: [&str; 2] = [
        UNSCALED_MIDDLE,
        "defa8b97d41ebf5a8e6faa24affc333bf1fd0ed924bc221c92351724076d0387",
    ];

    pub fn temporal_middle_chain() -> Vec<u8> {
        // VTM 24.0, OLS 2. Recode the last CU at (32,32) as GPM.
        // Its centre in layer 2 supplies L1[0] motion (16,0).
        let mut current = Self::middle_payload();
        current.truncate(current.len() - 7);
        current.extend_from_slice(&[0xb1, 0xa6, 0xfd, 0x53, 0xe0]);
        let mut data = mixed_const4_chain(&current, false);
        unscale_base(&mut data);
        data
    }

    fn payload(self) -> Vec<u8> {
        let mut current = match self {
            Self::UnscaledMiddleFirst | Self::ScaledMiddleFirst => Self::middle_payload(),
            Self::LocalColPic | Self::LocalTemporal | Self::UnscaledDual => {
                RepeatedIlrp::OtherLayer.payload()
            }
            Self::UnscaledTemporal => RepeatedIlrp::WeightFirst.payload(),
            _ => RepeatedIlrp::DirectColPic.payload(),
        };
        current.truncate(current.len() - 17);
        current.extend_from_slice(&[0x7a, 0xb9, 0xfc]);
        current.extend_from_slice(match self {
            Self::Native => &[
                0xf4, 0x00, 0x67, 0xbb, 0x8c, 0xcf, 0xbe, 0x7b, 0x2f, 0xbb, 0xed, 0xba, 0x08, 0x3e,
                0x95, 0x1f, 0xb5, 0xdc,
            ],
            Self::LocalTemporal
            | Self::UnscaledTemporal
            | Self::UnscaledDual
            | Self::UnscaledDirectColPic
            | Self::UnscaledBaseColPic
            | Self::UnscaledLateBase
            | Self::UnscaledMiddleFirst
            | Self::ScaledMiddleFirst => &[
                0xf4, 0x00, 0x6e, 0xdb, 0x06, 0x7d, 0xf3, 0xd9, 0x7d, 0xdf, 0x6d, 0xd0, 0x41, 0xf4,
                0xa8, 0xfd, 0xae, 0xe0,
            ],
            _ => &[
                0xf3, 0xfd, 0xfc, 0xcd, 0xc7, 0xfb, 0x4d, 0xff, 0x31, 0xf6, 0x1c, 0x1f, 0xfc, 0x75,
                0x7f, 0x54, 0x38,
            ],
        });
        if matches!(self, Self::UnscaledTemporal) {
            // The single-source control disables PROF in POC 3.
            current[1] |= 0x80;
        } else if matches!(self, Self::UnscaledBaseColPic | Self::UnscaledLateBase) {
            // Change only sh_collocated_ref_idx from L1[14] (layer 2)
            // to L1[13] (layer 0). Keep both active lists and all MVDs.
            assert_eq!(current[14], 0x7b);
            current[14] = 0x73;
            if matches!(self, Self::UnscaledLateBase) {
                // Swap ilrp_idx at L1[0] and L1[14]. ColPic still uses
                // layer 0, now different from the leading direct layer.
                assert_eq!(current[7..12], [0x87, 0xff, 0xff, 0xff, 0xd4]);
                current[7..12].copy_from_slice(&[0x85, 0x7f, 0xff, 0xff, 0xfc]);
            }
        }
        current
    }

    pub fn chain(self) -> Vec<u8> {
        let mut data = mixed_const4_chain(&self.payload(), false);
        if matches!(self, Self::Vertical) {
            // Change the base PPS scaling window from 62x64 to 64x66.
            assert_eq!(data[152], 0x0a);
            data[152] = 0x0b;
        } else if matches!(
            self,
            Self::UnscaledTemporal
                | Self::UnscaledDual
                | Self::UnscaledDirectColPic
                | Self::UnscaledBaseColPic
                | Self::UnscaledLateBase
                | Self::UnscaledMiddleFirst
        ) {
            unscale_base(&mut data);
        }
        data
    }
}

// VTM 24.0, OLS 2. L1 alternates between layers 0 and 2 at POC 3.
// With zero MVD, adjacent blocks have equal motion and distinct
// references at their shared edge. The second case selects MVP 1
// while L0 alternates between upper-layer POCs 2 and 1.
pub const MIXED_HISTORY_VTM: [(bool, &str); 2] = [
    (
        false,
        "7c8d247d782338007ce205958851f345e0eba7bd951ff4493d170ebdb0cbb66b",
    ),
    (
        true,
        "7287bb2ef116880c4fa712e4792411745874a74d90d0a0bee037235d7efea0c6",
    ),
];

pub fn mixed_history_chain(second_mvp: bool) -> Vec<u8> {
    let current: &[u8] = if second_mvp {
        &[
            0xd4, 0x20, 0x83, 0xff, 0xff, 0xff, 0xca, 0x10, 0xff, 0xff, 0xff, 0xfa, 0x8f, 0x1e,
            0xdb, 0x80, 0x01, 0x00, 0x01, 0x84, 0x90, 0x19, 0x98, 0x17, 0x40, 0x00, 0x80, 0x01,
            0x20, 0x7d, 0x81, 0x95, 0x01, 0xc8, 0xde, 0xfa, 0xe9, 0x1d, 0xd3, 0x58, 0xb7, 0xfc,
            0xbd, 0xff, 0xeb, 0x87, 0x59, 0xed, 0x7f, 0xbe, 0xff, 0xf8, 0x31, 0x3f, 0x94, 0xa4,
            0x52, 0x0b, 0x37, 0xc1, 0xfc, 0xfb, 0x1f, 0x20,
        ]
    } else {
        &[
            0xd4, 0x20, 0x83, 0xff, 0xff, 0xff, 0xf0, 0x87, 0xff, 0xff, 0xff, 0xd4, 0x78, 0xf6,
            0xdc, 0x00, 0x08, 0x00, 0x0c, 0x24, 0x80, 0xcc, 0xc0, 0xba, 0x00, 0x04, 0x00, 0x09,
            0x03, 0xec, 0x0c, 0xa8, 0x0e, 0x46, 0xf0, 0xfa, 0xe9, 0x3d, 0x3e, 0x9b, 0x7f, 0xe7,
            0x76, 0x03, 0xf1, 0x29, 0xff, 0xaa, 0x03, 0xa0, 0xc7, 0xc0, 0xf0,
        ]
    };
    mixed_const4_chain(current, false)
}

// VTM 24.0, OLS 2. At POC 2 the signalled list selects POC 1
// as ColPic. The other zero slot is POC 0. Only this header changes.
pub const DISTINCT_TMVP_VTM: [(bool, &str); 2] = [
    (
        true,
        "f387f60e29ca9cceb8c426af156288e979a6daeec10ed42e3933bd8fd5989abe",
    ),
    (
        false,
        "c2f4e6750b30d571315fc62b4102422c7fa8f94bb2b2f6757f2e2375851815cc",
    ),
];

pub fn distinct_tmvp_chain(from_l0: bool) -> Vec<u8> {
    let mut data = shared_tmvp_chain();
    let [a, b] = if from_l0 { [0xd1, 0x56] } else { [0x54, 0xc6] };
    data.splice(
        1190..1205,
        [
            a, b, 0xf6, 0x12, 0x40, 0x66, 0x60, 0x5d, 0xc8, 0x1f, 0x60, 0x65, 0x40, 0x72, 0x37,
            0x80,
        ],
    );
    data
}

// VTM 24.0, OLS 2. POC 2 uses both earlier upper pictures on
// each list in opposite order. ColPic is POC 1 at the selected
// list's second slot. The last CU uses slot 1 on both lists.
pub const MULTI_TMVP_VTM: [(bool, &str, [i32; 2]); 2] = [
    (
        true,
        "d5e9757af552594d5f6d41bd6f5d563cb71ab98a697ccc7ba8ba66d9ed7bbb98",
        [32, -36],
    ),
    (
        false,
        "98c41e9b8aa5a14b6a3a5364b59e8d633501966abc6f3af51e8356c42d0b2c81",
        [36, -44],
    ),
];

pub fn multi_tmvp_chain(from_l0: bool) -> Vec<u8> {
    let mut data = shared_tmvp_chain();
    let [a, b, c, col] = if from_l0 {
        [0x52, 0x36, 0x5a, 0x4a]
    } else {
        [0xca, 0xca, 0x4a, 0x42]
    };
    data.splice(
        1188..1208,
        [
            0xd4, 0x26, a, b, c, col, 0x6e, 0x98, 0x49, 0x01, 0x99, 0x81, 0x76, 0x88, 0x1f, 0x60,
            0x65, 0x40, 0x72, 0x37, 0x80, 0xf5, 0x4d, 0x2f, 0x4e, 0xf4, 0xc8, 0x86, 0x70, 0x32,
            0x37, 0x1e, 0xce, 0xbd, 0x50,
        ],
    );
    data
}

// VTM 24.0, OLS 2. Each list has 15 active entries and 14
// inactive ones. The last CU uses L0[14] and L1[14]. Only the
// producer's sh_collocated_ref_idx changes between the streams.
pub const FULL_TMVP_VTM: [(bool, &str, [i32; 4]); 2] = [
    (true, MULTI_TMVP_VTM[0].1, [72, -84, 32, -36]),
    (
        false,
        "3105114af0454eee7c41f73d74b60f3528890be2301fc86c5e78a3f3eac565d5",
        [24, -28, 8, -8],
    ),
];

pub fn full_tmvp_chain(last_col: bool) -> Vec<u8> {
    let mut data = shared_tmvp_chain();
    let header = if last_col {
        [
            0xa3, 0xdb, 0x80, 0x01, 0x00, 0x01, 0x84, 0x90, 0x19, 0x98, 0x17, 0x60, 0x00, 0x40,
            0x00, 0x20, 0x7d, 0x81, 0x95, 0x01, 0xc8, 0xde,
        ]
    } else {
        [
            0xb6, 0xe0, 0x00, 0x40, 0x00, 0x61, 0x24, 0x06, 0x66, 0x05, 0xd8, 0x00, 0x10, 0x00,
            0x08, 0x1f, 0x60, 0x65, 0x40, 0x72, 0x37, 0x80,
        ]
    };
    data.splice(
        1188..1208,
        [
            0xd4, 0x20, 0xf1, 0x48, 0x52, 0x14, 0x85, 0x21, 0x48, 0x52, 0x14, 0x8a, 0x52, 0x14,
            0x85, 0x21, 0x48, 0x52, 0x14, 0x85, 0x0f, 0x32, 0x90, 0xa4, 0x29, 0x0a, 0x42, 0x90,
            0xa4, 0x2a, 0x90, 0xa4, 0x29, 0x0a, 0x42, 0x90, 0xa4, 0x29, 0x23, 0xc7,
        ]
        .into_iter()
        .chain(header)
        .chain([
            0xf5, 0x4d, 0x2f, 0x4e, 0xf4, 0xc8, 0x86, 0x70, 0x32, 0x37, 0x1e, 0xdd, 0xff, 0x9c,
            0xff, 0xd5, 0xa4,
        ]),
    );
    data
}

// VTM 24.0, OLS 2. A P slice supplies the next B slice's ColPic.
// With SbCol, L1 has three inactive entries. With explicit L0[1],
// L1 is empty and the next slice requests the vector from L1.
pub const P_COLPIC_VTM: [(bool, &str, [i32; 2]); 2] = [
    (
        false,
        "1298553f83e4c2e0e194080519f7250933305b6c79f2bc024a07c91c38358188",
        [12, -16],
    ),
    (
        true,
        "8a5c114b3ca861ef9522e796b92dfb4910a033798107574d8ea68218b3890220",
        [32, -36],
    ),
];

pub fn p_colpic_chain(second: bool) -> Vec<u8> {
    let mut data = shared_tmvp_chain();
    if second {
        data.splice(
            data.len() - 28..,
            [
                0xd4, 0x25, 0xa6, 0x37, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xee, 0x40, 0xfb, 0x03, 0x2a,
                0x03, 0x91, 0xbc, 0xfa, 0xe9, 0x5f, 0x56, 0x21, 0x32, 0x6f, 0xc3, 0xcc, 0x51, 0xc0,
                0xc0,
            ],
        );
        data.splice(
            1188..1208,
            [
                0xd4, 0x11, 0x94, 0x9a, 0xa3, 0x78, 0xf5, 0x3e, 0xbd, 0x3b, 0xcd, 0x64, 0x07, 0x14,
                0x80,
            ],
        );
    } else {
        data.splice(
            1188..1208,
            [0xd4, 0x11, 0x32, 0x32, 0x8c, 0x1b, 0xc0, 0x89, 0x8d, 0x8e],
        );
    }
    data
}

// VTM 24.0, OLS 2. Upper-layer SHA-256 in decoding and output
// order, respectively, with the final (20,24) vector in 1/16 units.
pub const REORDERED_TMVP_VTM: [(bool, [i32; 2], &str, &str); 2] = [
    (
        false,
        [-52, 60],
        "31b06ab988a2768b9a2d284acf9b30c260d259647fae1f5455ba742970fa6af6",
        "df334007faddc13de1eb4ce50527a9e2cd9ba660ff6868909efde70169048e13",
    ),
    (
        true,
        [28, -36],
        "8ae11a1ad133a8d9e9b125241c63260667982723e150d77a10538a1da3ba1fc4",
        "acee42fcbaf6faa137c5e4e585b26992318baa17d2aa046c7957594b72cea7d2",
    ),
];

// Decode POC 0, 2, 1, 3. POC 1 uses the two earlier decoded upper
// pictures in opposite output directions. POC 3 selects POC 1 as ColPic.
pub fn reordered_tmvp_chain(future_l1: bool) -> Vec<u8> {
    let mut data = shared_tmvp_chain();
    // POC 3. Keep the scaled base on the other list.
    let (header, slot) = if future_l1 {
        data.splice(
            1499..,
            [
                0xfa, 0xe9, 0x5f, 0x56, 0x21, 0x32, 0x6f, 0xc3, 0xcc, 0x51, 0xc0, 0xc0,
            ],
        );
        ([0xd4, 0x25, 0xa2, 0x8d], [0xd2, 0x1b])
    } else {
        ([0xd5, 0x24, 0x55, 0xad], [0x93, 0x5b])
    };
    data[1482..1486].copy_from_slice(&header);
    data[1486..1499].copy_from_slice(&[
        0xec, 0x24, 0x80, 0xcc, 0xc0, 0xbb, 0x90, 0x3e, 0xc0, 0xca, 0x80, 0xe4, 0x6f,
    ]);
    data.splice(1283..1286, [0x44, 0xa9, 0x46, 0xf0]);
    // POC 1. Reuse the four explicit bi-predicted CUs at QP 45.
    let bi: [u8; 13] = data[901..914].try_into().unwrap();
    data.splice(1205..1208, bi);
    data[1190..1192].copy_from_slice(&slot);
    data[1187] = 1;
    data[1091] = 1;
    data[985..991].copy_from_slice(&[0x06, 0x68, 0x84, 0x22, 0x45, 0x28]);
    // POC 2 points at POC 0.
    data.splice(
        883..901,
        [
            0x02, 0xd0, 0x24, 0x54, 0x53, 0x7b, 0x09, 0x20, 0x33, 0x30, 0x2e, 0xe4, 0x0f, 0xb0,
            0x32, 0xa0, 0x39, 0x1b, 0xc0,
        ],
    );
    data[791] = 2;
    data.splice(695..700, [0x0a, 0x49, 0x12, 0xa5, 0x1b, 0xc0]);
    // One reordered picture per SPS and seven picture buffers in OLS 2.
    for start in [517, 328, 71] {
        data.splice(start..start + 2, [0x01, 0x11, 0x34]);
    }
    data[44] = 0xe6;
    data
}

// VTM 24.0, OLS 2. Upper-layer SHA-256 in decoding and output order.
// The future STRP is active in the mixed slice itself at POC 1.
pub const MIXED_REORDERED_VTM: [(bool, &str, &str); 2] = [
    (
        false,
        "76203291af75bdbec1f764bce5fc03604496eab07e99e293c786ee3d3fac8d16",
        "b6c708c6c4e1af0d63930988dd1cc16f1dd3e33bae893dc1d214bf714ee9659a",
    ),
    (
        true,
        "d84240cd965a6ff8f6d4766415d4282426c6f113ada3eb273340be0ed93a3a70",
        "7c7ed072ab23f1ad1eabc7c6771cea4dee92f3c1840ee80778b9af6d3505ac79",
    ),
];

pub fn mixed_reordered_chain(temporal: bool) -> Vec<u8> {
    let mut data = reordered_tmvp_chain(temporal);
    // Replace only the upper POC 1 slice. Both cases use the scaled base
    // in the opposite list and supply ColPic to POC 3.
    if temporal {
        // L1[0] is POC 2. Reuse POC 3's QP 45 Const4 CABAC.
        data[1193..1210].copy_from_slice(&[
            0xd4, 0x25, 0xa4, 0x37, 0xb0, 0x92, 0x03, 0x33, 0x02, 0xee, 0x40, 0xfb, 0x03, 0x2a,
            0x03, 0x91, 0xbc,
        ]);
        data.copy_within(1515.., 1210);
        data.remove(1222);
    } else {
        // L0[0] is POC 2. Disable TMVP and inherit from the left at (32,0).
        data[1193..1210].copy_from_slice(&[
            0xd0, 0x24, 0x96, 0x6f, 0x61, 0x24, 0x06, 0x66, 0x05, 0xdc, 0x81, 0xf6, 0x06, 0x54,
            0x07, 0x23, 0x78,
        ]);
        data[1218..1223].copy_from_slice(&[0xcf, 0xb9, 0x68, 0x3d, 0x40]);
    }
    data
}

fn enable_middle_smvd(data: &mut [u8]) {
    data[345] |= 0x80; // sps_smvd_enabled_flag on layer 2
}

pub const BI_COLPIC_VTM: [&str; 2] = [
    "7f57c86bcdd665a8670787158fd56f1dfae996245b9b74ec487aabaa48d424ce",
    "5ca7efe002e4f3f60ac8c1df8abdb6ee737e2c192b7a36860942be0abb2e3cf9",
];

pub fn bi_colpic(smvd: bool) -> Vec<u8> {
    let mut data = SpatialProf::L0.shared_translated_base(-2, 14);
    if smvd {
        enable_middle_smvd(&mut data);
    }
    // VTM 24.0 BinEncoder_Std, QP 45. Middle POC 3 clears
    // ph_mvd_l1_zero_flag and codes six explicit PRED_BI CUs.
    // Both lists contain only the base ILRP. No sym_mvd_flag bins.
    data.splice(
        1386..1416,
        [
            0xb0, 0x4b, 0x58, 0xde, 0xfa, 0xe9, 0x5f, 0x47, 0xa7, 0x00, 0x23, 0xe9, 0xce, 0xbb,
            0x74, 0xa0,
        ],
    );
    data
}

fn smvd_chain() -> Vec<u8> {
    let mut data = mixed_reordered_chain(true);
    data[537] |= 0x40; // sps_smvd_enabled_flag on layer 3
    data[588..617].copy_from_slice(&MIDDLE_ONLY_AT_POC_ZERO);
    data
}

pub const SAME_SIDE_SMVD_VTM: [(bool, &str, &str); 2] = [
    (
        false,
        "74df009a5f8cfa9be3c8f30ea049417bcc837419f97031be07e5a19b0bf127b1",
        "c7f22b27cd9233cdb9f473096727077ccae0fc736eb4149686be1f7f0ad9c82d",
    ),
    (
        true,
        "fadf160dd754ea0d71f6409b23fc2f1cf643690392f3125bee224da786317fc3",
        "b07e0bd7f30a75b696be81a29c2d55485690f93966484b8bec23c4d69b8682b2",
    ),
];

pub fn same_side_smvd(future: bool) -> Vec<u8> {
    let mut data = smvd_chain();
    // VTM 24.0, POC 1. L0[1] and L1[0] both name POC 0 or both
    // name POC 2. Only inactive L0[2] points the other way. The
    // six non-affine PRED_BI CUs have no sym_mvd_flag bins.
    let [a, b, c] = if future {
        [0x64, 0x3a, 0x54]
    } else {
        [0x65, 0x32, 0x74]
    };
    data.splice(
        1194..1222,
        [
            0x22, a, b, c, 0x37, 0x4c, 0x24, 0x80, 0xcc, 0xc0, 0xbb, 0x90, 0x3e, 0xc0, 0xca, 0x80,
            0xe4, 0x6f, 0xfa, 0xe9, 0x3e, 0xf3, 0xac, 0x74, 0x9b, 0xe9, 0xce, 0x72, 0x2f, 0x6c,
        ],
    );
    data
}

// VTM 24.0. L0 points forward in output order, the final
// sym_mvd_flag, and layer 3 hashes in decoding and output order.
pub const SYMMETRIC_COLPIC_VTM: [(bool, bool, &str, &str); 4] = [
    (
        false,
        false,
        "2c4a9f52b929c0ea49c043fb2cd23fc10fb6688873f8b3a11028f3a02927fa80",
        "da530784f12f1a3dca455a914b9b650abb705ac2143e39b51492e71199fa6f13",
    ),
    (
        false,
        true,
        "3f47054b0336e3204de47c8f8b05f9643584566b6539fa72e59fa774f00740cb",
        "a153cd3a45e1e56763273b2184fefb053fabcf88667b9ffb34623f4eddadc334",
    ),
    (
        true,
        false,
        "5c5b60555cb89788d471e16e824afbbb59bc03f4371f892487c4d3e7c14f404a",
        "1250a56ac27bf4df61cfc399bf1b665813b0fed42793676e512a1dbbb8e7f344",
    ),
    (
        true,
        true,
        "40efa1567c1d57f91f6285e43d1d33358294774ec35e0ff8b8954902696e3cbd",
        "5ebe65c1b0be03a77265f73b62501a9be8cfc1f67ada0bc4a1c0e7ae7f535aa1",
    ),
];

pub fn symmetric_colpic(future_l0: bool, symmetric: bool) -> Vec<u8> {
    let mut data = reordered_smvd();
    // POC 1 uses two identical STRPs on L0 and one on L1.
    // Swap POCs 0 and 2 without changing the list sizes.
    let [a, b] = if future_l0 {
        [0x94, 0xe8]
    } else {
        [0xd4, 0xa8]
    };
    data.splice(
        1194..1212,
        [
            0x26, a, b, 0x6e, 0x98, 0x49, 0x01, 0x99, 0x81, 0x77, 0x20, 0x7d, 0x81, 0x95, 0x01,
            0xc8, 0xde,
        ],
    );
    if !symmetric {
        // The sixth CU now codes ref_idx_l0 = 1 instead of
        // inferring RefIdxSymL0 = 0 for the same picture.
        data.splice(1221..1223, [0x31, 0x3f, 0xe0]);
    }
    data
}

fn reordered_smvd() -> Vec<u8> {
    let mut data = smvd_chain();
    // At POC 1 the two STRPs bracket the current picture. VTM 24.0
    // selects L0[1] and L1[0] and reads six sym_mvd_flag bins.
    // Only the last CU at (32,32) sets the flag.
    data.splice(
        1194..1222,
        [
            0x27, 0x95, 0x2a, 0x1b, 0xa6, 0x12, 0x40, 0x66, 0x60, 0x5d, 0xc8, 0x1f, 0x60, 0x65,
            0x40, 0x72, 0x37, 0x80, 0xfa, 0xe9, 0x14, 0x38, 0xee, 0x07, 0xd6, 0xfd, 0x39, 0x38,
            0x34, 0xa1,
        ],
    );
    data
}

#[derive(Clone, Copy)]
pub enum MixedSmvd {
    Explicit,
    Zero,
    Nonzero,
    Reverse,
    BothDirections,
}

impl MixedSmvd {
    // VTM 24.0, layer 3 in decoding and display order. Explicit and
    // inferred slot 1 with zero MVD produce identical samples.
    const ZERO_MVD: [&str; 2] = [
        "e951c08e601b6ef0fbd6abd9bac2936b534cf3d4e97bc348abb84bd6d5349cfc",
        "4fcf056a9f95d4192e92ee773e7d1c9bf279cba7a622f9ac3b05c0eed122149f",
    ];
    pub const VTM: [(Self, [&str; 2]); 5] = [
        (Self::Explicit, Self::ZERO_MVD),
        (Self::Zero, Self::ZERO_MVD),
        (
            Self::Nonzero,
            [
                "b6923097abadd435c991ee618a74fb82d3cd4dccb758feaec957cfcbdc50e522",
                "d55cf944b9ac91d89f06228c2434ef5280cbc5fe27ce8ded6fbad29bb012beb9",
            ],
        ),
        (
            Self::Reverse,
            [
                "a23fe6c2d97085f7c171097201ec49e01c61a6736a9b8b45e2b3058d688b172a",
                "58c2151b14672122750033cec1fb4e62e9d41b4cc56f0594c96ae3368393f774",
            ],
        ),
        (
            Self::BothDirections,
            [
                "89e234c7d1112d8402efdb8d861c8daf6a33659157400ae3011bf1a212b095c0",
                "39349818d84704aa2abfa306677d93c2252c59b230e00fa763abffd9c61bbfa4",
            ],
        ),
    ];

    pub fn chain(self) -> Vec<u8> {
        let mut data = reordered_smvd();
        // VTM 24.0, POC 1, (32,32), 32×32, IMVMode 0. The first
        // five sym_mvd_flag bins are zero. L0[0] is the base ILRP.
        match self {
            Self::Explicit => {
                data.splice(1222..1224, [0x31, 0x3f, 0xe0]);
            }
            Self::Zero => {}
            Self::Nonzero => {
                // MVDL0 = (1,-1), MVDL1 = (-1,1).
                data.splice(1222..1224, [0x3a, 0x7e, 0x6f]);
            }
            Self::Reverse => {
                // Exchange POCs 0 and 2. MVDL0 = (-1,1).
                data[1195..1197].copy_from_slice(&[0x91, 0x3a]);
                data.splice(1222..1224, [0x3a, 0x8c, 0x3f]);
            }
            Self::BothDirections => {
                // L0 = [base, 2, 0], L1 = [0, 2]. The forward
                // pair takes priority over the earlier reverse pair.
                // The selected slots have no explicit weights. BCWIndex = 3.
                data.splice(
                    1194..1224,
                    [
                        0x22, 0x64, 0x3b, 0x66, 0xb4, 0x5b, 0x91, 0x84, 0x90, 0x19, 0x98, 0x17,
                        0x68, 0x81, 0xf6, 0x06, 0x54, 0x07, 0x23, 0x78, 0xfa, 0xe9, 0x13, 0x5e,
                        0x7c, 0xf4, 0x5c, 0x7d, 0x39, 0x18, 0xf6, 0x80, 0x79, 0x20,
                    ],
                );
            }
        }
        data
    }

    // Original reference slots and the L0 MV (d, -d) in 1/16 units.
    pub fn corner(self) -> ([u8; 2], i32) {
        match self {
            Self::Explicit | Self::Zero => ([1, 0], 12),
            Self::Nonzero => ([1, 0], 16),
            Self::Reverse => ([1, 0], -4),
            Self::BothDirections => ([2, 1], 4),
        }
    }

    // POC 3 Const4 uses (32,32) in the collocated POC 1.
    pub fn const4(self) -> [(u32, i32, i32); 2] {
        match self {
            Self::Explicit | Self::Zero => [(16, -4, 11), (28, 20, -19)],
            Self::Nonzero => [(16, -10, 17), (28, 26, -25)],
            Self::Reverse | Self::BothDirections => [(16, -6, 6), (28, 6, -6)],
        }
    }
}

pub fn shifted_smvd() -> Vec<u8> {
    let mut data = reordered_smvd();
    // Unit ratio with a two-sample shift on the only active ILRP.
    data[153..162].copy_from_slice(&SHIFTED_WINDOW_X);
    data
}

// VTM 24.0 BinEncoder_Std. Each list has 15 active ILRPs at POC 0.
// Move both weights and every explicit index to slot 14. The L1 MVD
// at (32,32) is (+1,−1) while L0 stays zero. DecoderApp -p 2.
pub fn repeated_direct_smvd() -> (Vec<u8>, &'static str) {
    let mut data = SpatialProf::L1.direct_smvd(false);
    data.splice(
        583..623,
        [
            0x20, 0x42, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xab, 0x08, 0x7f, 0xff, 0xff, 0xfd,
            0x47, 0x8f, 0x36, 0x00, 0x04, 0x00, 0x0b, 0x09, 0x20, 0x33, 0x30, 0x2e, 0x80, 0x01,
            0x00, 0x02, 0x52, 0xa0, 0x37, 0x30, 0x11, 0xe3, 0xfc, 0xf5, 0x37, 0xff, 0xff, 0x6e,
            0xbf, 0xa6, 0xc0, 0x3a, 0x01, 0x43, 0xf1, 0xca, 0xef, 0x64, 0xde, 0xd3, 0xdd, 0xe6,
            0xf7, 0xbb, 0x7f, 0xfd, 0x5b, 0xe0,
        ],
    );
    (
        data,
        "ac8b8925fe0f9d45916302b188f06e35a16b18932ce5e7663b95759c4bd28b41",
    )
}

pub fn shifted_spatial_prof(smvd: bool) -> Vec<u8> {
    let mut data = if smvd {
        SpatialProf::L0.direct_smvd(false)
    } else {
        SpatialProf::L0.upper(false)
    };
    // A unit ratio with scaling offsets (+1, −1) on layer 0.
    data[152..161].copy_from_slice(&SHIFTED_WINDOW_X);
    data
}
