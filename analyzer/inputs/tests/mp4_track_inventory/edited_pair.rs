//! A colour and opacity pair with different decode orders and independent edits.
use mp4_formats::{
    boxes::MovieBox,
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

// Keep the original stco/mdat extents. The three colour samples are
// decoded at 0, 40, 80 ms and displayed at 0, 80, 40 ms respectively.
pub(super) fn edited_pair(edits: [(u64, i64); 2], colour_end: u64) -> Bytes {
    use mp4_formats::boxes::{EditBox, EditListBox, EditListEntry};
    let input = Bytes::from_static(include_bytes!("../av2-alpha-svt.mp4"));
    let pos = input.windows(4).position(|w| w == b"moov").unwrap();
    let mut movie = MovieBox::decode_exact(input.slice(pos + 4..)).unwrap();
    movie.mvhd.duration = edits[0].0.max(edits[1].0);
    movie.tracks[0].mdia.mdhd.duration = colour_end;
    for (track, (segment_duration, media_time)) in movie.tracks.iter_mut().zip(edits) {
        track.tkhd.duration = segment_duration;
        track.edts = Some(EditBox {
            elst: Some(EditListBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: vec![EditListEntry {
                    segment_duration,
                    media_time,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                }],
            }),
        });
    }
    let mut data = input[..pos - 4].to_vec();
    data.extend(encode_box(FourCC::MOOV, &movie).unwrap());
    Bytes::from(data)
}
