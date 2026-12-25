use analyzer_playback::{DecodedVideoFrame, VideoPlanes, reconstruction::Component};

// Substitute a one-code difference, preserving both the block map and every
// other sample. A check against a shifted preview would miss this at >8 bits.
pub fn flip_low_bit(frame: &mut DecodedVideoFrame, component: Component) {
    let size = (frame.width(), frame.height());
    let layout = frame.layout();
    let mut data = Component::ALL.map(|c| frame.planes.samples(c).collect::<Vec<_>>());
    data[component as usize][0] ^= 1;
    frame.planes = VideoPlanes::try_from_rows(
        size,
        layout,
        frame.source_bit_depth(),
        |c| data[c as usize].chunks_exact(layout.dimensions(c, size).unwrap().0 as usize),
        || false,
    )
    .unwrap();
}
