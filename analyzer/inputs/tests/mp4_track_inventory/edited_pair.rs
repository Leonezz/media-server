//! A colour and opacity pair with different decode orders and independent edits.
use mp4_formats::{
    boxes::{EditBox, EditListBox, EditListEntry, MovieBox},
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

// Keep the original stco/mdat extents. The three colour samples are
// decoded at 0, 40, 80 ms and displayed at 0, 80, 40 ms respectively.
pub(super) fn edited_pair(edits: [(u64, i64); 2], colour_end: u64) -> Bytes {
    pair_file(|movie| {
        movie.mvhd.duration = edits[0].0.max(edits[1].0);
        movie.tracks[0].mdia.mdhd.duration = colour_end;
        for (track, (segment_duration, media_time)) in movie.tracks.iter_mut().zip(edits) {
            track.tkhd.duration = segment_duration;
            track.edts = Some(edit_list(segment_duration, media_time));
        }
    })
}

// Retain the first two samples on each track. The second colour picture
// waits for a future release while its mask is immediately displayed.
pub(super) fn pair_with_tail(edit: Option<i64>) -> Bytes {
    use mp4_formats::boxes::SampleSizeMode;
    pair_file(|movie| {
        movie.mvhd.duration = if edit.is_some() { 40 } else { 80 };
        for track in &mut movie.tracks {
            track.tkhd.duration = movie.mvhd.duration;
            track.mdia.mdhd.duration = 7200;
            let table = &mut track.mdia.minf.stbl;
            table.ctts = None;
            table.stts.entries[0].sample_count = 2;
            table.stco.offsets.truncate(2);
            let SampleSizeMode::Variable(sizes) = &mut table.stsz.mode else {
                unreachable!()
            };
            sizes.truncate(2);
            track.edts = edit.map(|time| edit_list(40, time));
        }
    })
}

// The final record shows its own 40 ms picture, then releases the
// preceding 80 ms one. Only one of the two has a non-square pixel ratio.
pub(crate) fn pair_with_aspect_mismatch(delayed: bool) -> Bytes {
    use mp4_formats::boxes::{
        PixelAspectRatioBox, SampleGroupDescriptionBox, SampleGroupMapping, SampleToGroupBox,
        SampleToGroupEntry,
    };
    pair_file(|movie| {
        let table = &mut movie.tracks[0].mdia.minf.stbl;
        table.sgpd.push(SampleGroupDescriptionBox {
            full_header: FullBoxHeader::new(1, 0),
            grouping_type: FourCC::PASR,
            default_length: Some(8),
            default_sample_description_index: None,
            entries: vec![
                PixelAspectRatioBox {
                    h_spacing: 4,
                    v_spacing: 3,
                }
                .try_into()
                .unwrap(),
            ],
        });
        table.sbgp.push(SampleGroupMapping::Runs(SampleToGroupBox {
            full_header: FullBoxHeader::new(0, 0),
            grouping_type: FourCC::PASR,
            grouping_type_parameter: None,
            entries: [false, delayed, !delayed]
                .into_iter()
                .map(|mismatch| SampleToGroupEntry {
                    sample_count: 1,
                    group_description_index: u32::from(mismatch),
                })
                .collect(),
        }));
    })
}

fn edit_list(segment_duration: u64, media_time: i64) -> EditBox {
    EditBox {
        elst: Some(EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![EditListEntry {
                segment_duration,
                media_time,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
        }),
    }
}

fn pair_file(change: impl FnOnce(&mut MovieBox)) -> Bytes {
    let input = Bytes::from_static(include_bytes!("../av2-alpha-svt.mp4"));
    let pos = input.windows(4).position(|w| w == b"moov").unwrap();
    let mut movie = MovieBox::decode_exact(input.slice(pos + 4..)).unwrap();
    change(&mut movie);
    let mut data = input[..pos - 4].to_vec();
    data.extend(encode_box(FourCC::MOOV, &movie).unwrap());
    Bytes::from(data)
}
