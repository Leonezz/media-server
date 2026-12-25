#![cfg(feature = "decode")]

use std::{fs, path::PathBuf};

use tokio_util::bytes::Bytes;

use codec_h26x::annexb::find_annexb_nalu_ranges;
use codec_hevc::{
    decode::{
        AccessUnit, Capture, DecodeError, DecodedPicture, Decoder, Image, Inspection, Segment,
        trace::{Inputs, Observer, Prediction, Residual, Stage, Watch},
    },
    nalu::{HevcLayerId, HevcNalUnit, HevcNaluHeader},
    params::HevcChromaFormatIdc,
    slice::HevcParameterSets,
};
use wire_codec::{
    BitCoding, BitHit, BitPos, InspectFocus, NodeStatus, SyntaxTree, SyntaxValue, WireInspectWith,
};

// Independently encoded synthetic 4:2:0 gradients with a moving rectangle.
// x265 with no informational SEI. Main has two B pictures, Main 10 has two
// slices with two WPP substreams each, and Main 12 uses the default scaling
// lists, transform skip, a conformance crop and native sub-byte precision.
const MAIN: &[u8] = include_bytes!("fixtures/main.h265");
const SLICES: &[u8] = include_bytes!("fixtures/slices.h265");
const CROP: &[u8] = include_bytes!("fixtures/crop.h265");

#[derive(Clone, Default)]
struct PictureInput(Vec<(Bytes, HevcParameterSets)>);

impl PictureInput {
    fn segments(&self) -> Vec<Segment<'_>> {
        self.0
            .iter()
            .map(|(nal, sets)| Segment {
                nal: nal.clone(),
                sets,
            })
            .collect()
    }

    fn decode(
        &self,
        decoder: &mut Decoder,
        id: u32,
        capture: Capture<'_>,
    ) -> Result<DecodedPicture, DecodeError> {
        let segments = self.segments();
        Ok(decoder
            .decode(
                AccessUnit {
                    id,
                    segments: &segments,
                },
                capture,
                || false,
            )?
            .expect("displayed test picture"))
    }
}

fn pictures(data: Bytes) -> Vec<PictureInput> {
    let mut sets = HevcParameterSets::default();
    let mut pictures = Vec::new();
    for (_, range) in find_annexb_nalu_ranges(&data) {
        let nal = data.slice(range);
        match (nal[0] >> 1) & 63 {
            32..=34 => {
                sets.observe_bytes(nal);
            }
            0..=31 => {
                let header = HevcNaluHeader::from_prefix(&nal).unwrap();
                if header.layer_id != HevcLayerId::BASE {
                    assert!(sets.parse_slice(&nal).is_err());
                    continue;
                }
                if sets.parse_slice(&nal).unwrap().address == 0 {
                    pictures.push(PictureInput::default());
                }
                pictures.last_mut().unwrap().0.push((nal, sets.clone()));
            }
            _ => {}
        }
    }
    pictures
}

#[derive(Default)]
struct Evidence {
    predictions: Vec<Prediction>,
    residuals: usize,
    stages: Vec<Stage>,
}

