//! Native AV2 producer evidence. Compare against the public presentation
//! and unit indexes so a display trigger cannot stand in for a tile OBU.
use super::*;

#[test]
fn integer_luma_follows_slot_reads_through_a_deferred_and_a_hidden_producer() {
    // AVM 1.0.0 AV2_GET_REFERENCE after IVF records 0 and 1: hidden slot
    // 0 at (48,48) and slot 1 at (32,32) both read 44. avmdec's second
    // output has Y=44 at (0,0). Picture 2 is only displayed much later.
    let file = "../../codec/av2/tests/data/avm-overlay.ivf";
    let pictures = report(&["query", "pictures", file]);
    let rows = &pictures["data"]["rows"];
    let trace = |depth, status| {
        json_status(
            &[
                "video",
                "trace",
                file,
                "--display",
                "1",
                "--xy",
                "0,0",
                "--depth",
                depth,
                "--require-complete",
            ],
            status,
        )
    };
    let result = trace("1", 0);
    let nodes = result["data"]["graph"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(rows[0]["output"], "hidden");
    assert_eq!(rows[2]["display"], 11);
    assert_eq!(nodes[0]["trigger"], result["selection"]["action"]);
    assert!(nodes[1].get("trigger").is_none());
    for (index, owner, source, local, slot, delta, at) in [
        (0, 5, 2, 3, 1, [256, 256], [32, 32]),
        (1, 2, 0, 0, 0, [128, 128], [48, 48]),
    ] {
        let node = &nodes[index];
        assert_eq!(node["address"]["picture"], owner);
        assert_eq!(node["unit"], rows[owner]["unit_ids"][0]);
        assert_eq!(node["producer"], rows[owner]["action"]);
        assert_eq!(node["record"], 1);
        assert_eq!(node["value"], 44);
        let op = &node["operations"][0];
        assert_eq!(op["operation"], "av2_integer_translation");
        assert_eq!(op["picture"], source);
        assert_eq!(op["record"], rows[source]["record"]);
        assert_eq!(op["producer"], rows[source]["action"]);
        assert_eq!(op["source_unit"], rows[source]["unit_ids"][0]);
        assert_eq!(op["ref_idx"], local);
        assert_eq!(op["slot"], slot);
        assert_eq!(op["delta"], json!(delta));
        assert_eq!(op["denominator"], 8);
        assert!(op.get("component_denominators").is_none());
        let link = if index == 0 {
            json!({"node": 1})
        } else {
            json!("depth_limit_reached")
        };
        assert_eq!(
            op["edges"],
            json!([{"at":at,"value":44,"role":"integer_sample","link":link}])
        );
    }
    // A later action releases picture 2, retaining its original block and
    // source even though the trigger belongs to a different IVF record.
    let delayed = report(&["video", "trace", file, "--display", "11", "--xy", "32,32"]);
    let root = &delayed["data"]["graph"]["nodes"][0];
    assert_eq!(root["trigger"], delayed["selection"]["action"]);
    assert_ne!(root["trigger"], root["producer"]);
    assert_eq!(root["producer"], nodes[1]["producer"]);
    assert_eq!(root["record"], nodes[1]["record"]);
    assert_eq!(root["operations"], nodes[1]["operations"]);
    let partial = trace("2", 5);
    assert_eq!(partial["status"], "partial");
    assert_eq!(
        partial["data"]["graph"]["nodes"][1]["operations"][0]["edges"][0]["link"],
        "unverified"
    );
}

#[test]
fn integer_luma_keeps_the_actual_edge_read_and_rejects_coincidental_matches() {
    let overlay = "../../codec/av2/tests/data/avm-overlay.ivf";
    let tiles = "../../codec/av2/tests/data/avm-bru-tiles-10.obu";
    let mono = "../../codec/av2/tests/data/avm-alpha-reordered.obu";
    let groups = "../../codec/av2/tests/data/avm-bru-groups.obu";
    let scaled = "../../codec/av2/tests/data/avm-mlayer-scaled.obu";
    let filtered = "../../codec/av2/tests/data/avm-ras-unrestricted.obu";
    // Independent avmdec --skip-film-grain raw Y planes, native bit depth.
    for (file, id, xy, bits, value, delta, at, extended) in [
        (
            overlay,
            "4",
            "16,16",
            8,
            156,
            [-304, -312],
            [0, 0],
            Some([-22, -23]),
        ),
        (tiles, "3", "32,0", 10, 200, [0, 0], [32, 0], None),
        (mono, "1", "0,0", 8, 0, [200, -32], [25, 0], Some([25, -4])),
    ] {
        let r = report(&[
            "video",
            "trace",
            file,
            "--picture",
            id,
            "--xy",
            xy,
            "--require-complete",
        ]);
        let node = &r["data"]["graph"]["nodes"][0];
        assert_eq!(node["value"], value);
        assert_eq!(node["bit_depth"], bits);
        let op = &node["operations"][0];
        assert_eq!(op["operation"], "av2_integer_translation");
        assert_eq!(op["delta"], json!(delta));
        let edge = &op["edges"][0];
        assert_eq!(edge["at"], json!(at));
        assert_eq!(edge["extended_from"], json!(extended));
        assert_eq!(edge["value"], value);
        assert_eq!(edge["role"], "integer_sample");
    }
    for (file, id, xy, component) in [
        (mono, "1", "0,0", "cr"),       // no chroma plane
        (filtered, "2", "16,48", "cb"), // shared chroma block, integer Y and MV
        (overlay, "7", "0,0", "y"),     // compound with coded residual
        (tiles, "3", "192,0", "y"),     // partial BRU
        (groups, "4", "192,192", "y"),  // weighted, 95 -> 97
        (groups, "4", "220,192", "y"),  // same weighted block, 50 -> 50
        (scaled, "1", "0,0", "y"),      // scaled leaf with residual
        (filtered, "1", "24,24", "y"),  // integer MV with active filters
    ] {
        probe(
            &[
                "video",
                "trace",
                file,
                "--picture",
                id,
                "--xy",
                xy,
                "--component",
                component,
            ],
            4,
        );
    }
}

#[test]
fn fractional_filters_use_the_selected_kernel_and_the_source_samples() {
    // AVM 1.0.0, 4:2:2 at 8 bits. Change only the second picture's
    // fixed interpolation_filter, media bits [8929,8931). avmdec gives
    // distinct top-left predictions for identical references and MVs.
    let data = include_bytes!("../../../../../codec/av2/tests/data/avm-fractional-422.obu");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filters.obu");
    for (i, (filter, values)) in [
        ("regular", [187, 188, 138]),
        ("smooth", [182, 186, 137]),
        ("sharp", [187, 189, 139]),
        ("bilinear", [186, 188, 138]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bytes = data.to_vec();
        assert_eq!(bytes[1116] & 0x60, 0);
        bytes[1116] |= (i as u8) << 5;
        std::fs::write(&path, bytes).unwrap();
        for (plane, component) in ["y", "cb", "cr"].into_iter().enumerate() {
            let r = report(&[
                "video",
                "trace",
                path.to_str().unwrap(),
                "--picture",
                "1",
                "--xy",
                "0,0",
                "--component",
                component,
                "--require-complete",
            ]);
            let node = &r["data"]["graph"]["nodes"][0];
            let op = &node["operations"][0];
            assert_eq!(op["operation"], "av2_fractional_translation");
            assert_eq!(op["filter"], filter);
            assert_eq!(op["picture"], 0);
            assert_eq!(op["ref_idx"], 0);
            assert_eq!(op["slot"], 0);
            assert_eq!(op["delta"], json!([15, -23]));
            assert_eq!(op["denominator"], 8);
            let chroma = plane != 0;
            if chroma {
                assert_eq!(op["component_denominators"], json!([16, 8]));
            } else {
                assert!(op.get("component_denominators").is_none());
            }
            assert_eq!(op["phase_16"], json!([if chroma { 15 } else { 14 }, 2]));
            assert_eq!(
                op["reference_extent"],
                json!([if chroma { 32 } else { 64 }, 64])
            );
            assert_eq!(op["coefficient_denominator"], 64);
            assert_eq!(op["interpolated"], values[plane]);
            assert_eq!(op["interpolated"], node["value"]);
            assert_eq!(node["value"], r["data"]["samples"]["value"]);
            let edges = op["edges"].as_array().unwrap();
            let first = &edges[0];
            if filter == "bilinear" {
                assert_eq!(edges.len(), 4);
                let x = if chroma { 0 } else { 1 };
                assert_eq!(first["extended_from"], json!([x, -3]));
                assert_eq!(first["at"], json!([x, 0]));
                assert_eq!(first["value"], [177, 194, 163][plane]);
                assert_eq!(
                    first["role"]["fir"],
                    json!([if chroma { 4 } else { 8 }, 56])
                );
            } else {
                assert_eq!(edges.len(), 64);
                assert_eq!(
                    first["extended_from"],
                    json!([if chroma { -3 } else { -2 }, -6])
                );
                assert_eq!(first["at"], json!([0, 0]));
                assert_eq!(first["value"], [156, 194, 163][plane]);
                if filter == "regular" {
                    assert_eq!(first["role"], "loaded_only");
                    assert_eq!(first["link"], "loaded_only");
                    assert!(edges.iter().any(|edge| {
                        edge["role"]["fir"]
                            .as_array()
                            .is_some_and(|pair| pair.iter().any(|v| v.as_i64().unwrap() < 0))
                    }));
                }
            }
        }
    }
}

#[test]
fn fractional_sampling_uses_plane_phases_and_rejects_residuals() {
    let full = "../../codec/av2/tests/data/avm-fractional-444-10.obu";
    let half = "../../codec/av2/tests/data/avm-overlay.ivf";
    let mono = "../../codec/av2/tests/data/avm-alpha-reordered.obu";
    let edge = "../../codec/av2/tests/data/avm-edge-24x48-10.obu";
    // Independent AVM 1.0.0 raw outputs, at each plane's native precision.
    for (file, id, xy, plane, phase, count, value) in [
        (full, "1", "17,11", "y", [14, 4], 64, 247),
        (full, "1", "17,11", "cb", [14, 4], 64, 292),
        (full, "1", "17,11", "cr", [14, 4], 64, 510),
        (half, "4", "16,16", "cb", [0, 8], 8, 47),
        (half, "4", "16,32", "cr", [8, 0], 8, 127),
        (mono, "3", "0,0", "y", [0, 4], 8, 0),
        (edge, "1", "0,0", "cr", [8, 8], 64, 407),
    ] {
        let r = report(&[
            "video",
            "trace",
            file,
            "--picture",
            id,
            "--xy",
            xy,
            "--component",
            plane,
            "--require-complete",
        ]);
        let node = &r["data"]["graph"]["nodes"][0];
        let op = &node["operations"][0];
        assert_eq!(op["operation"], "av2_fractional_translation");
        assert_eq!(op["phase_16"], json!(phase));
        assert_eq!(op["edges"].as_array().unwrap().len(), count);
        assert_eq!(node["value"], value);
        assert_eq!(op["interpolated"], value);
        if file == full {
            assert_eq!(node["bit_depth"], 10);
            assert_eq!(op["delta"], json!([-25, -30]));
        }
    }
    // The top-left 4:4:4 leaf has a coded residual. Cb on the 4:2:0
    // edge vector is deblocked independently of Cr.
    for (file, component) in [(full, "cb"), (edge, "cb")] {
        probe(
            &[
                "video",
                "trace",
                file,
                "--picture",
                "1",
                "--xy",
                "0,0",
                "--component",
                component,
            ],
            4,
        );
    }
}

// AVM 1.0.0, two synthetic I420 frames. For f=0,1 and p=0,1,2 clamp
// x=j+f*dx/d, y=i+f*dy/d to the plane, with d=8 for Y and 16 for Cb/Cr.
// round(2^(depth-8)*(128+30*sin(.19x+.23y+p)+27*cos(.37x-.21y+p)
//                    +15*sin(.60x+.07y+p)+11*cos(.11x+.27y+p))).
// avmenc --obu --passes=1 --threads=1 --limit=2 --cpu-used=5 --lag-in-frames=0
// --kf-max-dist=99 --test-decode=fatal --i420 --profile=0 --width=64 --height=h
// --input-chroma-subsampling-x=1 --input-chroma-subsampling-y=1 --bit-depth=depth
// --input-bit-depth=depth --end-usage=q --qp=q --resize-mode=1
// --resize-kf-denominator=k --resize-denominator=t and --enable-<tool>=0 for
// warped-motion, warp-extend, warp-delta, warp-causal, six-param-warp-delta,
// opfl-refine, refinemv, tip, bawp, global-motion, deblocking, cdef, gdf, ccso,
// restoration. For (depth,h,q,k,t,dx,dy), avmdec --rawvideo --skip-film-grain
// --output-bit-depth=depth gives these SHA-256 digests.
// (8,64,135,11,8,-7,9) af54d87060560592e4e739157d0c3f4f48433e812d0e3d2b878b35690ce3172c
// (10,56,124,8,13,-9,12) eaf968ab687a34a1b42f1cff0205272e4092a49ae90678c2b39988b4b70516bb
const SCALED_8: &str = "../../codec/av2/tests/data/avm-scaled-420-8.obu";
const SCALED_10: &str = "../../codec/av2/tests/data/avm-scaled-420-10.obu";

fn single_prediction(file: &str, picture: &str, xy: &str, component: &str) -> Value {
    let mut r = report(&[
        "video",
        "trace",
        file,
        "--picture",
        picture,
        "--xy",
        xy,
        "--component",
        component,
        "--require-complete",
    ]);
    let node = &mut r["data"]["graph"]["nodes"][0];
    assert!(node.get("blend").is_none());
    assert_eq!(node["operations"].as_array().unwrap().len(), 1);
    let op = node["operations"][0].take();
    assert_eq!(op["interpolated"], node["value"]);
    op
}

// AVM outputs, with the actual component kernel and the model before
// subsampling. Chroma uses the same query in visible luma coordinates.
#[test]
fn affine_prediction_preserves_component_kernel_and_reference_reads() {
    const LOCAL: &str = "../../codec/av2/tests/data/avm-local-warp.obu";
    const GLOBAL: &str = "../../codec/av2/tests/data/avm-global-warp.obu";
    const SCALED: &str = "../../codec/av2/tests/data/avm-global-warp-scaled.obu";
    let affine = |file, picture, xy, component, value, loaded| {
        let op = single_prediction(file, picture, xy, component);
        assert_eq!(op["operation"], "av2_affine_prediction");
        assert_eq!(op["coefficient_denominator"], 128);
        assert_eq!(op["interpolated"], value);
        assert_eq!(op["source_unit"], op["record"]);
        assert!(op.get("delta").is_none() && op.get("filter").is_none());
        let edges = op["edges"].as_array().unwrap();
        assert_eq!(
            edges.iter().filter(|e| e["link"] == "loaded_only").count(),
            loaded
        );
        op
    };
    for (component, value) in [("y", 139), ("cb", 123)] {
        let op = affine(LOCAL, "1", "0,0", component, value, 0);
        assert_eq!(op["source"], "local");
        assert_eq!(
            op["matrix"],
            json!([89088, -80896, 65536, -1024, 1024, 65536])
        );
        assert_eq!(op["shear"], json!([0, -1024, 1024, 0]));
        assert_eq!(op["kernel"], "affine_8x8");
        assert!(op["edges"][0].get("extended_from").is_some());
    }
    let y = affine(GLOBAL, "2", "24,80", "y", 162, 2);
    assert_eq!(y["source"], "global");
    assert_eq!(y["slot"], 1);
    assert_eq!(y["picture"], 1);
    assert_eq!(y["shear"], json!([0, -1856, 1856, 64]));
    assert_eq!(y["unit_origin"], json!([24, 80]));
    for (component, value) in [("cb", 152), ("cr", 114)] {
        let op = affine(GLOBAL, "2", "24,80", component, value, 28);
        assert_eq!(op["matrix"], y["matrix"]);
        assert_eq!(op["kernel"], "extended_4x4");
        assert_eq!(op["unit_origin"], json!([12, 40]));
        assert_eq!(op["bounds"], json!([[8, 19], [36, 51]]));
        assert_eq!(op["phase_64"], json!([56, 25]));
        assert_eq!(op["step_1024"], json!([1024, 1024]));
    }
    for (component, value, vertical, loaded) in
        [("y", 110, 57, 49), ("cb", 124, 62, 52), ("cr", 141, 62, 52)]
    {
        let op = affine(SCALED, "1", "64,16", component, value, loaded);
        assert_eq!(op["step_1024"], json!([910, 910]));
        assert_eq!(op["phase_64"], json!([63, vertical]));
    }
    let op = affine(SCALED, "1", "72,24", "y", 64, 2);
    assert_eq!(op["phase_64"], json!([0, 14]));
    assert_eq!(op["edges"].as_array().unwrap().len(), 8);
    assert_eq!(op["edges"][0]["at"], json!([65, 18]));
    assert_eq!(op["edges"][0]["role"], "loaded_only");

    // A genuine residual still precludes a prediction-only proof.
    probe(
        &["video", "trace", LOCAL, "--picture", "1", "--xy", "112,0"],
        4,
    );
}

#[test]
fn compound_warp_rounds_once_and_keeps_the_translated_leg_in_list_order() {
    const LOCAL: &str = "../../codec/av2/tests/data/avm-local-compound-warp.obu";
    const GLOBAL: &str = "../../codec/av2/tests/data/avm-global-warp.obu";
    let check =
        |file: &str, xy, component, values: [i32; 2], expected: i32, translation: Option<usize>| {
            let r = report(&[
                "video",
                "trace",
                file,
                "--picture",
                "2",
                "--xy",
                xy,
                "--component",
                component,
                "--require-complete",
            ]);
            let root = &r["data"]["graph"]["nodes"][0];
            assert_eq!(root["blend"], "equal_average");
            assert_eq!(root["value"], expected);
            assert_eq!(root["value"], r["data"]["samples"]["value"]);
            let ops = root["operations"].as_array().unwrap();
            assert_eq!(ops.len(), 2);
            for (i, op) in ops.iter().enumerate() {
                assert_eq!(op["ref_list"], i);
                assert_eq!(op["ref_idx"], i);
                assert_eq!(op["slot"], i);
                assert_eq!(op["source_unit"], op["record"]);
                assert_eq!(op["fractional_bits"], 4);
                assert_eq!(op["interpolated"], values[i]);
                assert!(!op["edges"].as_array().unwrap().is_empty());
                assert!(op.get("wedge_mask").is_none());
                if Some(i) == translation {
                    assert_eq!(op["operation"], "av2_compound_translation");
                    assert_eq!(op["delta"], json!([0, 0]));
                    assert_eq!(op["edges"].as_array().unwrap().len(), 1);
                } else {
                    assert_eq!(op["operation"], "av2_compound_affine");
                    assert_eq!(op["coefficient_denominator"], 128);
                    if file == LOCAL {
                        assert_eq!(op["source"], "local");
                        assert_eq!(op["current_size"], json!([64, 64]));
                        assert_eq!(op["reference_size"], json!([64, 64]));
                    } else {
                        assert_eq!(op["source"], "global");
                    }
                    assert!(op.get("delta").is_none() && op.get("filter").is_none());
                }
            }
            assert_eq!((values[0] + values[1] + 16) >> 5, expected);
        };
    // AVM 1.0.0, NEW_NEWMV with a different local fit for each list.
    check(LOCAL, "32,0", "y", [2675, 2929], 175, None);
    check(LOCAL, "32,0", "cb", [1345, 1416], 86, None);
    check(LOCAL, "0,32", "cr", [1884, 2139], 126, None);
    // AVM 1.0.0 gives 209 and 135. Rounding each input first gives 210 and 136.
    check(GLOBAL, "40,16", "y", [3331, 3370], 209, None);
    check(GLOBAL, "0,16", "cb", [2184, 2144], 135, None);

    // Replace one 18-bit global motion record with is_global = 0, fixing
    // the frame length and alignment without changing the tile bytes.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.obu");
    for (index, header, q4, expected) in [
        (
            0,
            [0x60, 2, 0],
            [[1904, 2915], [2288, 1896], [2496, 1083]],
            [151, 131, 112],
        ),
        (
            1,
            [0xc4, 4, 0],
            [[2948, 2608], [1908, 2304], [1056, 1856]],
            [174, 132, 91],
        ),
    ] {
        let mut bytes = std::fs::read(GLOBAL).unwrap();
        let start = bytes.len() - 238;
        assert_eq!(&bytes[start + 9..start + 14], &[0xc4, 4, 0x30, 1, 0]);
        bytes[start] = 234;
        bytes.splice(start + 9..start + 14, header);
        std::fs::write(&path, bytes).unwrap();
        for (i, component) in ["y", "cb", "cr"].into_iter().enumerate() {
            check(
                path.to_str().unwrap(),
                "0,8",
                component,
                q4[i],
                expected[i],
                Some(index),
            );
        }
    }
}

fn scaled_prediction(file: &str, picture: &str, xy: &str, component: &str) -> Value {
    let op = single_prediction(file, picture, xy, component);
    assert_eq!(op["operation"], "av2_scaled_translation");
    assert_eq!(op["denominator"], 8);
    assert_eq!(op["coefficient_denominator"], 64);
    op
}

#[test]
fn scaled_translation_uses_the_plane_block_origin_and_the_rounded_step() {
    // Only change interpolation_filter at media bits [4437,4439).
    // Scaling (32,10) afresh would give vertical phase 0 instead of 1.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scale.obu");
    for (i, (filter, values)) in [
        ("regular", [544, 673, 360, 594]),
        ("smooth", [544, 668, 368, 596]),
        ("sharp", [547, 674, 358, 594]),
        ("bilinear", [544, 672, 363, 596]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut data = std::fs::read(SCALED_10).unwrap();
        assert_eq!(data[554] & 6, 0);
        data[554] |= (i as u8) << 1;
        std::fs::write(&path, data).unwrap();
        for (j, (xy, component, phase)) in [
            ("32,10", "y", [3, 1]),
            ("32,13", "y", [3, 0]),
            ("32,0", "cb", [12, 15]),
            ("32,0", "cr", [12, 15]),
        ]
        .into_iter()
        .enumerate()
        {
            let op = scaled_prediction(path.to_str().unwrap(), "1", xy, component);
            assert_eq!(op["interpolated"], values[j]);
            assert_eq!(op["filter"], filter);
            assert_eq!(op["phase_16"], json!(phase));
            assert_eq!(op["delta"], json!([-8, 6]));
            let scale = &op["scale"];
            assert_eq!(scale["current_size"], json!([39, 34]));
            assert_eq!(scale["reference_size"], json!([64, 56]));
            assert_eq!(scale["step_1024"], json!([1680, 1687]));
            if component == "y" {
                assert_eq!(scale["block_origin"], json!([32, 0]));
                assert_eq!(scale["block_size"], json!([8, 16]));
                assert_eq!(scale["start_1024"], json!([52454, 1628]));
            } else {
                assert_eq!(op["component_denominators"], json!([16, 16]));
                assert_eq!(op["reference_extent"], json!([32, 28]));
                assert_eq!(scale["block_origin"], json!([16, 0]));
                assert_eq!(scale["block_size"], json!([4, 8]));
                assert_eq!(scale["start_1024"], json!([26407, 996]));
            }
            let edges = op["edges"].as_array().unwrap();
            assert_eq!(edges.len(), if filter == "bilinear" { 4 } else { 64 });
            if j == 1 {
                let row = if filter == "bilinear" { 0 } else { 3 };
                for (k, edge) in edges.iter().enumerate() {
                    if k / edges.len().isqrt() != row {
                        assert_eq!(edge["link"], "loaded_only");
                    }
                }
            }
        }
    }
    let op = scaled_prediction(SCALED_10, "1", "0,32", "y");
    assert_eq!(op["scale"]["start_1024"], json!([-900, 55598]));
    assert_eq!(op["interpolated"], 485);
    let edge = &op["edges"][9];
    assert_eq!(edge["extended_from"], json!([-3, 52]));
    assert_eq!(edge["at"], json!([0, 52]));
    assert_eq!(edge["role"]["fir"], json!([1, 1]));
    assert_eq!(edge["value"], 410);
}

#[test]
fn scaled_zero_phase_keeps_prefetched_rows_and_rejects_hidden_padding() {
    for (xy, component, at, value) in [
        ("5,6", "y", [3, 5], 168),
        ("12,2", "cb", [4, 1], 103),
        ("12,2", "cr", [4, 1], 76),
    ] {
        let op = scaled_prediction(SCALED_8, "1", xy, component);
        assert_eq!(op["scale"]["reference_size"], json!([47, 47]));
        assert_eq!(op["scale"]["step_1024"], json!([752, 752]));
        let side = if component == "y" { 48 } else { 24 };
        assert_eq!(op["reference_extent"], json!([side, side]));
        assert_eq!(op["delta"], json!([-6, 8]));
        assert_eq!(op["phase_16"], json!([0, 0]));
        let edges = op["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 8);
        assert_eq!(edges[3]["at"], json!(at));
        assert_eq!(edges[3]["value"], value);
        assert_eq!(edges[3]["role"]["fir"], json!([64, 64]));
        assert_eq!(
            edges.iter().filter(|e| e["link"] == "loaded_only").count(),
            7
        );
    }
    // Fixed bilinear at media bits [4160,4162) preloads a 2x2 window.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bilinear.obu");
    let mut bytes = std::fs::read(SCALED_8).unwrap();
    assert_eq!(bytes[520] & 0xc0, 0);
    bytes[520] |= 0xc0;
    std::fs::write(&path, bytes).unwrap();
    let op = scaled_prediction(path.to_str().unwrap(), "1", "5,6", "y");
    let edges = op["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 4);
    assert_eq!(edges[0]["value"], 168);
    assert_eq!(edges[0]["role"]["fir"], json!([64, 64]));
    assert!(edges[1..].iter().all(|e| e["link"] == "loaded_only"));
    for (file, xy) in [(SCALED_8, "60,54"), (SCALED_10, "0,0")] {
        probe(&["video", "trace", file, "--picture", "1", "--xy", xy], 4);
    }
}

#[test]
fn scaled_layer_uses_the_pre_refresh_slot_even_with_zero_motion() {
    let file = "../../codec/av2/tests/data/avm-mlayer-scaled.obu";
    for (component, value) in [("y", 50), ("cb", 121), ("cr", 124)] {
        let op = scaled_prediction(file, "3", "0,0", component);
        assert_eq!(op["picture"], 2);
        assert_eq!(op["slot"], 1);
        assert_eq!(op["ref_idx"], 0);
        assert_eq!(op["delta"], json!([0, 0]));
        assert_eq!(op["phase_16"], json!([12, 12]));
        assert_eq!(op["scale"]["start_1024"], json!([-224, -224]));
        assert_eq!(op["scale"]["step_1024"], json!([512, 512]));
        assert_eq!(op["interpolated"], value);
        assert_eq!(op["edges"][0]["extended_from"], json!([-4, -4]));
    }
}

// AVM 1.0.0 synthetic 64x64 YUV420p10le. For f=0..4, p=0..2 and
// plane position (j,i), t=f-2, d=8 for Y or 16 for Cb/Cr. Clamp each of
// x=j+11t/d, y=i-17t/d to its plane extent before evaluating the signal.
// round(4*(128+37*sin(.19x+.23y+p)+34*cos(.37x-.21y+p)
//             +23*sin(.60x+.07y+p)+12t*cos(.11x+.27y+p))).
// avmenc --obu --passes=1 --threads=1 --limit=5 --cpu-used=6 --lag-in-frames=10
// --kf-max-dist=99 --test-decode=fatal --i420 --profile=0 --width=64 --height=64
// --input-chroma-subsampling-x=1 --input-chroma-subsampling-y=1 --bit-depth=10
// --input-bit-depth=10 --end-usage=q --qp=132 and --enable-<tool>=0 for
// opfl-refine, refinemv, cwp, interinter-wedge, diff-wtd-comp, imp-msk-bld,
// tip, bawp, global-motion, deblocking, cdef, gdf, ccso and restoration.
// avmdec --rawvideo --skip-film-grain --output-bit-depth=10, SHA-256
// bc4471cf1fac83fc63a19c3736889591cbdfd9236f6c33a519b99409f82afce1.
const AVERAGE: &str = "../../codec/av2/tests/data/avm-average-420-10.obu";

#[test]
fn compound_prediction_combines_unrounded_inputs_on_each_plane() {
    let pictures = report(&["query", "pictures", AVERAGE]);
    let rows = &pictures["data"]["rows"];
    // AVM displays 0 and 4 supply display 2. The last pair lists the
    // first samples read from those independently decoded planes.
    for (component, values, expected, first) in [
        ("y", [8475, 10958], 607, [400, 334]),
        ("cb", [7755, 5208], 405, [531, 545]),
        ("cr", [7935, 8105], 501, [497, 404]),
    ] {
        let r = report(&[
            "video",
            "trace",
            AVERAGE,
            "--picture",
            "2",
            "--xy",
            "32,9",
            "--component",
            component,
            "--require-complete",
        ]);
        let root = &r["data"]["graph"]["nodes"][0];
        assert_eq!(root["value"], expected);
        assert_eq!(root["value"], r["data"]["samples"]["value"]);
        assert_eq!(root["bit_depth"], 10);
        assert_eq!(root["blend"], "equal_average");
        let ops = root["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 2);
        let luma = component == "y";
        let phases = if luma {
            [[2, 0], [14, 4]]
        } else {
            [[9, 0], [7, 2]]
        };
        let positions = if luma {
            [[32, 5], [25, 10]]
        } else {
            [[14, 2], [11, 3]]
        };
        for (i, op) in ops.iter().enumerate() {
            assert_eq!(op["operation"], "av2_compound_translation");
            assert_eq!(op["ref_list"], i);
            assert_eq!(op["ref_idx"], i);
            assert_eq!(op["slot"], i);
            assert_eq!(op["picture"], i);
            assert_eq!(op["producer"], rows[i]["action"]);
            assert_eq!(op["source_unit"], rows[i]["unit_ids"][0]);
            assert_eq!(op["filter"], "regular");
            assert_eq!(op["delta"], json!([[25, -32], [-25, 34]][i]));
            assert_eq!(op["phase_16"], json!(phases[i]));
            assert_eq!(op["interpolated"], values[i]);
            assert_eq!(op["fractional_bits"], 4);
            let edges = op["edges"].as_array().unwrap();
            assert_eq!(edges.len(), [8, 64][i]);
            assert_eq!(edges[0]["at"], json!(positions[i]));
            assert_eq!(edges[0]["value"], first[i]);
        }
        let [a, b] = values.map(|v| (v + 8) >> 4);
        assert_eq!((a + b + 1) >> 1, expected + 1);
    }
}

#[test]
fn compound_planes_keep_individual_phases_slots_and_edge_extension() {
    let trace = |picture, component| {
        report(&[
            "video",
            "trace",
            AVERAGE,
            "--picture",
            picture,
            "--xy",
            "0,0",
            "--component",
            component,
            "--require-complete",
        ])
    };
    // AVM display 1. Both Y reads are integer, the same vectors have
    // horizontal half-sample phases on the chroma planes.
    let luma = trace("3", "y");
    let root = &luma["data"]["graph"]["nodes"][0];
    assert_eq!(root["value"], 713);
    for (i, op) in root["operations"].as_array().unwrap().iter().enumerate() {
        assert_eq!(op["picture"], [0, 2][i]);
        assert_eq!(op["ref_idx"], i);
        assert_eq!(op["slot"], [0, 2][i]);
        assert!(op.get("filter").is_none());
        assert_eq!(op["phase_16"], json!([0, 0]));
        let expected = [706, 720][i];
        assert_eq!(op["interpolated"], expected << 4);
        let edge = &op["edges"][0];
        assert_eq!(edge["value"], expected);
        assert_eq!(edge["role"], "integer_sample");
        assert_eq!(edge["at"], json!([[1, 0], [0, 2]][i]));
        assert_eq!(edge["extended_from"], json!([[1, -2], [-1, 2]][i]));
    }
    let chroma = trace("3", "cb");
    let root = &chroma["data"]["graph"]["nodes"][0];
    assert_eq!(root["value"], 839);
    for op in root["operations"].as_array().unwrap() {
        assert_eq!(op["filter"], "sharp");
        assert_eq!(op["phase_16"], json!([8, 0]));
        assert_eq!(op["component_denominators"], json!([16, 16]));
        assert_eq!(op["edges"].as_array().unwrap().len(), 8);
    }
    // AVM display 3. Two overlapping edge footprints still name two
    // independent source pictures. The read limit applies to each input.
    let both = trace("4", "y");
    let root = &both["data"]["graph"]["nodes"][0];
    assert_eq!(root["value"], 780);
    for (i, op) in root["operations"].as_array().unwrap().iter().enumerate() {
        assert_eq!(op["slot"], i + 1);
        assert_eq!(op["interpolated"], [13418, 11548][i]);
        let edges = op["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 64);
        assert_eq!(edges[0]["extended_from"], json!([[-5, -2], [-2, -5]][i]));
        assert_eq!(edges[0]["at"], json!([0, 0]));
        assert_eq!(edges[0]["value"], [839, 648][i]);
    }
}

#[test]
fn compound_recursion_keeps_the_second_path_when_the_first_stops() {
    let file = "../../codec/av2/tests/data/avm-overlay.ivf";
    let pictures = report(&["query", "pictures", file]);
    let rows = &pictures["data"]["rows"];
    assert_eq!(rows[0]["output"], "hidden");
    // AVM displays 2 and 4. Display 2 is a deferred producer, whose two
    // chains meet at the same hidden key-picture sample (0,32). Display
    // 4 averages different samples from displays 5 and 3.
    for (display, xy, sources, values, expected) in [
        ("2", "32,64", [0, 3], [128, 128], 128),
        ("4", "16,0", [3, 6], [184, 128], 156),
    ] {
        let result = json_status(
            &[
                "video",
                "trace",
                file,
                "--display",
                display,
                "--xy",
                xy,
                "--depth",
                "1",
                "--require-complete",
            ],
            5,
        );
        assert_eq!(result["status"], "partial");
        let nodes = result["data"]["graph"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0]["value"], expected);
        assert_eq!(nodes[0]["trigger"], result["selection"]["action"]);
        let inputs = &nodes[0]["operations"];
        for (i, picture) in sources.into_iter().enumerate() {
            assert_eq!(inputs[i]["picture"], picture);
            assert_eq!(inputs[i]["source_unit"], rows[picture]["unit_ids"][0]);
            assert_eq!(inputs[i]["edges"][0]["value"], values[i]);
        }
        assert_eq!(inputs[0]["edges"][0]["link"], "unverified");
        assert_eq!(inputs[1]["edges"][0]["link"], json!({"node":1}));
        assert_eq!(nodes[1]["address"]["picture"], sources[1]);
        if display == "2" {
            assert_ne!(nodes[0]["trigger"], nodes[0]["producer"]);
            let shared = &nodes[1]["operations"][0];
            assert_eq!(shared["picture"], inputs[0]["picture"]);
            assert_eq!(shared["edges"][0]["at"], inputs[0]["edges"][0]["at"]);
        }
    }
}

#[test]
fn implicit_mask_keeps_the_actual_blend_even_when_an_average_would_match() {
    // AV2 §7.13.3.14. Set only enable_imp_msk_bld (media bit 154).
    // AVM 1.0.0 rawvideo with the same settings as AVERAGE, SHA-256
    // b90f1520516efd78960821a0d062c69c18def83a23177b2940b764c5ef5bc085.
    // AVM display 3 Y(0,0) remains 780 despite using the mask. Y(4,4)
    // in the same leaf changes from 652 to 661.
    let mut data = std::fs::read(AVERAGE).unwrap();
    assert_eq!(data[19] & 0x20, 0);
    data[19] |= 0x20;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("masked.obu");
    std::fs::write(&path, data).unwrap();
    let masked = path.to_str().unwrap();
    let pixel = |file, xy| report(&["video", "pixel", file, "--picture", "4", "--xy", xy]);
    let before = pixel(AVERAGE, "0,0");
    let after = pixel(masked, "0,0");
    for result in [&before, &after] {
        assert_eq!(result["data"]["samples"]["y"], 780);
    }
    assert_eq!(before["data"]["av2_block"], after["data"]["av2_block"]);
    assert_eq!(pixel(AVERAGE, "4,4")["data"]["samples"]["y"], 652);
    assert_eq!(pixel(masked, "4,4")["data"]["samples"]["y"], 661);
    // Picture 3 uses integer Y and fractional Cb/Cr. Picture 4 uses
    // two 64-tap predictors. Positions are visible luma coordinates.
    for (picture, xy, component, first, values, expected, count) in [
        ("3", "1,1", "y", 0, [11312, 11088], 693, 1),
        ("3", "0,2", "y", 2, [11296, 11424], 706, 1),
        ("3", "1,2", "y", 1, [11312, 11424], 711, 1),
        ("3", "2,0", "cb", 0, [13982, 12832], 802, 8),
        ("3", "0,2", "cr", 2, [12239, 12998], 765, 8),
        ("4", "0,0", "y", 1, [13418, 11548], 780, 64),
        ("4", "0,2", "y", 0, [13675, 11583], 724, 64),
        ("4", "2,0", "cr", 2, [7199, 8354], 450, 64),
    ] {
        let result = report(&[
            "video",
            "trace",
            masked,
            "--picture",
            picture,
            "--xy",
            xy,
            "--component",
            component,
            "--require-complete",
        ]);
        let node = &result["data"]["graph"]["nodes"][0];
        assert_eq!(node["value"], expected);
        assert_eq!(node["blend"], "implicit_mask");
        for i in [0, 1] {
            let op = &node["operations"][i];
            let weight = [first, 2 - first][i];
            assert_eq!(op["operation"], "av2_compound_translation");
            assert_eq!(op["ref_list"], i);
            assert_eq!(op["interpolated"], values[i]);
            assert_eq!(op["fractional_bits"], 4);
            assert_eq!(
                op["implicit_mask"],
                json!({"weight":weight,"denominator":2})
            );
            let edges = op["edges"].as_array().unwrap();
            assert_eq!(edges.len(), count);
            assert!(edges.iter().any(|e| e["role"] != "loaded_only"));
            for edge in edges {
                let loaded = weight == 0 || edge["role"] == "loaded_only";
                assert_eq!(
                    edge["link"],
                    if loaded {
                        "loaded_only"
                    } else {
                        "depth_limit_reached"
                    }
                );
            }
            if weight == 0 {
                assert!(edges.iter().any(|e| e.get("extended_from").is_some()));
            }
        }
    }
    let accepted = report(&["video", "trace", masked, "--picture", "2", "--xy", "32,9"]);
    let node = &accepted["data"]["graph"]["nodes"][0];
    assert_eq!(node["blend"], "equal_average");
    assert!(node["operations"][0].get("implicit_mask").is_none());
    assert_eq!(node["value"], 607);
}

#[test]
fn signed_cwp_preserves_unrounded_inputs_and_the_actual_weight_source() {
    // AVM 1.0.0, 48x48 I420. Same flags as AVERAGE except --cpu-used=3,
    // --enable-cwp=1 and --enable-onesided-comp=1. For display f and plane
    // p, use AVERAGE's clamped (x,y) on the 10-bit stream, (j,i) on 8-bit.
    // round(2^(depth-8)*(128+30*sin(.19x+.23y+p)+27*cos(.37x-.21y+p)
    //                      +15*sin(.60x+.07y+p)+11*t[f]*cos(.11x+.27y+p))).
    // 8-bit, t=[-4,0,1], limit=3, lag=0, qp=90. avmdec rawvideo SHA-256
    // e3eb89b79f5a8d2d9c290f42a038b4e06c5a4d8d33b690e5882b6e1b8733707e.
    // 10-bit, t=[-4,-3,-2,1,4], limit=5, lag=10, qp=148. SHA-256
    // 66b739ae7fa3cd19120e11e49dce59ccd7d419dea7f3fccd88b99d8edd17c01b.
    let low = "../../codec/av2/tests/data/avm-cwp-420-8.obu";
    let high = "../../codec/av2/tests/data/avm-cwp-420-10.obu";
    // Prepared Q4 values observed at the two AVM convolution inputs. In
    // particular, rounding each input first would yield 714 instead of 713.
    for (file, xy, source, prepared, output) in [
        (
            low,
            "8,0",
            "explicit",
            [[1408, 1840], [2016, 2080], [2128, 1616]],
            [122, 131, 93],
        ),
        (
            low,
            "24,0",
            "skip_candidate",
            [[2064, 1424], [2960, 2464], [2784, 2096]],
            [79, 146, 120],
        ),
        (
            high,
            "0,8",
            "explicit",
            [[12156, 9176], [13970, 10087], [12611, 5318]],
            [713, 812, 674],
        ),
        (
            high,
            "0,24",
            "skip_candidate",
            [[5472, 9002], [9408, 7058], [6398, 9462]],
            [397, 551, 448],
        ),
    ] {
        let weights = if file == low { [-4, 20] } else { [12, 4] };
        for (p, plane) in ["y", "cb", "cr"].into_iter().enumerate() {
            let r = report(&[
                "video",
                "trace",
                file,
                "--picture",
                "2",
                "--xy",
                xy,
                "--component",
                plane,
                "--require-complete",
            ]);
            let root = &r["data"]["graph"]["nodes"][0];
            assert_eq!(root["value"], output[p]);
            assert_eq!(root["value"], r["data"]["samples"]["value"]);
            assert_eq!(root["bit_depth"], if file == low { 8 } else { 10 });
            assert_eq!(root["blend"], "cwp");
            let ops = root["operations"].as_array().unwrap();
            assert_eq!(ops.len(), 2);
            for (i, op) in ops.iter().enumerate() {
                assert_eq!(op["operation"], "av2_compound_translation");
                assert_eq!(op["ref_list"], i);
                assert_eq!(op["ref_idx"], i);
                assert_eq!(op["slot"], i);
                assert_eq!(op["picture"], i);
                assert!(op.get("implicit_mask").is_none());
                assert_eq!(
                    op["cwp"],
                    json!({"weight":weights[i], "denominator":16, "source":source})
                );
                assert_eq!(op["fractional_bits"], 4);
                assert_eq!(op["interpolated"], prepared[p][i]);
                let edges = op["edges"].as_array().unwrap();
                if file == high {
                    let phases = if p == 0 {
                        [[12, 12], [4, 4]]
                    } else {
                        [[6, 14], [10, 2]]
                    };
                    assert_eq!(op["phase_16"], json!(phases[i]));
                    assert_eq!(
                        op["filter"],
                        if source == "explicit" {
                            "regular"
                        } else {
                            "sharp"
                        }
                    );
                    assert_eq!(edges.len(), 64);
                    if i == 1 {
                        assert!(edges.iter().any(|e| e.get("extended_from").is_some()));
                    }
                } else {
                    assert_eq!(edges.len(), 1);
                    assert_eq!(edges[0]["role"], "integer_sample");
                }
                // Negative weights still depend on their input.
                assert!(edges.iter().any(|e| e["link"] == "depth_limit_reached"));
            }
        }
    }
    // The same skip candidate also supplies a weight on a leaf with coded
    // residuals. Its CWP prediction (573) cannot explain the final sample.
    let pixel = report(&["video", "pixel", high, "--picture", "2", "--xy", "16,0"]);
    assert_eq!(pixel["data"]["samples"]["y"], 614);
    probe(
        &["video", "trace", high, "--picture", "2", "--xy", "16,0"],
        4,
    );
}

// AVM 1.0.0. Use the signed CWP signal above at (j,i) on both streams,
// including the respective t, limit, lag, depth and chroma settings.
// Enable CWP and one-sided compound. Also disable warped-motion, warp-extend,
// warp-delta, warp-causal and six-param-warp-delta. --resize-denominator=8.
// 8-bit 48x48: cpu-used=3, qp=90, resize-mode=1, resize-kf-denominator=10.
// avmdec rawvideo SHA-256 3b44902b594ad61d59d1d14f76696127c96cb2ca541eafc4458369405d065561.
// 10-bit 60x60: cpu-used=5, qp=130, resize-mode=2, resize-kf-denominator=8.
// avmdec rawvideo SHA-256 da09262fd3d49907a2db0323939b7b4bb1209c4c04a91172fb92c6d81e2963be.
const MIXED_CWP: &str = "../../codec/av2/tests/data/avm-scaled-cwp-420-8.obu";
const SCALED_PAIR: &str = "../../codec/av2/tests/data/avm-scaled-compound-420-10.obu";

fn scaled_pair(file: &str, picture: &str, xy: &str, component: &str) -> Value {
    let r = report(&[
        "video",
        "trace",
        file,
        "--picture",
        picture,
        "--xy",
        xy,
        "--component",
        component,
        "--require-complete",
    ]);
    let root = &r["data"]["graph"]["nodes"][0];
    assert_eq!(root["value"], r["data"]["samples"]["value"]);
    let ops = root["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 2);
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(op["operation"], "av2_compound_translation");
        assert_eq!(op["ref_list"], i);
        assert_eq!(op["ref_idx"], i);
        assert_eq!(op["fractional_bits"], 4);
        assert!(op.get("implicit_mask").is_none());
    }
    root.clone()
}

#[test]
fn split_scaled_predictions_keep_the_coded_grid_and_reference_order() {
    // AVM 1.0.0 --rawvideo --skip-film-grain --output-bit-depth=10.
    // Two 192x192 I422 frames resized to 128x128 at the key. The single
    // 256x256 leaf extends beyond the visible picture in both directions.
    // eb4608a17547ca4c58e3fb87a622b530c90af5b6008731353d37abe3df43bac1
    let file = "../../codec/av2/tests/data/avm-scaled-large-422.obu";
    for (xy, component, phase, value) in [
        ("66,0", "y", [14, 13], 489),
        ("0,66", "y", [13, 14], 482),
        ("132,66", "cb", [14, 14], 436),
        ("191,191", "cr", [3, 4], 518),
    ] {
        let op = scaled_prediction(file, "1", xy, component);
        assert_eq!(op["interpolated"], value);
        assert_eq!(op["phase_16"], json!(phase));
        let grid = &op["scale"];
        assert_eq!(grid["block_origin"], json!([0, 0]));
        let width = if component == "y" { 256 } else { 128 };
        assert_eq!(grid["block_size"], json!([width, 256]));
        assert_eq!(grid["start_1024"], json!([-139, -139]));
        assert_eq!(grid["step_1024"], json!([683, 683]));
        assert_eq!(op["edges"].as_array().unwrap().len(), 64);
    }

    // Five I420 frames. Picture 2 blends the earlier hidden, native-size
    // picture 1 with the 128x85 key in slot 0. The last five Y rows need
    // samples that are outside the key's visible support.
    // 4eb1ea6a2759a1a436c42d348109d595a8765ad939f2238703141c49bb2a0b0f
    let file = "../../codec/av2/tests/data/avm-scaled-large-pair.obu";
    for (xy, plane, origin, size, value) in [
        ("75,0", "y", [0, 0], [128, 128], 478),
        ("130,66", "y", [128, 0], [64, 128], 586),
        ("132,64", "cb", [64, 0], [32, 64], 567),
        ("132,64", "cr", [64, 0], [32, 64], 511),
    ] {
        let node = scaled_pair(file, "2", xy, plane);
        assert_eq!(node["value"], value);
        assert_eq!(node["blend"], "equal_average");
        let ops = &node["operations"];
        assert_eq!(ops[0]["picture"], 1);
        assert!(ops[0].get("scale").is_none());
        assert_eq!(ops[1]["picture"], 0);
        assert_eq!(ops[1]["scale"]["block_origin"], json!(origin));
        assert_eq!(ops[1]["scale"]["block_size"], json!(size));
    }
}

#[test]
fn split_compound_reports_the_executed_blend_per_kernel() {
    // AVM 1.0.0 I444, five 128x128 8-bit frames. Both references
    // contribute equally across the transition into a border kernel.
    // b616ce6cbad10566972e2a4e82efdf79a4e29f78636e143f63622df8c8ed7269
    let file = "../../codec/av2/tests/data/avm-large-mask-444.obu";
    for (xy, blend, value) in [
        ("63,63", "equal_average", 130),
        ("64,63", "implicit_mask", 127),
    ] {
        let r = report(&[
            "video",
            "trace",
            file,
            "--picture",
            "2",
            "--xy",
            xy,
            "--component",
            "cr",
            "--require-complete",
        ]);
        let node = &r["data"]["graph"]["nodes"][0];
        assert_eq!(node["blend"], blend);
        assert_eq!(node["value"], value);
        for op in node["operations"].as_array().unwrap() {
            assert_eq!(op["phase_16"], json!([0, 4]));
            assert_eq!(op.get("implicit_mask").is_some(), blend == "implicit_mask");
        }
    }
}

#[test]
fn scaled_cwp_keeps_each_source_grid_for_explicit_and_inherited_weights() {
    // AVM's two unrounded convolution inputs before joint CWP rounding.
    for (file, xy, source, inputs, outputs) in [
        (
            MIXED_CWP,
            "0,0",
            "explicit",
            [[2528, 1783], [2896, 2540], [2480, 2834]],
            [170, 187, 149],
        ),
        (
            MIXED_CWP,
            "16,16",
            "skip_candidate",
            [[1632, 958], [1328, 1762], [1440, 1192]],
            [113, 76, 94],
        ),
        (
            SCALED_PAIR,
            "0,0",
            "explicit",
            [[7202, 13505], [10354, 13210], [11302, 8437]],
            [549, 692, 662],
        ),
        (
            SCALED_PAIR,
            "32,0",
            "skip_candidate",
            [[8577, 9931], [8363, 3233], [7721, 6722]],
            [557, 443, 467],
        ),
    ] {
        let mixed = file == MIXED_CWP;
        let weights = if mixed { [20, -4] } else { [12, 4] };
        for (p, plane) in ["y", "cb", "cr"].into_iter().enumerate() {
            let root = scaled_pair(file, "2", xy, plane);
            assert_eq!(root["value"], outputs[p]);
            assert_eq!(root["blend"], "cwp");
            for (i, op) in root["operations"].as_array().unwrap().iter().enumerate() {
                let slot = if mixed { 1 - i } else { i };
                assert_eq!(op["picture"], slot);
                assert_eq!(op["slot"], slot);
                assert_eq!(op["interpolated"], inputs[p][i]);
                assert_eq!(
                    op["cwp"],
                    json!({"weight":weights[i],"denominator":16,"source":source})
                );
                let edges = op["edges"].as_array().unwrap();
                let sub = if p == 0 { 1 } else { 2 };
                if mixed && i == 0 {
                    assert!(op.get("scale").is_none() && op.get("filter").is_none());
                    assert_eq!(edges.len(), 1);
                    assert_eq!(edges[0]["role"], "integer_sample");
                    assert_eq!(op["reference_extent"], json!([48 / sub, 48 / sub]));
                    continue;
                }
                let (size, extent, step) = if mixed {
                    (38, 40, 811)
                } else {
                    [(40, 40, 931), (32, 32, 745)][i]
                };
                assert_eq!(edges.len(), 64);
                assert_eq!(op["reference_extent"], json!([extent / sub, extent / sub]));
                assert_eq!(op["scale"]["reference_size"], json!([size, size]));
                assert_eq!(op["scale"]["step_1024"], json!([step, step]));
                if source == "explicit" {
                    assert_eq!(edges[0]["extended_from"], json!([-4, -4]));
                    assert_eq!(edges[0]["at"], json!([0, 0]));
                } else if !mixed {
                    let x = if p == 0 {
                        [29775, 23724]
                    } else {
                        [14880, 11808]
                    };
                    assert_eq!(op["scale"]["block_origin"], json!([32 / sub, 0]));
                    let y = [-15, -108];
                    assert_eq!(op["scale"]["start_1024"], json!([x[i], y[i]]));
                }
            }
        }
    }
}

#[test]
fn scaled_average_retains_the_full_zero_phase_read_window() {
    // Fixed filter at media bits [4663,4665) of coded picture 3.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixed.obu");
    for (index, (filter, first, output)) in [
        ("regular", 4076, 299),
        ("smooth", 4557, 314),
        ("sharp", 4082, 300),
        ("bilinear", 4180, 303),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bytes = std::fs::read(SCALED_PAIR).unwrap();
        assert_eq!(bytes[582] & 3, 0);
        assert_eq!(bytes[583] & 0x80, 0);
        bytes[582] |= (index as u8) >> 1;
        bytes[583] |= (index as u8) << 7;
        std::fs::write(&path, bytes).unwrap();
        let root = scaled_pair(path.to_str().unwrap(), "3", "10,10", "y");
        assert_eq!(root["blend"], "equal_average");
        assert_eq!(root["value"], output);
        for (i, op) in root["operations"].as_array().unwrap().iter().enumerate() {
            assert!(op.get("cwp").is_none());
            assert_eq!(op["picture"], [0, 2][i]);
            assert_eq!(op["slot"], [0, 2][i]);
            assert_eq!(op["scale"]["current_size"], json!([37, 37]));
            assert_eq!(
                op["scale"]["reference_size"],
                json!([[40, 40], [44, 44]][i])
            );
            assert_eq!(op["filter"], filter);
            assert_eq!(op["interpolated"], [first, 5504][i]);
            assert_eq!(op["phase_16"], json!([[14, 14], [0, 0]][i]));
            let edges = op["edges"].as_array().unwrap();
            let bilinear = filter == "bilinear";
            assert_eq!(edges.len(), if bilinear { 4 } else { [64, 8][i] });
            if i == 1 {
                let active = &edges[if bilinear { 0 } else { 3 }];
                assert_eq!(active["role"]["fir"], json!([64, 64]));
                assert_eq!(active["at"], json!([12, 12]));
                assert_eq!(active["value"], 344);
                assert_eq!(
                    edges.iter().filter(|e| e["link"] == "loaded_only").count(),
                    edges.len() - 1
                );
            }
        }
    }
    // One column farther right would require a zero-weight prefetch
    // outside the visible 44-wide input. No partial pair is allowed.
    assert_eq!(scaled_pair(SCALED_PAIR, "3", "33,0", "y")["value"], 407);
    probe(
        &[
            "video",
            "trace",
            SCALED_PAIR,
            "--picture",
            "3",
            "--xy",
            "34,0",
        ],
        4,
    );
}

fn check_mask_reads(reads: &[Value], weight: u8) {
    assert!(reads.iter().any(|e| e["role"] != "loaded_only"));
    for e in reads {
        let expected = if weight == 0 || e["role"] == "loaded_only" {
            "loaded_only"
        } else {
            "depth_limit_reached"
        };
        assert_eq!(e["link"], expected);
    }
}

#[test]
fn wedge_masks_report_the_selected_sign_and_component_weights() {
    // AVM 1.0.0, five frames A,A,W,B,B. At component coordinate (x,y)
    // with plane p = 0,1,2, multiply by 2^(depth-8) and round to nearest:
    // A = 128+38*sin(.41x+.23y+p)+29*cos(.27x-.11y+p)+17*sin(.46x-.27y+p)
    // B = 128-45*sin(.23x+.29y+p)+36*cos(.34x-.27y+p)+14*sin(.39x+.16y+p)
    // W blends A and B before rounding with AVM's 32x32 mask numbered
    // (seed+79*tile_col+19*tile_row)%136, sign in the upper half. Use
    // luma coordinates for tile and mask, then subsample the mask.
    // Same avmenc options as AVERAGE with cpu-used=2, interinter-wedge,
    // masked-comp and onesided-comp enabled. Also disable warped-motion,
    // warp-extend, warp-delta, warp-causal, six-param-warp-delta and
    // interintra-wedge. Square size/qp/seed, native subsampling and profile:
    // 420 56/160/38 (resize-mode=2), 422 32/118/44, 444 60/119/38.
    // avmdec --rawvideo --skip-film-grain SHA-256 in the same order:
    // cbef4ed79261b51595dc3d34b31a7cc698932ec8a68bca381650af26dc1d32ee
    // 73625ee3ece6e9278e5df9cc40a5729d410346daafb22078725907484fa8e60d
    // 64f172b9ada2c709b6c3851670535201d74f44e91555d5123c6bf42c7b1f5a97
    // AVM 1.0.0, rotating I420 64x64 at QP 154. Two local fits in the
    // lower right 32x32. Raw 8-bit output, film grain disabled, SHA256
    // 8000308b9cfe3e4a5a9fc4860d2d43973d0969ca772e360f2550ea08d3b3f6da.
    let global = "../../codec/av2/tests/data/avm-global-wedge-warp.obu";
    let local = "../../codec/av2/tests/data/avm-local-wedge-warp.obu";
    let scaled = "../../codec/av2/tests/data/avm-wedge-420-10.obu";
    let half = "../../codec/av2/tests/data/avm-wedge-422-10.obu";
    let full = "../../codec/av2/tests/data/avm-wedge-444-8.obu";
    for (file, xy, plane, index, inverted, first, raw, value) in [
        (scaled, "32,21", "y", 47, true, 0, [5420, 11143], 696),
        (scaled, "30,11", "y", 47, true, 64, [9200, 3829], 575),
        (scaled, "20,35", "y", 58, false, 4, [6344, 2662], 181),
        // The raw AVM mask at these positions is [48,56,32,48],
        // [16,32,8,16] and [64,60] before component subsampling.
        (scaled, "30,14", "cb", 47, true, 46, [8669, 6218], 499),
        (scaled, "24,10", "cr", 47, true, 18, [8865, 6912], 466),
        (half, "10,21", "cb", 9, true, 62, [11776, 3312], 719),
        // The visible bottom-right block still uses the full 32x16 table.
        (full, "50,59", "cr", 0, false, 12, [1104, 1888], 109),
        (full, "59,59", "cr", 0, false, 64, [2928, 1968], 183),
        (global, "64,96", "y", 38, true, 0, [2052, 1931], 121),
        (global, "75,96", "y", 38, true, 24, [1913, 1858], 117),
        (global, "79,96", "y", 38, true, 64, [1959, 1996], 122),
        (global, "72,98", "cb", 38, true, 2, [1700, 1951], 121),
        (global, "72,98", "cr", 38, true, 2, [1580, 1835], 114),
        (local, "32,32", "y", 38, true, 0, [2765, 2440], 153),
        // Rounding both predictions to whole samples first gives 155.
        (local, "41,32", "y", 38, true, 4, [2467, 2472], 154),
        (local, "47,32", "y", 38, true, 64, [1808, 2134], 113),
        (local, "44,32", "cb", 38, true, 46, [2075, 2177], 131),
        (local, "44,40", "cr", 38, true, 46, [1435, 1354], 88),
    ] {
        let r = report(&[
            "video",
            "trace",
            file,
            "--picture",
            "2",
            "--xy",
            xy,
            "--component",
            plane,
            "--require-complete",
        ]);
        let root = &r["data"]["graph"]["nodes"][0];
        assert_eq!(root["blend"], "wedge_mask");
        assert_eq!(root["value"], value);
        assert_eq!(root["value"], r["data"]["samples"]["value"]);
        let ops = root["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 2);
        for (i, op) in ops.iter().enumerate() {
            if file == local || file == global {
                assert_eq!(op["operation"], "av2_compound_affine");
                assert_eq!(op["source"], if file == local { "local" } else { "global" });
                assert_eq!(op["fractional_bits"], 4);
                assert_eq!(op["source_unit"], op["record"]);
                assert_eq!(op["coefficient_denominator"], 128);
                assert_eq!(op["kernel"], "affine_8x8");
                let size = if file == local { 64 } else { 128 };
                assert_eq!(op["current_size"], json!([size, size]));
                assert_eq!(op["reference_size"], json!([size, size]));
                let matrix = op["matrix"].as_array().unwrap();
                assert_eq!(matrix.len(), 6);
                assert!(matrix.iter().all(Value::is_i64));
            } else {
                assert_eq!(op["operation"], "av2_compound_translation");
            }
            for field in ["ref_list", "ref_idx", "slot", "picture"] {
                assert_eq!(op[field], i);
            }
            assert_eq!(op["interpolated"], raw[i]);
            assert_eq!(op.get("scale").is_some(), file == scaled);
            assert!(op.get("mask_at").is_none() && op.get("difference_mask").is_none());
            let weight = [first, 64 - first][i];
            assert_eq!(
                op["wedge_mask"],
                json!({"weight":weight,"denominator":64,"index":index,"inverted":inverted}),
            );
            let reads = op["edges"].as_array().unwrap();
            assert_eq!(
                reads.len(),
                if file == scaled || file == local || file == global {
                    64
                } else {
                    1
                }
            );
            check_mask_reads(reads, weight);
        }
    }
    // A real FIR tap is still observed on the zero-weight branch. Even
    // with recursion enabled only the other branch follows dependencies.
    let nested = report(&[
        "video",
        "trace",
        local,
        "--picture",
        "2",
        "--xy",
        "32,32",
        "--component",
        "y",
        "--depth",
        "1",
    ]);
    let ops = &nested["data"]["graph"]["nodes"][0]["operations"];
    let zero = ops[0]["edges"].as_array().unwrap();
    assert_eq!(ops[0]["wedge_mask"]["weight"], 0);
    assert!(zero.iter().any(|e| e["role"].get("fir").is_some()));
    assert!(zero.iter().all(|e| e["link"] == "loaded_only"));
    assert!(
        ops[1]["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["link"] != "loaded_only" && e["link"] != "depth_limit_reached")
    );
    probe(
        &["video", "trace", global, "--picture", "2", "--xy", "0,0"],
        4,
    );
    // Neighboring 8x16 wedge leaf with a residual.
    probe(
        &["video", "trace", scaled, "--picture", "2", "--xy", "8,0"],
        4,
    );
}

#[test]
fn mixed_wedges_preserve_reference_order_on_both_sides_of_the_mask() {
    // AVM 1.0.0. In record 6 replace one 35-bit global motion model with
    // is_global=0, preserving the other model and all 286 tile bytes.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.obu");
    let path = path.to_str().unwrap();
    for (translation, header, x, first, raw, expected) in [
        (
            0,
            [0xb3, 0xf6, 0xdd, 0x9e, 0xe0],
            "73,96",
            4,
            [[2096, 1931], [1840, 1931], [1824, 1951], [1904, 1835]],
            [121, 120, 122, 115],
        ),
        (
            1,
            [0xe1, 0xeb, 0xfa, 0xdd, 0x50],
            "78,96",
            60,
            [[2052, 1696], [1887, 2016], [1700, 2160], [1580, 1952]],
            [106, 118, 134, 121],
        ),
    ] {
        let mut bytes =
            std::fs::read("../../codec/av2/tests/data/avm-global-wedge-warp.obu").unwrap();
        let start = 4629;
        assert_eq!(&bytes[start..start + 2], &[0xae, 2]);
        bytes[start] = 0xaa;
        bytes.splice(start + 9..start + 18, header);
        std::fs::write(path, bytes).unwrap();
        for (k, (xy, plane, w)) in [
            ("64,96", "y", 0),
            (x, "y", first),
            ("72,98", "cb", 2),
            ("72,98", "cr", 2),
        ]
        .into_iter()
        .enumerate()
        {
            let r = report(&[
                "video",
                "trace",
                path,
                "--picture",
                "2",
                "--xy",
                xy,
                "--component",
                plane,
                "--require-complete",
            ]);
            let root = &r["data"]["graph"]["nodes"][0];
            assert_eq!(root["blend"], "wedge_mask");
            assert_eq!(root["value"], expected[k]);
            assert_eq!(root["value"], r["data"]["samples"]["value"]);
            let ops = root["operations"].as_array().unwrap();
            assert_eq!(ops.len(), 2);
            for (i, op) in ops.iter().enumerate() {
                assert_eq!(op["ref_list"], i);
                assert_eq!(op["slot"], i);
                if i == translation {
                    assert_eq!(op["operation"], "av2_compound_translation");
                } else {
                    assert_eq!(op["operation"], "av2_compound_affine");
                    assert_eq!(op["source"], "global");
                }
                assert_eq!(op["interpolated"], raw[k][i]);
                let weight = [w, 64 - w][i];
                assert_eq!(
                    op["wedge_mask"],
                    json!({"index":38,"weight":weight,"denominator":64,"inverted":true})
                );
                check_mask_reads(op["edges"].as_array().unwrap(), weight);
            }
        }
        probe(
            &["video", "trace", path, "--picture", "2", "--xy", "0,0"],
            4,
        );
    }
}

#[test]
fn difference_masks_use_unrounded_luma_with_independent_reference_grids() {
    // AVM 1.0.0. Use the signed CWP signal above with t=[-4,-1,0,1,4].
    // Same avmenc flags as SCALED_PAIR except --enable-cwp=0,
    // --enable-masked-comp=1 and --enable-diff-wtd-comp=1.
    // 10-bit I420, 56x56, qp=142, at (j,i). avmdec rawvideo SHA-256
    // da2465db3f57df7ddee606faee256779b38603a8a91ca146ae46875e164eb72f.
    // 8-bit I444, 60x60, profile=4, both subsampling axes 0, qp=126,
    // resize-mode=0. Clamp x=j+2(f-2)/8 and y=i-3(f-2)/8 to [0,59].
    // ba27e67c51502efc34dd99ee62ac11d3773da5771c1e06d1745ac7eecd678add.
    let high = "../../codec/av2/tests/data/avm-difference-420-10.obu";
    let low = "../../codec/av2/tests/data/avm-difference-444-8.obu";
    for (file, picture, xy, values, first, output, sources, local, steps, reads) in [
        (
            high,
            "4",
            "0,0",
            [13232, 9699],
            23,
            686,
            [1, 3],
            [1, 2],
            [830, 941],
            [64, 64],
        ),
        // Rounding first changes the mask to 25/39. Even with the actual
        // 26/38 weights the rounded inputs would give 685 instead of 684.
        (
            high,
            "4",
            "3,3",
            [10364, 11352],
            26,
            684,
            [1, 3],
            [1, 2],
            [830, 941],
            [64, 64],
        ),
        (
            high,
            "4",
            "32,18",
            [12860, 6992],
            43,
            683,
            [1, 0],
            [1, 3],
            [830, 0],
            [64, 1],
        ),
        (
            low,
            "3",
            "0,0",
            [1836, 3333],
            43,
            145,
            [0, 1],
            [0, 2],
            [0, 0],
            [8, 8],
        ),
        (
            low,
            "3",
            "38,1",
            [2729, 2228],
            39,
            158,
            [0, 1],
            [0, 2],
            [0, 0],
            [8, 8],
        ),
    ] {
        let r = report(&[
            "video",
            "trace",
            file,
            "--picture",
            picture,
            "--xy",
            xy,
            "--require-complete",
        ]);
        let root = &r["data"]["graph"]["nodes"][0];
        assert_eq!(root["blend"], "difference_mask");
        assert_eq!(root["value"], output);
        assert_eq!(root["value"], r["data"]["samples"]["value"]);
        assert_eq!(root["bit_depth"], if file == high { 10 } else { 8 });
        let ops = root["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 2);
        for (i, op) in ops.iter().enumerate() {
            assert_eq!(op["operation"], "av2_compound_translation");
            assert_eq!(op["ref_list"], i);
            assert_eq!(op["ref_idx"], local[i]);
            assert_eq!(op["slot"], sources[i]);
            assert_eq!(op["picture"], sources[i]);
            assert_eq!(op["interpolated"], values[i]);
            assert_eq!(op["fractional_bits"], 4);
            let weight = [first, 64 - first][i];
            assert_eq!(
                op["difference_mask"],
                json!({"weight":weight,"denominator":64,"inverted":first < 32})
            );
            assert!(op.get("implicit_mask").is_none() && op.get("cwp").is_none());
            assert_eq!(op["edges"].as_array().unwrap().len(), reads[i]);
            if steps[i] == 0 {
                assert!(op.get("scale").is_none());
            } else {
                assert_eq!(op["scale"]["step_1024"], json!([steps[i], steps[i]]));
            }
        }
    }
    for (file, picture) in [(high, "4"), (low, "3")] {
        // The adjacent difference-masked leaf carries coded residuals.
        for component in ["y", "cb", "cr"] {
            probe(
                &[
                    "video",
                    "trace",
                    file,
                    "--picture",
                    picture,
                    "--xy",
                    "8,0",
                    "--component",
                    component,
                ],
                4,
            );
        }
    }
}

// AVM 1.0.0. Same 192x128 signal as avm-scaled-large-pair, with
// masked and difference-weighted prediction enabled. avmdec raw SHA-256
// 81033a61a578a3f973eff1f5fb69ded7e058ef77e7f191f616bf1db072a1e64f.
const SPLIT_DIFFERENCE: &str = "../../codec/av2/tests/data/avm-difference-split-scaled.obu";

#[test]
fn split_difference_keeps_each_reference_across_kernel_boundaries() {
    for (picture, xy, values, first, output, slots) in [
        ("2", "63,63", [9136, 7344], 25, 503, [1, 0]),
        ("2", "64,63", [9216, 7310], 25, 503, [1, 0]),
        ("3", "64,64", [7259, 8032], 26, 482, [0, 2]),
    ] {
        let node = scaled_pair(SPLIT_DIFFERENCE, picture, xy, "y");
        assert_eq!(node["blend"], "difference_mask");
        assert_eq!(node["value"], output);
        for i in [0, 1] {
            let op = &node["operations"][i];
            assert_eq!(op["picture"], slots[i]);
            assert_eq!(op["slot"], slots[i]);
            assert_eq!(op.get("scale").is_some(), slots[i] == 0);
            assert_eq!(op["interpolated"], values[i]);
            let weight = [first, 64 - first][i];
            assert_eq!(
                op["difference_mask"],
                json!({"weight":weight,"denominator":64,"inverted":true})
            );
        }
    }
}

#[test]
fn chroma_difference_masks_keep_the_complete_luma_footprint() {
    // AVM 1.0.0. I420 and I444 are the streams above. For I422 use the
    // same 56x56 signal as I420 sampled at (j,i), with 8 bits,
    // profile=3, sx=1, sy=0, qp=124, resize-mode=1 and denominators
    // 10 (keyframe), 8 (inter). avmdec rawvideo SHA-256:
    // 983323a8a0308830b172a3281a57f1afd010d13f449f837b39100a00ae70e333.
    let high = "../../codec/av2/tests/data/avm-difference-420-10.obu";
    let middle = "../../codec/av2/tests/data/avm-difference-422-8.obu";
    let full = "../../codec/av2/tests/data/avm-difference-444-8.obu";
    // AVM 1.0.0 lossless 191x191 I420 and 128x128 I422. Raw SHA-256
    // b8ac634e160c15c2a04cded83be664e9dc54a59f43733825ea0170a5ff4e5ea4
    // 490962de2d65be0f260dc2ecf2894d9c6b8f64fafa4d420b89544c544e08908e
    let odd = "../../codec/av2/tests/data/avm-difference-lossless-420.obu";
    let half = "../../codec/av2/tests/data/avm-difference-lossless-422.obu";
    // Rounding the positive masks before inversion gives 442, 345, 97
    // and 104 on the subsampled points. Even 4:4:4 uses a luma mask.
    for (file, picture, xy, plane, [x, y], weights, first, raw, output) in [
        (
            high,
            "4",
            "7,7",
            "cb",
            [6, 6],
            &[23, 23, 24, 24][..],
            24,
            [5114, 8175],
            439,
        ),
        (
            high,
            "4",
            "6,0",
            "cr",
            [6, 0],
            &[25, 25, 26, 26],
            26,
            [3813, 6609],
            342,
        ),
        (
            middle,
            "4",
            "19,32",
            "cb",
            [18, 32],
            &[25, 26],
            26,
            [1344, 1680],
            96,
        ),
        (
            middle,
            "4",
            "18,32",
            "cr",
            [18, 32],
            &[25, 26],
            26,
            [1968, 1472],
            105,
        ),
        (full, "3", "0,0", "cb", [0, 0], &[43], 43, [2795, 3223], 183),
        (full, "3", "0,0", "cr", [0, 0], &[43], 43, [2967, 2025], 166),
        (
            odd,
            "2",
            "0,2",
            "cb",
            [0, 2],
            &[39; 4],
            39,
            [1632, 2400],
            121,
        ),
        (
            half,
            "2",
            "64,65",
            "cr",
            [64, 65],
            &[42; 2],
            42,
            [1344, 2688],
            113,
        ),
        (
            SPLIT_DIFFERENCE,
            "2",
            "64,64",
            "cr",
            [64, 64],
            &[25, 24, 24, 24],
            24,
            [8272, 8924],
            542,
        ),
        (
            SPLIT_DIFFERENCE,
            "2",
            "150,60",
            "cb",
            [150, 60],
            &[25, 25, 26, 26],
            26,
            [8464, 8577],
            533,
        ),
        (
            SPLIT_DIFFERENCE,
            "3",
            "128,64",
            "cb",
            [128, 64],
            &[26; 4],
            26,
            [9882, 9312],
            596,
        ),
    ] {
        let r = report(&[
            "video",
            "trace",
            file,
            "--picture",
            picture,
            "--xy",
            xy,
            "--component",
            plane,
            "--require-complete",
        ]);
        let root = &r["data"]["graph"]["nodes"][0];
        assert_eq!(root["blend"], "difference_mask");
        assert_eq!(root["value"], output);
        let ops = root["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 2 + 2 * weights.len());
        for (i, op) in ops.iter().enumerate() {
            let slot = i % 2;
            assert_eq!(op["ref_list"], slot);
            assert!(!op["edges"].as_array().unwrap().is_empty());
            let weight = if i < 2 {
                assert_eq!(op["component"], if plane == "cb" { "Cb" } else { "Cr" });
                assert!(op.get("mask_at").is_none());
                assert_eq!(op["interpolated"], raw[slot]);
                first
            } else {
                let j = i / 2 - 1;
                assert_eq!(op["component"], "Y");
                assert_eq!(op["mask_at"], json!([x + j % 2, y + j / 2]));
                for key in ["picture", "source_unit", "ref_idx", "slot", "delta"] {
                    assert_eq!(op[key], ops[slot][key]);
                }
                weights[j]
            };
            let weight = [weight, 64 - weight][slot];
            assert_eq!(
                op["difference_mask"],
                json!({"weight":weight,"denominator":64,"inverted":first < 32})
            );
        }
    }
    // The rightmost chroma cell in the odd-width picture has no full
    // luma mask. A missing root and an incomplete frontier stay distinct.
    let trace = |file, picture, xy| {
        [
            "video",
            "trace",
            file,
            "--picture",
            picture,
            "--component",
            "cb",
            "--xy",
            xy,
            "--require-complete",
        ]
    };
    probe(&trace(high, "4", "36,16"), 4);
    probe(&trace(odd, "2", "190,0"), 4);
    let mut args = trace(high, "4", "7,7").to_vec();
    args.extend(["--depth", "1"]);
    let partial = json_status(&args, 5);
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["diagnostics"][0]["code"], "incomplete_dependencies");
    let inputs = partial["data"]["graph"]["nodes"][0]["operations"]
        .as_array()
        .unwrap();
    assert_eq!(inputs.len(), 10);
    assert!(
        inputs[2..]
            .iter()
            .flat_map(|op| op["edges"].as_array().unwrap())
            .any(|read| read["link"] == "probe_limit_reached")
    );
}

#[test]
fn fractional_recursion_follows_only_the_four_active_chroma_taps() {
    // AVM 1.0.0 display 6 Cb(48,40)=90. Display 4 supplies four
    // nonzero taps that cross a later block boundary on display 1.
    let trace = |depth, status| {
        json_status(
            &[
                "video",
                "trace",
                "../../codec/av2/tests/data/avm-overlay.ivf",
                "--picture",
                "9",
                "--xy",
                "96,80",
                "--component",
                "cb",
                "--depth",
                depth,
                "--require-complete",
            ],
            status,
        )
    };
    let result = trace("2", 0);
    let nodes = result["data"]["graph"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 9);
    let root = &nodes[0];
    assert_eq!(root["value"], 90);
    let op = &root["operations"][0];
    assert_eq!(op["phase_16"], json!([0, 8]));
    assert_eq!(op["picture"], 7);
    let edges = op["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 8);
    for i in [0, 1, 6, 7] {
        assert_eq!(edges[i]["link"], "loaded_only");
    }
    for (i, (value, weight, next)) in [(68, -6, 2), (89, 38, 4), (88, 38, 4), (89, -6, 4)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(edges[i + 2]["role"]["fir"], json!([64, weight]));
        assert_eq!(edges[i + 2]["value"], value);
        assert_eq!(edges[i + 2]["link"], json!({"node":i+1}));
        assert_eq!(nodes[i + 1]["address"]["at"], json!([32, 23 + i]));
        assert_eq!(nodes[i + 1]["operations"][0]["picture"], 5);
        assert_eq!(nodes[i + 5]["address"]["at"], json!([40, 31 + i]));
        assert_eq!(nodes[i + 5]["operations"][0]["picture"], next);
    }
    let limited = trace("3", 5);
    assert_eq!(
        limited["data"]["graph"]["nodes"][5]["operations"][0]["edges"][0]["link"],
        "unverified"
    );
}

#[test]
fn integer_chroma_keeps_raw_luma_motion_and_uses_both_component_axes() {
    let overlay = "../../codec/av2/tests/data/avm-overlay.ivf";
    let h422 = "../../codec/av2/tests/data/avm-translation-422.obu";
    let h444 = "../../codec/av2/tests/data/avm-translation-444-10.obu";
    // AVM 1.0.0 lossless, two 64x64 pictures, one translated 64x64 leaf.
    // The raw YUV input and avmdec output match byte for byte. The second
    // picture samples the first at (-6,+3) and (-3,-5) in luma coordinates.
    for (file, picture, mv, axes, depth, cases) in [
        (
            h422,
            "1",
            [-48, 24],
            [16, 8],
            8,
            [
                ("0,0", [0, 0], [0, 3], Some([-3, 3]), [82, 134]),
                ("17,11", [8, 11], [5, 14], None, [148, 24]),
                ("63,63", [31, 63], [28, 63], Some([28, 66]), [146, 94]),
            ],
        ),
        (
            h444,
            "1",
            [-24, -40],
            [8, 8],
            10,
            [
                ("0,0", [0, 0], [0, 0], Some([-3, -5]), [293, 490]),
                ("17,11", [17, 11], [14, 6], None, [547, 820]),
                ("63,63", [63, 63], [60, 58], None, [287, 184]),
            ],
        ),
    ] {
        for (xy, coded, at, extended, values) in cases {
            for (component, value) in ["cb", "cr"].into_iter().zip(values) {
                let r = report(&[
                    "video",
                    "trace",
                    file,
                    "--picture",
                    picture,
                    "--xy",
                    xy,
                    "--component",
                    component,
                    "--require-complete",
                ]);
                let node = &r["data"]["graph"]["nodes"][0];
                assert_eq!(node["address"]["at"], json!(coded));
                assert_eq!(node["bit_depth"], depth);
                assert_eq!(node["value"], value);
                assert_eq!(node["value"], r["data"]["samples"]["value"]);
                let op = &node["operations"][0];
                assert_eq!(op["operation"], "av2_integer_translation");
                assert_eq!(op["picture"], 0);
                assert_eq!(op["delta"], json!(mv));
                assert_eq!(op["denominator"], 8);
                assert_eq!(op["component_denominators"], json!(axes));
                assert_eq!(op["edges"][0]["at"], json!(at));
                assert_eq!(op["edges"][0]["extended_from"], json!(extended));
                assert_eq!(op["edges"][0]["value"], value);
            }
        }
    }
    for (component, value) in [("cb", 128), ("cr", 188)] {
        let r = report(&[
            "video",
            "trace",
            overlay,
            "--picture",
            "5",
            "--xy",
            "0,0",
            "--component",
            component,
            "--depth",
            "1",
            "--require-complete",
        ]);
        let nodes = r["data"]["graph"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2);
        for (node, picture, at) in [(&nodes[0], 2, [16, 16]), (&nodes[1], 0, [24, 24])] {
            let op = &node["operations"][0];
            assert_eq!(op["picture"], picture);
            assert_eq!(op["component_denominators"], json!([16, 16]));
            assert_eq!(op["edges"][0]["at"], json!(at));
            assert_eq!(op["edges"][0]["value"], value);
        }
    }
}

#[test]
fn integer_chroma_checks_the_selected_planes_filters_even_for_equal_values() {
    // AVM 1.0.0: both pictures have Cb=227 and Cr=798 at these positions.
    // Only the Cr plane skips deblocking.
    let file = "../../codec/av2/tests/data/avm-422-coupled-stripe-10.obu";
    let args = |component| {
        [
            "video",
            "trace",
            file,
            "--picture",
            "1",
            "--xy",
            "0,0",
            "--component",
            component,
        ]
    };
    probe(&args("cb"), 4);
    let out = report(&args("cr"));
    let op = &out["data"]["graph"]["nodes"][0]["operations"][0];
    assert_eq!(op["component_denominators"], json!([16, 8]));
    assert_eq!(op["delta"], json!([0, 56]));
    assert_eq!(op["edges"][0]["at"], json!([0, 7]));
    assert_eq!(op["edges"][0]["value"], 798);
}

#[test]
fn whole_picture_inactive_bru_reads_the_selected_slot_before_refresh() {
    // AVM 1.0.0 avmdec, ungrained YUV420p. The two copies select list
    // position 2, but different pre-refresh slots and different producers.
    let file = "../../codec/av2/tests/data/avm-bru-inactive.obu";
    let pictures = report(&["query", "pictures", file]);
    let rows = &pictures["data"]["rows"];
    for (id, slot, samples) in [(3, 1, [73, 101, 129]), (4, 2, [50, 78, 106])] {
        let picture = id.to_string();
        let used = report(&[
            "video",
            "refs",
            file,
            "--picture",
            &picture,
            "--mode",
            "used",
            "--direction",
            "inputs",
            "--require-complete",
        ]);
        assert_eq!(used["data"]["rows"].as_array().unwrap().len(), 1);
        assert_eq!(used["data"]["rows"][0]["reference_picture"], slot);
        for (c, value) in ["y", "cb", "cr"].into_iter().zip(samples) {
            let at = if c == "y" {
                json!([127, 95])
            } else {
                json!([63, 47])
            };
            let r = report(&[
                "video",
                "trace",
                file,
                "--picture",
                &picture,
                "--component",
                c,
                "--xy",
                "127,95",
                "--require-complete",
            ]);
            let graph = &r["data"]["graph"];
            assert_eq!(graph["schema"], "yams.native-dependencies.v1");
            assert_eq!(graph["nodes"].as_array().unwrap().len(), 1);
            let n = &graph["nodes"][0];
            assert_eq!(n["address"]["stage"], "reference");
            assert_eq!(n["address"]["picture"], id);
            assert_eq!(n["address"]["at"], at);
            assert_eq!(n["value"], value);
            assert_eq!(n["value"], r["data"]["samples"]["value"]);
            assert_eq!(n["unit"], rows[id]["unit_ids"][0]);
            assert!(n.get("trigger").is_none());
            let op = &n["operations"][0];
            assert_eq!(op["operation"], "av2_inactive_copy");
            assert_eq!(op["ref_idx"], 2);
            assert_eq!(op["slot"], slot);
            assert_eq!(op["picture"], slot);
            assert_eq!(op["source_unit"], rows[slot]["unit_ids"][0]);
            assert_eq!(op["producer"], rows[slot]["action"]);
            assert_eq!(
                op["edges"],
                json!([{"at":at, "value":value,
                "role":"integer_sample", "link":"depth_limit_reached"}])
            );
        }
    }

    let partial = json_status(
        &[
            "video",
            "trace",
            file,
            "--display",
            "3",
            "--xy",
            "0,0",
            "--depth",
            "1",
            "--require-complete",
        ],
        5,
    );
    let root = &partial["data"]["graph"]["nodes"][0];
    assert_eq!(root["address"]["stage"], "display");
    assert_eq!(root["trigger"], partial["selection"]["action"]);
    assert_eq!(root["operations"][0]["edges"][0]["link"], "unverified");
    assert_eq!(partial["status"], "partial");
    for (input, picture) in [
        (file, "1"),
        ("../../codec/av2/tests/data/avm-bru-tiles-10.obu", "3"),
        ("../../codec/av2/tests/data/avm-mlayer-tip.obu", "4"),
    ] {
        probe(
            &["video", "trace", input, "--picture", picture, "--xy", "0,0"],
            4,
        );
    }
}

#[test]
fn inactive_bru_recurses_across_real_producers_and_stops_at_requested_depth() {
    for (file, slot, y) in [
        ("../../codec/av2/tests/data/avm-bru-order-16.obu", 0, 50),
        ("../../codec/av2/tests/data/avm-bru-order-tm.obu", 1, 73),
    ] {
        let r = report(&[
            "video",
            "trace",
            file,
            "--display",
            "6",
            "--xy",
            "8,8",
            "--depth",
            "3",
            "--require-complete",
        ]);
        let nodes = r["data"]["graph"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 4);
        for (i, node) in nodes.iter().enumerate() {
            assert_eq!(node["depth"], i);
            assert_eq!(node["address"]["picture"], 6 - i);
            assert_eq!(node["value"], y);
            let op = &node["operations"][0];
            assert_eq!(op["slot"], slot);
            assert_eq!(op["picture"], 5 - i);
            if i < 3 {
                assert_eq!(op["edges"][0]["link"]["node"], i + 1);
                assert_eq!(op["producer"], nodes[i + 1]["producer"]);
                assert!(nodes[i + 1].get("trigger").is_none());
            } else {
                assert_eq!(op["edges"][0]["link"], "depth_limit_reached");
            }
        }
    }
}

#[test]
fn used_references_keep_picture_identity_and_never_imply_sample_coverage() {
    let file = "../inputs/tests/svt-av2.ivf";
    let used = |selector, id, direction| {
        report(&[
            "video",
            "refs",
            file,
            selector,
            id,
            "--mode",
            "used",
            "--direction",
            direction,
            "--require-complete",
        ])
    };
    let same_record = json!({"record":1, "picture":2, "reference":1, "reference_picture":1});
    let rows = used("--picture", "2", "inputs");
    assert_eq!(
        rows["data"]["rows"],
        json!([
            {"record":1, "picture":2, "reference":0, "reference_picture":0},
            same_record
        ])
    );
    assert_eq!(used("--display", "1", "inputs")["data"], rows["data"]);
    assert_eq!(
        used("--picture", "1", "users")["data"]["rows"],
        json!([same_record])
    );
    assert_eq!(used("--picture", "0", "inputs")["data"]["rows"], json!([]));
}

fn assert_used_inputs(file: &str, picture: &str, expected: &[u64]) {
    let scan = report(&[
        "video",
        "refs",
        file,
        "--mode",
        "used",
        "--picture",
        picture,
        "--require-complete",
    ]);
    assert_eq!(scan["status"], "ok");
    assert_eq!(scan["coverage"]["scan"]["selected"], "Verified");
    let references: Vec<_> = scan["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["reference_picture"].as_u64().unwrap())
        .collect();
    assert_eq!(references, expected);
}

#[test]
fn synthesized_av2_prediction_resolves_both_inputs_and_later_users() {
    let file = "../../codec/av2/tests/data/avm-mlayer-edge.obu";
    assert_used_inputs(file, "4", &[0, 2]);
    let users = report(&[
        "video",
        "refs",
        file,
        "--mode",
        "used",
        "--picture",
        "4",
        "--direction",
        "users",
        "--require-complete",
    ]);
    assert_eq!(users["status"], "ok");
    assert_eq!(users["coverage"]["scan"]["selected"], "Verified");
    let rows = users["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (row, id) in rows.iter().zip([5, 6]) {
        assert_eq!(row["picture"], id);
        assert_eq!(row["reference_picture"], 4);
    }
}

#[test]
fn tile_groups_identify_the_containing_obu_even_on_the_same_picture() {
    let file = "../../codec/av2/tests/data/avm-tile-groups.ivf";
    let pictures = report(&["query", "pictures", file]);
    let first = &pictures["data"]["rows"][0];
    let units = report(&["query", "units", file]);
    assert_eq!(first["unit_ids"].as_array().unwrap().len(), 2);
    for (x, tile) in [("255,0", 0usize), ("256,0", 1)] {
        let blocks = report(&["video", "blocks", file, "--picture", "0", "--xy", x]);
        let row = &blocks["data"]["rows"][0];
        assert_eq!(row["tile"], tile);
        let unit = units["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["unit_id"] == row["unit_id"])
            .unwrap();
        assert_eq!(unit["action"], first["action"]);
        assert_eq!(row["unit_id"], first["unit_ids"][tile]);
    }
}

#[test]
fn block_and_pixel_coordinates_use_the_selected_layer() {
    let file = "../../codec/av2/tests/data/avm-mlayer-scaled.obu";
    let pictures = report(&["query", "pictures", file]);
    let pair = &pictures["data"]["rows"].as_array().unwrap()[..2];
    assert_eq!(pair[0]["spatial"], 0);
    assert_eq!(pair[1]["spatial"], 1);
    // The last visible luma samples come from AVM 1.0.0 --all-layers.
    for (i, side, corner, y) in [(0, 32, "31,31", 189), (1, 64, "63,63", 201)] {
        let id = i.to_string();
        let b = report(&["video", "blocks", file, "--display", &id, "--xy", corner]);
        assert_eq!(b["selection"]["picture"], i);
        let data = &b["data"];
        assert_eq!(data["frame"]["width"], side);
        assert_eq!(data["frame"]["height"], side);
        let block = &data["rows"][0];
        assert_eq!(block["unit_id"], pair[i]["unit_ids"][0]);
        if i == 1 {
            let r = &block["references"][0];
            assert_eq!(r["source_unit_id"], pair[0]["unit_ids"][0]);
            assert_eq!(r["scaled"], true);
            assert_eq!(
                r["translation"],
                json!({"delta":[-8,0],"denominator":8,"space":"pre_scale_luma"})
            );
        }
        let pixel = report(&[
            "video",
            "pixel",
            file,
            "--picture",
            &id,
            "--xy",
            corner,
            "--component",
            "cb",
        ]);
        assert_eq!(&pixel["data"]["av2_block"], block);
        assert_eq!(pixel["data"]["samples"]["y"], y);
        assert_eq!(
            pixel["data"]["samples"]["component_xy"],
            json!([side / 2 - 1, side / 2 - 1])
        );
    }
    probe(
        &["video", "blocks", file, "--display", "0", "--xy", "32,0"],
        2,
    );
    probe(
        &["video", "motion", file, "--display", "0", "--xy", "0,32"],
        2,
    );
    probe(
        &[
            "video",
            "blocks",
            file,
            "--display",
            "1",
            "--component",
            "cb",
        ],
        4,
    );
}

#[test]
fn partial_leaves_keep_their_coded_extent_and_clip_the_visible_rectangles() {
    let file = "../../codec/av2/tests/data/avm-edge-24x24.obu";
    let result = report(&["video", "blocks", file, "--picture", "0", "--xy", "23,23"]);
    let block = &result["data"]["rows"][0];
    let end = |r: &Value, origin: &str, extent: &str| {
        r[origin].as_u64().unwrap() + r[extent].as_u64().unwrap()
    };
    for rect in [&block["rect"], &block["superblock"]] {
        assert_eq!(end(rect, "x", "width"), 24);
        assert_eq!(end(rect, "y", "height"), 24);
    }
    let coded = &block["coded_rect"];
    assert!(end(coded, "x", "width") > 24 || end(coded, "y", "height") > 24);
    probe(
        &["video", "pixel", file, "--picture", "0", "--xy", "24,23"],
        2,
    );
}

#[test]
fn embedded_bridge_displays_sample_their_own_visible_plane_edges() {
    let file = "../../codec/av2/tests/data/avm-mlayer-bridge.obu";
    // AVM 1.0.0 displays M1 slots 6 and 5 in the reverse of decode order.
    for (id, producer, xy, y, chroma) in [
        ("2", 3, "24,25", 200, [12, 12]),
        ("3", 2, "47,48", 201, [23, 24]),
    ] {
        let pixel = report(&[
            "video",
            "pixel",
            file,
            "--display",
            id,
            "--xy",
            xy,
            "--component",
            "cb",
            "--require-complete",
        ]);
        assert_eq!(pixel["selection"]["picture"], producer);
        assert_eq!(pixel["data"]["samples"]["y"], y);
        assert_eq!(pixel["data"]["samples"]["component_xy"], json!(chroma));
    }
}

#[test]
fn a_fourth_colour_channel_keeps_component_access_without_false_rgb_or_png() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fourth.mp4");
    let mut data = std::fs::read("../inputs/tests/av2-alpha-embedded.mp4").unwrap();
    // The direct layer switches from channels 2/3/4 to 2/3/7. The
    // independently decoded opacity layer keeps its own colour mapping.
    assert_eq!(
        &data[661..676],
        b"pixi\0\0\0\x01\x03\x08\x08\x08\x40\x60\x80"
    );
    data[675] = 0xe0;
    std::fs::write(&path, data).unwrap();
    let file = path.to_str().unwrap();
    for (selector, id) in [
        ("--display", "2"),
        ("--picture", "2"),
        ("--record", "2"),
        ("--display", "3"),
    ] {
        let pixel = report(&[
            "video",
            "pixel",
            file,
            selector,
            id,
            "--xy",
            "50,32",
            "--require-complete",
        ]);
        let d = &pixel["data"];
        let mapped = id == "3";
        assert_eq!(d["samples"]["y"], if mapped { 166 } else { 168 });
        assert_eq!(d["frame"]["matrix"].is_string(), mapped);
        assert_eq!(d["frame"]["color"]["mapping"].is_string(), mapped);
        assert_eq!(d["preview"]["rgb"].is_array(), mapped);
        if !mapped {
            assert_eq!(d["preview"].get("rgb"), Some(&serde_json::Value::Null));
            assert_eq!(d["samples"]["cr"], 80);
        }
    }
    let compared = report(&[
        "compare",
        "frames",
        file,
        file,
        "--left-record",
        "2",
        "--right-record",
        "2",
        "--require-complete",
    ]);
    assert!(compared["data"]["matrix"].is_null());
    let rows = compared["data"]["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["plane"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["P0", "P1", "P2", "A"]
    );
    let png = dir.path().join("colour.png");
    probe(
        &[
            "video",
            "frame",
            file,
            "--display",
            "2",
            "--output",
            png.to_str().unwrap(),
        ],
        4,
    );
    assert!(!png.exists());
}

#[test]
fn studio_srgb_and_full_srgb_keep_the_same_verified_av2_samples() {
    // AV2 §§6.10.6, 6.14. Insert a CI OBU after the sequence header.
    // AVM 1.0.0 yields identical 10-bit planes and the embedded raw MD5
    // verifies in either case. Only the range flag changes the preview.
    let obu = include_bytes!("../../../../../codec/av2/tests/data/avm-444-cdef-edge.obu");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("srgb.obu");
    for (tail, matrix, rgb) in [
        (0x82, "IdentityLimited", [102, 28, 155]),
        (0x8a, "Identity", [103, 40, 149]),
    ] {
        let stream = [&obu[..26], &[3, 0x60, 0x60, tail], &obu[26..752]].concat();
        std::fs::write(&path, stream).unwrap();
        let pixel = report(&[
            "video",
            "pixel",
            path.to_str().unwrap(),
            "--display",
            "0",
            "--xy",
            "5,5",
            "--require-complete",
        ]);
        let data = &pixel["data"];
        let frame = &data["frame"];
        assert_eq!(frame["matrix"], matrix);
        assert_eq!(frame["color"]["mapping"], "matrix");
        assert_eq!(frame["picture_hash"]["status"], "verified");
        for (component, value) in [("y", 159), ("cb", 596), ("cr", 415)] {
            assert_eq!(data["samples"][component], value);
        }
        assert_eq!(data["preview"]["rgb"], json!(rgb));
    }
}

#[test]
fn cropped_redisplays_share_the_original_leaf_but_apply_their_own_grain() {
    // codec-av2's odd_crop(8) vector. AVM 1.0.0 gives Y=14 and 24 at
    // (0,0) after applying seeds 0x1234 and 0x5678 on the 125×93 crop.
    let ivf = include_bytes!("../../../../inputs/tests/svt-av2.ivf");
    let bytes = [
        &ivf[44..46],
        &[
            0x17, 4, 0x80, 0x0a, 0, 0x19, 0xbf, 0xdf, 0xb4, 0xd5, 0x44, 0x1e, 0x2e, 0xe6, 0x93,
            0x18, 0xb2, 0xb1, 0x7e, 0xf4, 0xdc, 0xd1, 0x5a, 0x50, 0x0b, 0x5c, 0x20, 0xcb, 0xa0,
            0x14, 0x7f, 0xd0, 1, 2, 1, 0x60, 0xda, 1, 0x10, 0xe6, 0, 0x10, 0x88, 0, 0x1a, 0x24,
            0x68,
        ],
        &ivf[77..286],
        &[1, 8, 6, 0x30, 0xc0, 0x0e, 0xab, 0x3c, 0x40],
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crop.av2");
    std::fs::write(&path, bytes).unwrap();
    let file = path.to_str().unwrap();
    let pixel = |id| {
        report(&[
            "video",
            "pixel",
            file,
            "--display",
            id,
            "--xy",
            "0,0",
            "--require-complete",
        ])
    };
    let key = pixel("0");
    let repeat = pixel("1");
    assert_eq!(key["data"]["samples"]["y"], 14);
    assert_eq!(repeat["data"]["samples"]["y"], 24);
    assert_eq!(
        repeat["data"]["frame"]["geometry"]["crop"],
        json!({"x":2,"y":2,"width":125,"height":93})
    );
    let leaf = &key["data"]["av2_block"];
    assert_eq!(&repeat["data"]["av2_block"], leaf);
    for (axis, extent) in [("x", "width"), ("y", "height")] {
        assert_eq!(leaf["rect"][axis], 0);
        assert_eq!(leaf["coded_rect"][axis], 0);
        assert_eq!(
            leaf["rect"][extent].as_u64().unwrap() + 2,
            leaf["coded_rect"][extent]
        );
    }
    probe(
        &["video", "blocks", file, "--display", "1", "--xy", "125,0"],
        2,
    );
}

#[test]
fn delayed_motion_keeps_ranked_slots_and_the_producing_obu_across_pages() {
    let file = "../inputs/tests/svt-av2.ivf";
    let key = report(&["video", "pixel", file, "--picture", "0", "--xy", "0,0"]);
    let intra = &key["data"]["av2_block"];
    assert_eq!(intra["rect"], json!({"x":0,"y":0,"width":16,"height":16}));
    assert_eq!(intra["prediction"], "Intra");
    assert_eq!(intra["q_index"], 58);
    assert_eq!(intra["references"], json!([null, null]));
    let right = report(&["video", "blocks", file, "--picture", "0", "--xy", "64,0"]);
    assert_eq!(right["data"]["rows"][0]["q_index"], 67);

    let all = report(&["video", "blocks", file, "--picture", "1"]);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    let paged = |offset| {
        report(&[
            "video",
            "motion",
            file,
            "--display",
            "2",
            "--limit",
            "2",
            "--cursor",
            offset,
            "--require-complete",
        ])
    };
    let first = paged("0");
    let second = paged("2");
    assert_eq!(first["data"]["next_cursor"], 2);
    assert!(second["data"]["next_cursor"].is_null());
    assert_eq!(first["data"]["rows"], json!(rows[..2]));
    assert_eq!(second["data"]["rows"], json!(rows[2..]));
    for (point, delta) in [("0,0", [0, 128]), ("64,64", [-256, -256])] {
        let result = report(&["video", "pixel", file, "--display", "2", "--xy", point]);
        let leaf = &result["data"]["av2_block"];
        assert!(rows.contains(leaf));
        assert_eq!(leaf["unit_id"], 4);
        assert_eq!(leaf["avm_base_inter_mode"], 15);
        assert_eq!(
            leaf["references"][0],
            json!({
                "ref_idx":0, "slot":0, "source_unit_id":intra["unit_id"], "scaled":false,
                "translation":{"delta":delta, "denominator":8, "space":"pre_scale_luma"}
            })
        );
        assert!(leaf["references"][1].is_null());
    }
}

#[test]
fn bru_ndjson_preserves_the_pre_refresh_slot_and_a_real_zero_vector() {
    // BRU copies the inactive tile using local reference 2, then refreshes
    // slot 1. The copy points to the picture in that slot before the update.
    let file = "../../codec/av2/tests/data/avm-bru-tiles-10.obu";
    let result = probe(
        &[
            "video",
            "motion",
            file,
            "--picture",
            "3",
            "--xy",
            "192,0",
            "--format",
            "ndjson",
            "--require-complete",
        ],
        0,
    );
    let mut events = result
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    let row = events.next().unwrap();
    assert_eq!(row["event"], "row");
    let leaf = &row["data"];
    assert_eq!(leaf["prediction"], "BRU copy");
    assert_eq!(leaf["tile"], 1);
    assert_eq!(leaf["q_index"], 186);
    assert_eq!(leaf["skip_txfm"], true);
    let r = &leaf["references"][0];
    assert_eq!(r["slot"], 1);
    assert_eq!(r["ref_idx"], 2);
    assert_eq!(r["translation"]["delta"], json!([0, 0]));
    assert_eq!(r["scaled"], false);
    let pictures = report(&["query", "pictures", file]);
    let pictures = pictures["data"]["rows"].as_array().unwrap();
    assert_eq!(r["source_unit_id"], pictures[1]["unit_ids"][0]);
    assert_eq!(leaf["unit_id"], pictures[3]["unit_ids"][0]);
    let inputs = report(&[
        "video",
        "refs",
        file,
        "--mode",
        "used",
        "--picture",
        "3",
        "--require-complete",
    ]);
    assert!(
        inputs["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["reference_picture"] == 1)
    );
    let end = events.next().unwrap();
    assert_eq!(end["event"], "end");
    assert_eq!(end["status"], "ok");
    assert_eq!(end["count"], 1);
    assert_eq!(end["selection"]["picture"], 3);
    assert_eq!(end["metadata"]["frame"]["source_bit_depth"], 10);
    assert!(events.next().is_none());
}

#[test]
fn a_hidden_producer_supplies_blocks_only_through_its_explicit_display() {
    let file = "../../codec/av2/tests/data/avm-alpha-overlay.obu";
    let pictures = report(&["query", "pictures", file]);
    let hidden = &pictures["data"]["rows"][3];
    assert_eq!(hidden["output"], "hidden");
    probe(&["video", "blocks", file, "--picture", "3"], 4);
    let shown = report(&["video", "blocks", file, "--display", "2", "--xy", "0,0"]);
    assert_ne!(shown["selection"]["record"], hidden["record"]);
    assert_eq!(shown["selection"]["picture"], hidden["picture"]);
    assert_eq!(shown["data"]["rows"][0]["unit_id"], hidden["unit_ids"][0]);
    let inputs = |flag, id| {
        report(&[
            "video",
            "refs",
            file,
            flag,
            id,
            "--mode",
            "used",
            "--require-complete",
        ])
    };
    let used = inputs("--picture", "3");
    assert_eq!(inputs("--display", "2")["data"], used["data"]);
    assert_eq!(used["coverage"]["scan"]["anchor"], hidden["record"]);
    assert!(!used["data"]["rows"].as_array().unwrap().is_empty());
}

#[test]
fn only_the_motion_page_containing_the_refined_leaf_is_partial() {
    let file = "../../codec/av2/tests/data/avm-422-refined-mask.obu";
    let page = |cursor, limit, code| {
        json_status(
            &[
                "video",
                "motion",
                file,
                "--picture",
                "3",
                "--cursor",
                cursor,
                "--limit",
                limit,
                "--require-complete",
            ],
            code,
        )
    };
    // Lookahead and skipped leaves must not change the current page.
    assert_eq!(page("0", "2", 0)["data"]["next_cursor"], 2);
    assert_eq!(page("3", "2", 0)["status"], "ok");
    let partial = page("2", "1", 5);
    assert_eq!(
        partial["diagnostics"],
        json!([{"code":"av2_translation_unavailable"}])
    );
    let leaf = &partial["data"]["rows"][0];
    assert_eq!(leaf["prediction"], "Refined");
    assert_eq!(leaf["avm_base_inter_mode"], 27);
    assert!(leaf.get("inter_mode").is_none());
    assert_eq!(
        leaf["references"],
        json!([
            {"ref_idx":0,"slot":1,"source_unit_id":6,"scaled":false,"translation":null},
            {"ref_idx":1,"slot":2,"source_unit_id":9,"scaled":false,"translation":null}
        ])
    );
    let pixel = report(&[
        "video",
        "pixel",
        file,
        "--picture",
        "3",
        "--xy",
        "0,20",
        "--require-complete",
    ]);
    assert_eq!(&pixel["data"]["av2_block"], leaf);
    // Optical-flow refinement removes the single-vector observation but
    // preserves both selected slots. Other leaves also select slot 0.
    let inputs = report(&[
        "video",
        "refs",
        file,
        "--mode",
        "used",
        "--picture",
        "3",
        "--require-complete",
    ]);
    let references: Vec<_> = inputs["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["reference_picture"].as_u64().unwrap())
        .collect();
    assert_eq!(references, [0, 1, 2]);
}

#[test]
fn no_local_vector_is_distinct_from_no_block_map() {
    let file = "../../codec/av2/tests/data/avm-444-tip-offset.obu";
    let tip = json_status(
        &[
            "video",
            "motion",
            file,
            "--picture",
            "2",
            "--xy",
            "0,0",
            "--require-complete",
        ],
        5,
    );
    assert_eq!(tip["data"]["rows"][0]["prediction"], "TIP");
    assert_eq!(tip["data"]["rows"][0]["references"], json!([null, null]));
    // The leaf has no ordinary motion vectors. Its synthesized reference
    // still consumes both source pictures selected by the TIP process.
    assert_used_inputs(file, "2", &[0, 1]);

    // A full TIP output or an entirely inactive update can have usable
    // samples without a coding-block traversal of its own.
    for (file, id, y, inputs) in [
        (
            "../../codec/av2/tests/data/avm-mlayer-tip.obu",
            "4",
            40,
            &[0, 2][..],
        ),
        (
            "../../codec/av2/tests/data/avm-bru-inactive.obu",
            "3",
            73,
            &[1][..],
        ),
    ] {
        assert_used_inputs(file, id, inputs);
        let pixel = report(&[
            "video",
            "pixel",
            file,
            "--picture",
            id,
            "--xy",
            "0,0",
            "--require-complete",
        ]);
        let data = &pixel["data"];
        assert_eq!(data["samples"]["y"], y);
        assert_eq!(
            data["frame"]["block_error"]["reason"],
            "av2.blocks.unsupported"
        );
        assert_eq!(
            data["frame"]["block_error"]["record"],
            pixel["selection"]["record"]
        );
        assert!(data["frame"]["geometry"].is_null());
        assert!(data.get("av2_block").is_none());
        for op in ["motion", "blocks"] {
            probe(&["video", op, file, "--picture", id], 4);
        }
    }
}

#[test]
fn q_index_preserves_the_high_bit_in_text_and_plans() {
    let file = "../../codec/av2/tests/data/avm-q-258.obu";
    let plan = json!({"version":1,"queries":[
        {"id":"q","command":"video.blocks","picture":0,"xy":[0,0]},
        {"id":"p","command":"video.pixel","picture":0,"xy":[0,0]},
        {"id":"m","command":"video.motion","picture":0,"xy":[0,0]}
    ]});
    let body = crate::plan::from_stdin(&["run", file, "--plan", "-"], plan.to_string(), 0);
    let report: Value = serde_json::from_str(&body).unwrap();
    let rows = &report["data"]["rows"];
    let leaf = &rows[0]["result"]["data"]["rows"][0];
    assert_eq!(leaf["q_index"], 258);
    assert_eq!(leaf, &rows[1]["result"]["data"]["av2_block"]);
    assert_eq!(leaf, &rows[2]["result"]["data"]["rows"][0]);
    let text = probe(
        &["video", "blocks", file, "--picture", "0", "--xy", "0,0"],
        0,
    );
    assert!(text.contains("q_index=258"));
}
