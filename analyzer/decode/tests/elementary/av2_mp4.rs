//! An MP4 sample entry can describe several AV2 pictures and also trigger
//! output of a picture that belongs to an earlier description.
use super::{IVF, open, ready};
use analyzer_core::{AnalysisSession, VideoColor};
use analyzer_decode::playback;
use analyzer_playback::VideoSelection;
use mp4_formats::{
    boxes::{
        Av2CodecConfiguration, Av2SampleEntryKind, ColourInformationBox, ColourType, MovieBox,
        SampleEntry, SampleSizeMode, StscEntry, SyncSampleBox,
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box, encode_raw_box},
};
use std::num::NonZeroU32;
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireDecodeWith};

fn movie(samples: [&[u8]; 3], switch: bool) -> AnalysisSession {
    // Keep the original brands and 40 ms clock. Give each sample a chunk.
    let input = analyzer_inputs::demo::build_edited_av2_mp4(&[], false);
    let start = input.windows(4).position(|b| b == b"moov").unwrap();
    let mut movie = MovieBox::decode_exact(input.slice(start + 4..)).unwrap();
    let table = &mut movie.tracks[0].mdia.minf.stbl;
    let set_color = |mut entry: SampleEntry, code, full_range_flag| {
        let SampleEntry::Av2 {
            visual_ext, config, ..
        } = &mut entry
        else {
            unreachable!()
        };
        *config = Av2CodecConfiguration::decode_with_exact(
            Bytes::from_static(&[7, 255]),
            Av2SampleEntryKind::Au02,
        )
        .unwrap();
        visual_ext.colr = Some(ColourInformationBox {
            colour_type: ColourType::Nclx {
                colour_primaries: code,
                transfer_characteristics: code,
                matrix_coefficients: code,
                full_range_flag,
            },
        });
        entry
    };
    let entry = table.stsd.entries.remove(0);
    table.stsd.entries = vec![set_color(entry.clone(), 1, true)];
    table.stsc.entries[0].samples_per_chunk = 1;
    if switch {
        table.stsd.entries.push(set_color(entry, 6, false));
        table.stsc.entries.push(StscEntry {
            first_chunk: NonZeroU32::new(3).unwrap(),
            samples_per_chunk: 1,
            sample_description_index: NonZeroU32::new(2).unwrap(),
        });
        table.stss = Some(SyncSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_numbers: [1, 3].map(|i| NonZeroU32::new(i).unwrap()).to_vec(),
        });
    }
    let mut offset = table.stco.offsets[0];
    let ftyp = input.slice(..offset as usize - 8);
    table.stco.offsets = samples
        .iter()
        .map(|sample| {
            let start = offset;
            offset += sample.len() as u64;
            start
        })
        .collect();
    table.stsz.mode = SampleSizeMode::Variable(samples.iter().map(|s| s.len() as u32).collect());
    let mdat = encode_raw_box(FourCC::MDAT, &samples.concat()).unwrap();
    let moov = encode_box(FourCC::MOOV, &movie).unwrap();
    open("color.mp4", [ftyp.as_ref(), &mdat, &moov].concat())
}

#[test]
fn direct_nclx_does_not_recolour_the_other_extended_layer() {
    const CLOSED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
    let session = movie([&CLOSED[2..89]; 3], false);
    let graph = session.presentation();
    assert_eq!(graph.displays().len(), 6, "{:?}", session.diagnostics);
    let mut cursor = playback().video();
    for i in [1, 0, 3, 2, 1] {
        let event = &graph.displays()[i];
        let record = graph.action(event.trigger).unwrap().record;
        let pic = graph.picture(event.target.unwrap()).unwrap();
        assert_eq!(analyzer_inputs::ingest::video_color(&session, record), None);
        for target in [
            VideoSelection::Display(event.id),
            VideoSelection::Picture(pic.id),
        ] {
            let image = ready(cursor.decode_selection(&session, record, target, || false));
            if i % 2 == 0 {
                assert_eq!(
                    image.color.container(),
                    Some(VideoColor::new(1, 1, 1, true))
                );
            } else {
                let p = image.probe_pixel(0, 0).unwrap();
                assert_eq!((p.luma_y, p.r, p.g, p.b), (191, 204, 204, 204));
                assert_eq!(image.color.container(), None);
            }
        }
    }
}

#[test]
fn a_direct_colour_box_does_not_apply_to_an_embedded_enhancement_layer() {
    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let session = movie([&TIP[2..86], &TIP[88..113], &TIP[115..130]], false);
    let graph = session.presentation();
    assert_eq!(graph.displays().len(), 6, "{:?}", session.diagnostics);
    let mut cursor = playback().video();
    for i in [1, 0, 5, 4, 3, 2] {
        let event = &graph.displays()[i];
        let record = graph.action(event.trigger).unwrap().record;
        assert_eq!(analyzer_inputs::ingest::video_color(&session, record), None);
        let image = ready(cursor.decode_selection(
            &session,
            record,
            VideoSelection::Display(event.id),
            || false,
        ));
        let expected = (i % 2 == 0).then_some(VideoColor::new(1, 1, 1, true));
        assert_eq!(image.color.container(), expected, "display {i}");
    }
}

#[test]
fn a_sparse_sample_with_only_x1_has_no_direct_layer_colour() {
    const STREAM: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-restart.obu");
    let key = &STREAM[2..291];
    let session = movie([key, &STREAM[525..544], key], false);
    let graph = session.presentation();
    assert_eq!(graph.pictures().len(), 5, "{:?}", session.diagnostics);
    let pic = &graph.pictures()[2];
    let record = graph.action(pic.producer).unwrap().record;
    assert_eq!(analyzer_inputs::ingest::video_color(&session, record), None);
    let image = ready(playback().video().decode_selection(
        &session,
        record,
        VideoSelection::Picture(pic.id),
        || false,
    ));
    assert_eq!(image.color.container(), None);
}

#[test]
fn implicit_release_uses_its_own_sample_entry_after_a_switch() {
    let key = &IVF[46..286];
    let session = movie([key, &IVF[300..530], key], true);
    let graph = session.presentation();
    assert_eq!(graph.displays().len(), 3, "{:?}", session.diagnostics);
    assert_eq!(graph.displays()[1].trigger, graph.displays()[2].trigger);
    let mut cursor = playback().video();
    for i in [1, 2, 1, 0, 2] {
        let event = &graph.displays()[i];
        let record = graph.action(event.trigger).unwrap().record;
        let image = ready(cursor.decode_selection(
            &session,
            record,
            VideoSelection::Display(event.id),
            || false,
        ));
        let expected = if i == 2 {
            VideoColor::new(6, 6, 6, false)
        } else {
            VideoColor::new(1, 1, 1, true)
        };
        if i == 1 {
            let p = image.probe_pixel(0, 0).unwrap();
            assert_eq!([p.r, p.g, p.b], [105, 70, 0]);
        }
        assert_eq!(image.color.container(), Some(expected));
    }
}