impl Observer for Evidence {
    fn prediction(&mut self, unit: Prediction) {
        self.predictions.push(unit);
    }
    fn residual(&mut self, _: Residual<'_>) {
        self.residuals += 1;
    }
    fn inputs(&mut self, _: usize, _: Inputs<'_>) {}
    fn stage(&mut self, stage: Stage, _: &Image) {
        self.stages.push(stage);
    }
}

// FNV-1a over each visible plane in decode order. Goldens come from
// FFmpeg (unless another oracle is named), 8-bit or little-endian 16-bit,
// reordered by ffprobe packet positions, independent of this POC tracker.
fn update_planes(hashes: &mut [u64; 3], image: &Image) {
    let bytes = if image.bit_depth == 8 { 1 } else { 2 };
    for (c, hash) in hashes.iter_mut().take(image.component_count()).enumerate() {
        let area = image.component_crop(c);
        for y in area.y..area.y + area.height {
            let start = y * image.stride(c) + area.x;
            for &value in &image.planes[c][start..start + area.width] {
                assert!(u32::from(value) < (1 << image.bit_depth));
                for &b in &value.to_le_bytes()[..bytes] {
                    *hash = (*hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
            }
        }
    }
}

const INIT: [u64; 3] = [0xcbf29ce484222325; 3];

#[test]
fn native_planes_and_point_replay_match_across_depths_and_segment_boundaries() {
    use HevcChromaFormatIdc::{Chroma420, Chroma422, Chroma444, Monochrome};
    for (bytes, format, depth, dims, pocs, goldens) in [
        (
            MAIN,
            Chroma420,
            8,
            (64, 48),
            &[0, 3, 2, 1][..],
            [0x42803eb0fb908f3f, 0xf661900dc3a6ac9f, 0x4b43efc5feee6cc5],
        ),
        (
            SLICES,
            Chroma420,
            10,
            (126, 110),
            &[0, 1, 2],
            [0x3f98dbc07f073581, 0x5dc5c5f7745ce63e, 0xc718da1874c7564c],
        ),
        (
            CROP,
            Chroma420,
            12,
            (50, 34),
            &[0, 1, 2],
            [0xca611d479e1cabf8, 0x82519ee3a6613005, 0x6f995834600d53d8],
        ),
        // x265 monochrome moving gradients with an odd conformance crop.
        (
            include_bytes!("fixtures/mono8.h265").as_slice(),
            Monochrome,
            8,
            (65, 49),
            &[0, 3, 2, 1, 4],
            [0xe12cf8e6be6a122c, INIT[1], INIT[2]],
        ),
        (
            include_bytes!("fixtures/mono10.h265").as_slice(),
            Monochrome,
            10,
            (65, 49),
            &[0, 3, 2, 1, 4],
            [0xf253027011d157b0, INIT[1], INIT[2]],
        ),
        (
            include_bytes!("fixtures/mono12.h265").as_slice(),
            Monochrome,
            12,
            (65, 49),
            &[0, 3, 2, 1, 4],
            [0x82f28941f172027f, INIT[1], INIT[2]],
        ),
        // Independently varying luma, Cb and Cr gradients with B frames
        // and a non-square crop. Values are hashed at source precision.
        (
            include_bytes!("fixtures/422-10.h265").as_slice(),
            Chroma422,
            10,
            (66, 49),
            &[0, 3, 2, 1, 4],
            [0x6254622bee9512df, 0x76559c4af54468ab, 0x6a108d6ce3c51e14],
        ),
        (
            include_bytes!("fixtures/422-12.h265").as_slice(),
            Chroma422,
            12,
            (66, 49),
            &[0, 3, 2, 1, 4],
            [0xa959c9d603b3a641, 0x906699a6a977efa4, 0x07c6f0e897effa9a],
        ),
        (
            include_bytes!("fixtures/422-8.h265").as_slice(),
            Chroma422,
            8,
            (66, 49),
            &[0, 3, 2, 1, 4],
            [0x98d40e3e3bf2a21b, 0x7e950021fef6318f, 0x054b0ac33730c395],
        ),
        (
            include_bytes!("fixtures/444-10.h265").as_slice(),
            Chroma444,
            10,
            (65, 49),
            &[0, 3, 2, 1, 4],
            [0x7d681bfba53b76da, 0x21721d81fd13337b, 0xd351444ea5d3f289],
        ),
        (
            include_bytes!("fixtures/444-12.h265").as_slice(),
            Chroma444,
            12,
            (65, 49),
            &[0, 3, 2, 1, 4],
            [0x928c00b3114b3a2d, 0xb88aba70db1d9c22, 0x8411d44e4f511310],
        ),
        (
            include_bytes!("fixtures/444-8.h265").as_slice(),
            Chroma444,
            8,
            (65, 49),
            &[0, 3, 2, 1, 4],
            [0x864f0e0fb583043a, 0xf36e364dd11eeb62, 0xd93face421aa84ef],
        ),
        // HM 20.0 with scalable and multiview extensions. The reference
        // decoder's layer 0 output also matches an isolated FFmpeg decode.
        (
            include_bytes!("fixtures/layered-spatial.h265").as_slice(),
            Chroma420,
            8,
            (64, 48),
            &[0, 1, 2],
            [0x5ced0c2ac4ee7a1f, 0x23ba00e5b5a9042b, 0x355c20f6dee669f5],
        ),
        (
            include_bytes!("fixtures/layered-views.h265").as_slice(),
            Chroma420,
            10,
            (128, 96),
            &[0, 8, 4, 2, 1, 3, 6, 5, 7],
            [0x79142c8f3d1553ed, 0xf2f829b6bc541c28, 0xfed48f42d4dcd7ea],
        ),
        // HM 20.0 high-bit-depth build. Hash reconstructed and independently
        // decoded output in the reference decoder's logged picture order.
        (
            include_bytes!("fixtures/420-9.h265").as_slice(),
            Chroma420,
            9,
            (64, 64),
            &[0],
            [0x24af799efef1d790, 0x219242ffa0e4c970, 0x60229990dcd475a0],
        ),
        (
            include_bytes!("fixtures/422-11.h265").as_slice(),
            Chroma422,
            11,
            (64, 64),
            &[0],
            [0x5b590bb6b96a86ea, 0x8e08edf90010d30d, 0x79c95fd1f8db0d90],
        ),
        (
            include_bytes!("fixtures/mono13.h265").as_slice(),
            Monochrome,
            13,
            (64, 64),
            &[0, 8, 4, 2, 1, 3, 6, 5, 7],
            [0xdfe94164cd0d28d9, INIT[1], INIT[2]],
        ),
        (
            include_bytes!("fixtures/444-14.h265").as_slice(),
            Chroma444,
            14,
            (64, 64),
            &[0],
            [0xe0ad6529cfe82b44, 0x6afa757081643083, 0x108a3a7252b786fd],
        ),
        (
            include_bytes!("fixtures/mono15.h265").as_slice(),
            Monochrome,
            15,
            (64, 64),
            &[0, 1, 2, 3, 4],
            [0x50128ecd8984c149, INIT[1], INIT[2]],
        ),
        (
            include_bytes!("fixtures/mono16.h265").as_slice(),
            Monochrome,
            16,
            (64, 64),
            &[0, 8, 4, 2, 1, 3, 6, 5, 7],
            [0xfc48e313b594e2ca, INIT[1], INIT[2]],
        ),
        (
            include_bytes!("fixtures/444-16.h265").as_slice(),
            Chroma444,
            16,
            (64, 64),
            &[0],
            [0x90b2b490989bebcb, 0xdea6bd3e21021ac0, 0x90b2b490989bebcb],
        ),
        // HM 20.0 main-RExt with cross-component prediction enabled.
        // The reconstructed YUV written by HM also matches FFmpeg exactly.
        (
            include_bytes!("fixtures/cross-intra.h265").as_slice(),
            Chroma444,
            10,
            (32, 32),
            &[0, 1, 2],
            [0xcd705c87d9e71434, 0xdbb0317ea3e98fda, 0x96e6fbdc03c2d3fc],
        ),
        (
            include_bytes!("fixtures/cross-inter.h265").as_slice(),
            Chroma444,
            12,
            (64, 64),
            &[0, 1, 2, 3, 4, 5, 6, 7, 8],
            [0x9fbc5d41b0ed9113, 0x609ee2b7a0384e51, 0x12bbe8272c963110],
        ),
    ] {
        let inputs = pictures(Bytes::from_static(bytes));
        assert_eq!(inputs.len(), pocs.len());
        let (mut plain, mut traced) = (Decoder::default(), Decoder::default());
        let mut hashes = INIT;
        for (id, input) in inputs.iter().enumerate() {
            let unobserved = input
                .decode(&mut plain, id as u32, Capture::default())
                .unwrap();
            assert!(
                unobserved.output && unobserved.blocks.is_none() && unobserved.origin.is_none()
            );
            assert_eq!(unobserved.picture.poc, pocs[id]);
            let image = &unobserved.image;
            assert_eq!(image.bit_depth, depth);
            assert_eq!(image.chroma_format, format);
            assert_eq!((image.crop.width, image.crop.height), dims);
            for plane in &image.planes[1..] {
                assert_eq!(plane.is_empty(), format == Monochrome);
            }
            update_planes(&mut hashes, image);

            let point = (dims.0 - 1, dims.1 - 1);
            let mut evidence = Evidence::default();
            let segment = input.0.len() - 1;
            let mut inspected = None;
            let watched = input
                .decode(
                    &mut traced,
                    id as u32,
                    Capture {
                        blocks: true,
                        watch: Some(Watch {
                            point,
                            observer: &mut evidence,
                        }),
                        inspect: Some(Inspection {
                            segment,
                            focus: None,
                            receive: &mut |tree| inspected = Some(tree),
                        }),
                    },
                )
                .unwrap();
            assert_eq!(watched.image, unobserved.image);
            assert_eq!(watched.picture, unobserved.picture);
            assert_eq!(evidence.predictions.len(), 1);
            assert!(evidence.predictions[0].rect.contains(point));
            assert!(evidence.residuals > 0);
            assert_eq!(
                evidence.stages,
                [Stage::BeforeDeblocking, Stage::Deblocked, Stage::AfterSao]
            );
            let origin = watched.origin.unwrap();
            let map = watched.blocks.unwrap();
            let (ctu, cell) = map.at(point.0, point.1).unwrap();
            assert_eq!(origin.segment, segment);
            assert_eq!(ctu.segment, segment);
            assert_eq!(origin.ctu_address, map.address(point.0, point.1));
            assert_eq!(origin.substream, usize::from(bytes == SLICES));
            assert_eq!(cell.motion, evidence.predictions[0].motion);
            assert!(map.at(image.width, 0).is_none());

            let (nal, sets) = &input.0[segment];
            let tree = inspected.unwrap();
            check_nal(&tree, nal, sets);
            let s = map.width / 4;
            let mask = (1usize << cell.cu_log2) - 1;
            let ordinal = (point.1 & !mask) / 4 * s + (point.0 & !mask) / 4;
            let path = format!(
                "coding_tree_unit[{}].coding_unit[{ordinal}]",
                origin.ctu_address
            );
            let cu = tree.find_by_path(&path).unwrap();
            assert_eq!(cu.span, origin.cu);
            assert!(origin.cu.start.byte >= origin.substream_offset);
            assert!(origin.cu.byte_range().end <= nal.len());
        }
        assert_eq!(hashes, goldens, "{depth}-bit visible planes");
    }
}

fn check_nal(t: &SyntaxTree, nal: &Bytes, sets: &HevcParameterSets) {
    let (_, start) = sets.slice_and_data(nal).unwrap();
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    assert!(!t.is_partial());
    assert_eq!(t.root().unwrap().name(), "hevc_nalu");
    assert_eq!(t.root().unwrap().span.byte_range(), 0..nal.len());
    assert_eq!(
        t.find_by_path("ebsp_payload").unwrap().span.byte_range(),
        2..nal.len()
    );
    assert_eq!(
        t.find_by_path("nal_unit_type").unwrap().span.start,
        BitPos::new(0, 1)
    );
    assert_eq!(
        t.find_by_path("slice_segment_header")
            .unwrap()
            .span
            .byte_range(),
        2..start
    );
    let body = t.find_by_path("slice_segment_data").unwrap();
    assert_eq!(body.span.byte_range(), start..nal.len());
    let initial = t.find_by_path("substream[0].symbols.ivl_offset").unwrap();
    assert_eq!(initial.coding, BitCoding::Bits(9));
    assert_eq!(initial.span.start, BitPos::from_byte(start));
    assert_eq!(initial.span.effective_bits, 9);
    assert_eq!(
        initial.value,
        SyntaxValue::UInt(u64::from(nal[start]) * 2 + u64::from(nal[start + 1] >> 7))
    );
    assert_eq!(t.node_at_bit(initial.span.start), BitHit::Node(initial.id));
    // Verify coverage at every data scope. A refill can be absent for a bin
    // and EPBs can occur at scope boundaries, but data bits cannot overlap.
    let mut coverage = vec![(None, 0u32); t.nodes.len()];
    for node in &t.nodes[body.id.index() + 1..] {
        assert_eq!(node.status, NodeStatus::Ok);
        let parent = node.parent.unwrap();
        let scope = t.get(parent).unwrap();
        let (last, sum) = &mut coverage[parent.index()];
        let from = last.unwrap_or(scope.span.start);
        assert!(node.span.start >= from && node.span.end <= scope.span.end);
        if node.span.start != from {
            assert_eq!(node.span.start, from.shifted_bytes(1));
            assert!(t.ebsp_escapes.contains(&from.byte));
        }
        *last = Some(node.span.end);
        *sum += node.span.effective_bits;
    }
    for (id, (last, sum)) in coverage.into_iter().enumerate() {
        if let Some(end) = last {
            assert_eq!(
                (end, sum),
                (t.nodes[id].span.end, t.nodes[id].span.effective_bits)
            );
        }
    }
}

#[test]
#[ignore = "requires the H.265.1 .bit files in YAMS_HEVC_CONFORMANCE_DIR"]
fn hevc_conformance_native_planes() {
    // ITU-T H.265.1 test signals. Mount the unmodified files locally, e.g.
    // from the hevc-conformance directory in the FFmpeg FATE sample archive.
    let root = PathBuf::from(std::env::var_os("YAMS_HEVC_CONFORMANCE_DIR").unwrap());
    for (name, count, expected) in [
        (
            "WPP_A_ericsson_MAIN_2",
            48,
            [0xf593925d7dcff4f2, 0x065cf715d523aa11, 0x999a875ef2e62058],
        ),
        (
            "WPP_B_ericsson_MAIN10_2",
            48,
            [0xba7dc2fb1db148c0, 0xa0c9c851583fdbef, 0xdf85870cb65655ed],
        ),
        (
            "WPP_D_ericsson_MAIN10_2",
            48,
            [0x0b8221d88d0017d8, 0x9dd87999baa772c4, 0x47f900e9525d42c4],
        ),
        (
            "AMVP_A_MTK_4",
            30,
            [0x5630f1e95836160d, 0x1460460c2e00432a, 0xf181d0af07bb6ad6],
        ),
        (
            "RQT_A_HHI_4",
            2,
            [0x458e39ea0ee74ce2, 0x383bfd2915f805cc, 0xcb95bfb9cee9f0d9],
        ),
        (
            "CAINIT_A_SHARP_4",
            50,
            [0xf71fa7407a755d52, 0x3c5a5c59726d9dc1, 0x482b6bb6c9d2a251],
        ),
        (
            "SAO_A_MediaTek_4",
            60,
            [0xf8fe5a7e58397405, 0xe621af02fa512c31, 0x1503d41ead2dae82],
        ),
        (
            "SLIST_A_Sony_4",
            65,
            [0x61cd5f6bbe026df2, 0xc8d65cc016d8f919, 0x7d5754ff92d2fd4e],
        ),
        (
            "SLIST_B_Sony_8",
            65,
            [0x622ebe8158baeb39, 0xb5892ec6254bbcb4, 0xfb45f93c75e176f4],
        ),
        (
            "SLIST_D_Sony_9",
            65,
            [0x3512d048b42f03dd, 0xdc5957b3493f438f, 0x0d8016a33e5d5d66],
        ),
        (
            "ipcm_B_NEC_3",
            1,
            [0x1bf2c3f6b5c3c383, 0x571514011ffaeae4, 0x3fb37cc33ca47f80],
        ),
        (
            "DBLK_A_MAIN10_VIXS_2",
            8,
            [0x00b7a244f4b20411, 0x3361161b488178f5, 0xaa4cba9461544e05],
        ),
        (
            "DELTAQP_C_SONY_3",
            30,
            [0xaf58e622ac2ddaa1, 0x92cdb6984fde0048, 0x4e007b309418a563],
        ),
        (
            "CIP_A_Panasonic_3",
            2,
            [0x83a9fc6a59732429, 0x9c063db933c57498, 0xbb2cfa68bede93a5],
        ),
        (
            "CONFWIN_A_Sony_1",
            60,
            [0x96ee54ae4fe43353, 0xc0fc68dd4c54a14b, 0xa9151f674c2c9780],
        ),
        (
            "LTRPSPS_A_Qualcomm_1",
            500,
            [0x2ad1885797f68a3c, 0xb289ffa53c4ffe0f, 0x5a9a31044df38f42],
        ),
        (
            "RPLM_A_qualcomm_4",
            300,
            [0x2b70ec5db4b581f7, 0xcfa2311b41c70f2a, 0x5291f6c51272cdcd],
        ),
        (
            "WP_A_MAIN10_Toshiba_3",
            256,
            [0x6858d39e0d3e386c, 0xe6d55824c57852bc, 0x10b0457c752c8af0],
        ),
        (
            "MAXBINS_A_TI_4",
            2,
            [0x046654524819ac89, 0xc4f124ebf1a22de1, 0xe5592330dd304d65],
        ),
        (
            "RPS_A_docomo_4",
            44,
            [0xc409f2c56be19cc1, 0x6850ba0afcb350ec, 0xb27687cc992bec4a],
        ),
        (
            "TSKIP_A_MS_3",
            17,
            [0xc982558ca938255f, 0x609500af2647c126, 0x920ff9c1d827b8d6],
        ),
        (
            "TILES_A_Cisco_2",
            100,
            [0xcba2a062b30b2299, 0x13c96512cdfc6d27, 0x3468e51e66784850],
        ),
        (
            "DSLICE_A_HHI_5",
            50,
            [0x610c3e5700892483, 0xc6c92237cd651691, 0xb32f708ee6e00d10],
        ),
        (
            "AMP_A_Samsung_6",
            60,
            [0x1835d033727ba4b4, 0x8b4d66ef5a31f995, 0x0359136d350c8163],
        ),
    ] {
        conformance_planes(root.join(format!("{name}.bit")), count, expected);
    }
}

#[test]
#[ignore = "requires the H.265.1 range-extension files in YAMS_HEVC_REXT_DIR"]
fn hevc_range_extension_native_planes() {
    let root = PathBuf::from(std::env::var_os("YAMS_HEVC_REXT_DIR").unwrap());
    for (name, count, expected) in [
        (
            "ADJUST_IPRED_ANGLE_A_RExt_Mitsubishi_1.bit",
            3,
            [0x5b9d6058b2bcaf51, 0xc4f7df49e979bfee, 0xb4ce6c75247dde68],
        ),
        (
            "IPCM_A_RExt_NEC.bit",
            1,
            [0xb862898dabc44725, 0xc2a9aef003352b66, 0x5167f40931cb7afe],
        ),
        (
            "IPCM_B_RExt_NEC.bit",
            1,
            [0x8bc132b70ed88f0b, 0xcc73f0d3edb52512, 0xe6bdd4593d09b0d5],
        ),
        (
            "Main_422_10_A_RExt_Sony_1.bin",
            24,
            [0x5f242e633147b5fa, 0xb25c7df35e3fbfe3, 0xfd1d42e5a86cfab8],
        ),
        (
            "Main_422_10_B_RExt_Sony_1.bin",
            17,
            [0x96a30f05735ffc82, 0xb1abcc5d7875ac5e, 0x9fb83451588c6d7a],
        ),
        (
            "PERSIST_RPARAM_A_RExt_Sony_3.bit",
            2,
            [0x910380a5f4dfa7fd, 0xebac115e2ba2c2ee, 0x4b739be7d456dca7],
        ),
        (
            "QMATRIX_A_RExt_Sony_1.bit",
            20,
            [0xae7c09cb37f87351, 0x2add93548127ed22, 0xda4758d825fb4ab1],
        ),
        (
            "SAO_A_RExt_MediaTek_1.bit",
            8,
            [0x3d1fef5cb3865c56, 0x8ef6688b636ba259, 0xaeee76c01a24d195],
        ),
    ] {
        conformance_planes(root.join(name), count, expected);
    }
}

fn conformance_planes(path: PathBuf, count: usize, expected: [u64; 3]) {
    let name = path.display();
    let inputs = pictures(Bytes::from(fs::read(&path).unwrap()));
    assert_eq!(inputs.len(), count, "{name}");
    let mut decoder = Decoder::default();
    let mut hashes = INIT;
    for (i, input) in inputs.iter().enumerate() {
        let frame = input
            .decode(&mut decoder, i as u32, Capture::default())
            .unwrap_or_else(|e| panic!("{name} frame {i}: {e:?}"));
        update_planes(&mut hashes, &frame.image);
    }
    assert_eq!(hashes, expected, "{name}");
}

fn inspect_first(
    input: &PictureInput,
    focus: Option<InspectFocus>,
) -> (Result<DecodedPicture, DecodeError>, SyntaxTree) {
    let mut observed = None;
    let result = input.decode(
        &mut Decoder::default(),
        0,
        Capture {
            inspect: Some(Inspection {
                segment: 0,
                focus,
                receive: &mut |tree| observed = Some(tree),
            }),
            ..Default::default()
        },
    );
    (result, observed.unwrap())
}

#[test]
fn cross_component_cabac_bins_remain_attached_to_their_plane() {
    let input = pictures(Bytes::from_static(include_bytes!(
        "fixtures/cross-intra.h265"
    )))
    .remove(0);
    let (decoded, tree) = inspect_first(&input, None);
    decoded.unwrap();
    let (nal, sets) = &input.0[0];
    check_nal(&tree, nal, sets);
    // In the first TU the encoder chose +8 for Cb and -8 for Cr. Both
    // truncated unary values occupy four bins with no terminating zero.
    for c in 0..2 {
        let scope = tree.find_by_path(&format!("cross_comp_pred[{c}]")).unwrap();
        let bins: Vec<_> = tree
            .nodes
            .iter()
            .filter(|node| node.parent == Some(scope.id))
            .collect();
        assert_eq!(bins.len(), 5);
        for bin in &bins[..4] {
            assert_eq!(bin.name(), "log2_res_scale_abs_plus1");
            assert_eq!(bin.value, SyntaxValue::Bool(true));
        }
        assert_eq!(bins[4].name(), "res_scale_sign_flag");
        assert_eq!(bins[4].value, SyntaxValue::Bool(c == 1));
        let read = bins
            .iter()
            .find(|node| node.span.effective_bits > 0)
            .unwrap();
        assert_eq!(tree.node_at_bit(read.span.start), BitHit::Node(read.id));
        assert!(read.span.byte_range().end <= nal.len());
    }
}

#[test]
fn late_wpp_page_and_rbsp_tail_keep_full_nal_coordinates() {
    let mut input = pictures(Bytes::from_static(SLICES)).remove(0);
    let mut nal = input.0[0].0.to_vec();
    let n = nal.len();
    nal.extend([0, 0, 3, 0, 0]); // Two cabac_zero_word values, one EPB.
    input.0[0].0 = Bytes::from(nal);
    let (ordinary, t) = inspect_first(&input, None);
    let image = ordinary.unwrap().image;
    check_nal(&t, &input.0[0].0, &input.0[0].1);
    assert_eq!(t.ebsp_escapes, [(n + 2) as u32]);
    assert!(matches!(
        t.node_at_bit(BitPos::from_byte(n + 2)),
        BitHit::EmulationPreventionByte { .. }
    ));
    assert_eq!(t.root().unwrap().span.effective_bits, (n as u32 + 4) * 8);
    let second = t
        .find_by_path("substream[1].symbols.cabac_zero_word[1]")
        .unwrap();
    assert_eq!(second.span.byte_range(), n + 3..n + 5);
    assert_eq!(second.value, SyntaxValue::UInt(0));
    assert_eq!(second.coding, BitCoding::Bits(16));
    let ctu = t
        .find_by_path("substream[1].symbols.coding_tree_unit[7]")
        .unwrap();
    let group = t.arithmetic_group(ctu.id).unwrap();
    for focus in [InspectFocus::Byte(ctu.span.start.byte as usize + 1), group] {
        let (watched, page) = inspect_first(&input, Some(focus));
        assert_eq!(watched.unwrap().image, image);
        assert!(page.has_omitted_ranges());
        assert!(!page.output_budget_exhausted);
        assert_eq!(page.ebsp_escapes, t.ebsp_escapes);
        assert_eq!(page.root().unwrap().span, t.root().unwrap().span);
        assert_eq!(
            page.find_by_path("coding_tree_unit[7]").unwrap().span,
            ctu.span
        );
    }

    // A missing low byte belongs to the second word. Never lend it the
    // first byte of the next segment, even in an earlier page.
    input.0[0].0.truncate(n + 4);
    let plain = input
        .decode(&mut Decoder::default(), 0, Capture::default())
        .unwrap_err();
    let (truncated, prefix) = inspect_first(&input, Some(InspectFocus::Byte(2)));
    for error in [plain, truncated.unwrap_err()] {
        let DecodeError::Segment {
            segment: 0,
            position,
            source,
            ..
        } = error
        else {
            panic!("{error:?}")
        };
        assert_eq!(position, BitPos::from_byte(n + 4));
        assert!(matches!(
            *source,
            DecodeError::Data(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
    }
    let failed = prefix.find_by_path("cabac_zero_word[1]").unwrap();
    assert_eq!(failed.status, NodeStatus::Truncated);
    assert_eq!(failed.coding, BitCoding::Bits(16));
    assert_eq!(failed.span.byte_range(), n + 3..n + 4);
    assert_eq!(failed.span.effective_bits, 8);
    assert_eq!(prefix.diagnostics[0].span, failed.span);
    assert_eq!(prefix.root().unwrap().status, NodeStatus::Truncated);
}

#[test]
fn interrupted_or_incomplete_pictures_cannot_publish_reference_updates() {
    let inputs = pictures(Bytes::from_static(SLICES));
    let mut decoder = Decoder::default();
    let mut reference = Decoder::default();
    for d in [&mut decoder, &mut reference] {
        inputs[0].decode(d, 0, Capture::default()).unwrap();
    }
    let segments = inputs[1].segments();
    let mut callbacks = 0;
    let interrupted = decoder.decode(
        AccessUnit {
            id: 1,
            segments: &segments,
        },
        Capture::default(),
        || {
            callbacks += 1;
            callbacks == 14
        },
    );
    assert!(matches!(interrupted, Err(DecodeError::Cancelled)));
    let incomplete = decoder.decode(
        AccessUnit {
            id: 1,
            segments: &segments[..1],
        },
        Capture::default(),
        || false,
    );
    assert!(matches!(incomplete, Err(DecodeError::MissingCtu(8))));
    let mut short = inputs[1].clone();
    let last = &mut short.0[1].0;
    last.truncate(last.len() - 2);
    assert!(matches!(
        short.decode(&mut decoder, 1, Capture::default()),
        Err(DecodeError::Segment { segment: 1, .. })
    ));
    assert!(matches!(
        inputs[2].decode(&mut decoder, 2, Capture::default()),
        Err(DecodeError::MissingReference { .. })
    ));

    // Retry the same frame identity and use it for inter prediction.
    for (id, input) in inputs.iter().enumerate().skip(1) {
        let expected = input
            .decode(&mut reference, id as u32, Capture::default())
            .unwrap();
        let retried = input
            .decode(&mut decoder, id as u32, Capture::default())
            .unwrap();
        assert_eq!(retried.picture, expected.picture);
        assert_eq!(retried.image, expected.image);
    }
}

#[test]
fn full_resolution_chroma_preserves_the_original_slice_header() {
    let data = Bytes::from_static(include_bytes!("fixtures/chroma444.hevc"));
    let input = pictures(data).remove(0);
    let (nal, sets) = &input.0[0];
    let report = HevcNalUnit::inspect_bytes_with(nal.clone(), sets);
    assert_eq!(report.parsed.unwrap().payload, nal.slice(2..));
    assert!(
        report
            .tree
            .find_by_path("slice_segment_header.slice_type")
            .is_some()
    );
    assert!(report.tree.diagnostics.is_empty());
    let decoded = input
        .decode(&mut Decoder::default(), 0, Capture::default())
        .unwrap();
    assert_eq!(decoded.image.chroma_format, HevcChromaFormatIdc::Chroma444);
    for (plane, expected) in decoded.image.planes.iter().zip([174, 106, 144]) {
        assert_eq!(plane, &vec![expected; 32 * 32]);
    }
}

// SCM 8.8 (HM 16.21), gradients and synthetic screen patterns from 32×32 to 192×192. Plane hashes use the reference
// decoder's native little-endian output. Low-delay files have no reordering.
#[test]
fn screen_content_uses_active_tools_instead_of_a_profile_gate() {
    for (data, count, expected) in [
        (
            include_bytes!("fixtures/scc-tools.h265").as_slice(),
            1,
            [0x317f63d255ee3f5d, 0x36a17559ebf3a37d, 0x4fe2ba1f9820020d],
        ),
        (
            include_bytes!("fixtures/scc-ibc-delay.h265").as_slice(),
            5,
            [0x7d2e7830fdb918cb, 0xd59350447e7bd639, 0xb62145eb5edfcb8d],
        ),
        (
            include_bytes!("fixtures/scc-ibc-palette.h265").as_slice(),
            1,
            [0x19447d47e356854f, 0x9028fccf5f06c9ad, 0x56c825faa4f2e200],
        ),
        (
            include_bytes!("fixtures/scc-ibc-422.h265").as_slice(),
            1,
            [0x51a9633a4fdd676e, 0xa4721f2eec3e6a8a, 0x20e9527789f618de],
        ),
        (
            include_bytes!("fixtures/scc-ibc-wpp.h265").as_slice(),
            1,
            [0x5ce1c2d866591295, 0xbd8d2d27fc567eaf, 0x71699e9044ced7e2],
        ),
        (
            include_bytes!("fixtures/scc-palette-mono.h265").as_slice(),
            2,
            [0xb517b9dce50cf4a5, 0xcbf29ce484222325, 0xcbf29ce484222325],
        ),
        (
            include_bytes!("fixtures/scc-palette-pps.h265").as_slice(),
            2,
            [0xdfbe720e04caee70, 0x132ce73af4d4e35e, 0x0acbaa8508f95308],
        ),
        (
            include_bytes!("fixtures/scc-palette-422.h265").as_slice(),
            2,
            [0x439d0c83c15d13e1, 0x315de84a6e5c5b9a, 0xf35c155d498f4972],
        ),
        (
            include_bytes!("fixtures/scc-palette-wavefront.h265").as_slice(),
            1,
            [0xc1a027a87d01b3c5, 0x4c2ac0af3f8c2945, 0xf8f6ab48340a3485],
        ),
        (
            include_bytes!("fixtures/scc-palette-tiles.h265").as_slice(),
            1,
            [0xc1a027a87d01b3c5, 0x4c2ac0af3f8c2945, 0xf8f6ab48340a3485],
        ),
        (
            include_bytes!("fixtures/scc-act.h265").as_slice(),
            1,
            [0xcee9fb4e1187ad2c, 0xe0ff98fa0dabbabb, 0x083d2c683966f36a],
        ),
        (
            include_bytes!("fixtures/scc-act-offsets.h265").as_slice(),
            5,
            [0xbe1e7fb277d978ce, 0x762d11713b27d359, 0x5094e0d54001ba1f],
        ),
        (
            include_bytes!("fixtures/scc-act-bypass.h265").as_slice(),
            2,
            [0x9310f03047c05b9d, 0xd62860e914a9d4b2, 0xad19b95fcdecb0cf],
        ),
        (
            include_bytes!("fixtures/scc-intra.h265").as_slice(),
            1,
            [0xce730d73926e74ce, 0x4c66e66b121ba5e4, 0xacf6567e09e2c8d6],
        ),
        (
            include_bytes!("fixtures/scc-integer.h265").as_slice(),
            5,
            [0x3f61e314fc5e310c, 0x6d24af1f83ce2810, 0x080109cec989e916],
        ),
        (
            include_bytes!("fixtures/scc-adaptive.h265").as_slice(),
            5,
            [0x3ba0d18d44a157b2, 0xb8f627aa15887888, 0x0dc5816d1ce1a50e],
        ),
    ] {
        let inputs = pictures(Bytes::from_static(data));
        assert_eq!(inputs.len(), count);
        let mut hashes = INIT;
        let mut decoder = Decoder::default();
        for (id, input) in inputs.iter().enumerate() {
            let (nal, sets) = &input.0[0];
            let parsed = sets.parse_slice(nal).unwrap();
            assert!(
                sets.decoder_parameters(parsed.pps_id)
                    .unwrap()
                    .supports_reconstruction
            );
            let frame = input
                .decode(&mut decoder, id as u32, Capture::default())
                .unwrap();
            update_planes(&mut hashes, &frame.image);
        }
        assert_eq!(hashes, expected);
    }
}

#[test]
fn screen_content_signals_motion_precision_only_in_adaptive_inter_slices() {
    for (data, adaptive) in [
        (
            include_bytes!("fixtures/scc-adaptive.h265").as_slice(),
            true,
        ),
        (
            include_bytes!("fixtures/scc-integer.h265").as_slice(),
            false,
        ),
    ] {
        let inputs = pictures(Bytes::from_static(data));
        assert_eq!(inputs.len(), 5);
        for (input, expected) in inputs.iter().zip([
            None,
            Some((42, true)),
            Some((47, true)),
            Some((47, false)),
            Some((41, false)),
        ]) {
            let (nal, sets) = &input.0[0];
            let (_, start) = sets.slice_and_data(nal).unwrap();
            let report = HevcNalUnit::inspect_bytes_with(nal.clone(), sets);
            assert_eq!(report.parsed.unwrap().payload, nal.slice(2..));
            assert!(report.tree.diagnostics.is_empty());
            let flag = report
                .tree
                .find_by_path("slice_segment_header.use_integer_mv_flag");
            if let Some((bit, integer)) = expected.filter(|_| adaptive) {
                let node = flag.unwrap();
                assert_eq!(node.value, SyntaxValue::Bool(integer));
                assert_eq!(node.span.start.to_wire_bits(), bit);
                assert_eq!(node.span.end.to_wire_bits(), bit + 1);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
                let i = bit as usize;
                assert!(i < start * 8);
                assert_eq!(nal[i / 8] & (128 >> (i % 8)) != 0, integer);
                let mut changed = nal.to_vec();
                changed[i / 8] ^= 128 >> (i % 8);
                assert_eq!(sets.slice_and_data(&changed).unwrap().1, start);
            } else {
                assert!(flag.is_none());
            }
        }
    }
}

#[test]
fn palette_symbols_and_escape_values_preserve_their_cabac_positions() {
    let mut input = pictures(Bytes::from_static(include_bytes!(
        "fixtures/scc-palette-pps.h265"
    )))
    .remove(0);
    let (decoded, tree) = inspect_first(&input, None);
    let (nal, sets) = &input.0[0];
    check_nal(&tree, nal, sets);
    let direct = input
        .decode(&mut Decoder::default(), 0, Capture::default())
        .unwrap();
    assert_eq!(decoded.unwrap().image, direct.image);
    for (name, parent) in [
        ("palette_idx_idc", "palette_index"),
        ("palette_run_prefix", "palette_run"),
        ("palette_escape_val", "palette_escape"),
    ] {
        let mut found = false;
        for node in tree.nodes.iter().filter(|n| n.name() == name) {
            assert_eq!(tree.get(node.parent.unwrap()).unwrap().name(), parent);
            if node.span.effective_bits != 0 {
                assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
                found = true;
            }
        }
        assert!(found, "{name}");
    }
    let boundary = tree
        .nodes
        .iter()
        .rev()
        .find(|n| {
            n.name() == "palette_escape_val" && n.span.effective_bits != 0 && n.span.start.bit == 0
        })
        .unwrap()
        .span
        .start
        .byte as usize;
    check_truncated_symbol(&mut input, boundary, "palette_escape_val");
}

#[test]
fn adaptive_colour_flags_belong_to_their_transform_units() {
    let mut input = pictures(Bytes::from_static(include_bytes!("fixtures/scc-act.h265"))).remove(0);
    let (decoded, tree) = inspect_first(&input, None);
    let (nal, sets) = &input.0[0];
    check_nal(&tree, nal, sets);
    let direct = input
        .decode(&mut Decoder::default(), 0, Capture::default())
        .unwrap();
    assert_eq!(decoded.unwrap().image, direct.image);
    let flags: Vec<_> = tree
        .nodes
        .iter()
        .filter(|n| n.name() == "tu_residual_act_flag")
        .collect();
    assert!(flags.iter().any(|n| n.value == SyntaxValue::Bool(true)));
    for flag in &flags {
        assert_eq!(
            tree.get(flag.parent.unwrap()).unwrap().name(),
            "transform_unit"
        );
        if flag.span.effective_bits != 0 {
            assert_eq!(tree.node_at_bit(flag.span.start), BitHit::Node(flag.id));
        }
    }
    let boundary = flags
        .iter()
        .rev()
        .find(|n| n.span.effective_bits != 0)
        .unwrap()
        .span
        .start
        .byte as usize;
    check_truncated_symbol(&mut input, boundary, "tu_residual_act_flag");
}

fn check_truncated_symbol(input: &mut PictureInput, boundary: usize, name: &str) {
    input.0[0].0.truncate(boundary);
    let plain = input
        .decode(&mut Decoder::default(), 0, Capture::default())
        .unwrap_err();
    let (inspected, prefix) = inspect_first(input, None);
    for error in [plain, inspected.unwrap_err()] {
        let DecodeError::Segment {
            segment: 0,
            position,
            source,
            ..
        } = error
        else {
            panic!("{error:?}")
        };
        assert_eq!(position, BitPos::from_byte(boundary));
        assert!(matches!(
            *source,
            DecodeError::Data(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
    }
    assert_eq!(prefix.root().unwrap().status, NodeStatus::Truncated);
    let failed = prefix
        .nodes
        .iter()
        .find(|n| n.name() == name && n.status == NodeStatus::Truncated)
        .unwrap();
    assert_eq!(prefix.diagnostics[0].span, failed.span);
    assert_eq!(failed.span.start, BitPos::from_byte(boundary));
}

#[test]
fn wavefront_rejects_a_mid_row_slice_that_continues_into_the_next_row() {
    // The independent slice starts at CTU 2 in a 3-column picture.
    // Its dependent segment at CTU 3 would carry stale predictor state.
    let input = pictures(Bytes::from_static(include_bytes!(
        "fixtures/scc-palette-mid-row.h265"
    )))
    .remove(0);
    let plain = input.decode(&mut Decoder::default(), 0, Capture::default());
    let mut observed = None;
    let watched = input.decode(
        &mut Decoder::default(),
        0,
        Capture {
            inspect: Some(Inspection {
                segment: 2,
                focus: None,
                receive: &mut |tree| observed = Some(tree),
            }),
            ..Default::default()
        },
    );
    let (nal, sets) = &input.0[2];
    let (_, start) = sets.slice_and_data(nal).unwrap();
    for result in [plain, watched] {
        let DecodeError::Segment {
            segment: 2,
            ctu: 3,
            position,
            source,
            ..
        } = result.unwrap_err()
        else {
            panic!("unreported WPP boundary")
        };
        assert_eq!(position, BitPos::from_byte(start));
        assert!(matches!(
            *source,
            DecodeError::Invalid("mid-row WPP slice or segment crosses rows")
        ));
    }
    let tree = observed.unwrap();
    assert!(!tree.diagnostics.is_empty());
    assert_eq!(tree.root().unwrap().status, NodeStatus::Invalid);
    assert_eq!(
        tree.find_by_path("slice_segment_header.dependent_slice_segment_flag")
            .unwrap()
            .value,
        SyntaxValue::Bool(true)
    );
}
