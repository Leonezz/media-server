//! VVenC 1.14.0, independently checked with FFmpeg trace_headers.
use bytes::Bytes;
use codec_vvc::{
    VvcAccessUnitAssembler, VvcAnnexB,
    access::{VvcSliceContext, VvcSliceHeader, VvcSliceType},
};
use wire_codec::{BitHit, WireDecode, WireInspectWith};

#[test]
fn vvenc_reordered_pictures_preserve_local_rpl_order_and_active_prefixes() {
    let stream =
        VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!("vvenc-b.vvc"))).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for n in stream.units() {
        pictures.extend(assembler.push(n.nal.clone(), ()).unwrap());
    }
    pictures.extend(assembler.finish().unwrap());
    let expected = [
        (7, [0, 0]),
        (3, [1, 1]),
        (1, [2, 2]),
        (0, [2, 3]),
        (2, [2, 2]),
        (5, [2, 2]),
        (4, [2, 2]),
        (6, [2, 2]),
        (11, [1, 1]),
        (9, [2, 2]),
        (8, [2, 2]),
        (10, [2, 2]),
    ];
    assert_eq!(pictures.len(), expected.len());
    for (au, (poc, counts)) in pictures.iter().zip(expected) {
        let ph = au.picture_header();
        assert_eq!(ph.ph_pic_order_cnt_lsb, poc);
        let [sh] = au.slices() else {
            panic!("expected a single slice")
        };
        assert_eq!(
            sh.slice_type(),
            if poc == 7 {
                VvcSliceType::I
            } else {
                VvcSliceType::B
            }
        );
        let lists = sh.reference_lists(ph);
        assert_eq!(lists.len(), if poc == 7 { 0 } else { 2 });
        for (i, selection) in lists.iter().enumerate() {
            let selected = selection.selected(au.config().sequence(), i).unwrap();
            assert_eq!(Some(selected), selection.local.as_ref());
            assert_eq!(selected.entries.len(), counts[i] as usize);
        }
        assert_eq!(sh.active_counts(), counts.map(|n| n.min(2)));
        let (nal, _) = au
            .units()
            .iter()
            .find(|(n, _)| n.header().nal_unit_type.is_vcl())
            .unwrap();
        let report = VvcSliceHeader::inspect_bytes_with(
            nal.payload().clone(),
            VvcSliceContext {
                config: au.config(),
                kind: nal.header().nal_unit_type,
                temporal_id: au.temporal_id(),
                picture_header: None,
            },
        );
        assert_eq!(report.parsed.as_ref().unwrap(), sh);
        if poc != 7 {
            let flag = report
                .tree
                .find_by_path("ebsp.rbsp.slice_controls.ref_pic_lists[0].rpl_sps_flag")
                .unwrap();
            assert_eq!(flag.span.start.to_wire_bits(), 37 - 16);
            assert_eq!(
                report.tree.node_at_bit(flag.span.start),
                BitHit::Node(flag.id)
            );
        }
    }
}
