use analyzer_inputs::Inputs;

pub fn element(id: &[u8], bytes: &[u8]) -> Vec<u8> {
    assert!(bytes.len() < 16_383);
    let size = (0x4000 | bytes.len() as u16).to_be_bytes();
    [id, &size, bytes].concat()
}

// Reuse the same coded sample and its real hvcC bytes so that the
// only differences are the declaration, PTS and container provenance.
pub fn matroska_hevc() -> analyzer_core::AnalysisSession {
    matroska_hevc_with_tail(&[])
}

pub fn matroska_hevc_with_tail(tail: &[u8]) -> analyzer_core::AnalysisSession {
    let movie = Inputs::from_bytes(
        "color.mp4",
        include_bytes!("contradict.mp4").as_slice().into(),
        None,
    )
    .unwrap();
    let cfg = movie
        .source
        .slice(movie.frames[0].payload_range.clone())
        .unwrap();
    let sample = movie
        .source
        .slice(movie.frames[1].payload_range.clone())
        .unwrap();
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], b"V_MPEGH/ISO/HEVC"));
    entry.extend(element(&[0x63, 0xa2], cfg));
    let mut video = b"\xb0\x81\x40\xba\x81\x40".to_vec();
    video.extend(element(
        &[0x55, 0xb0],
        b"\x55\xb1\x81\x09\x55\xba\x81\x10\x55\xbb\x81\x09\x55\xb9\x81\x01",
    ));
    entry.extend(element(&[0xe0], &video));
    let mut data = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &entry),
    ));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\x05");
    data.extend(element(
        &[0xa3],
        &[b"\x81\0\0\x80".as_slice(), sample, tail].concat(),
    ));
    let mut group = element(&[0xa4], cfg);
    group.extend(element(
        &[0xa1],
        &[b"\x81\0\x28\0".as_slice(), sample].concat(),
    ));
    data.extend(element(&[0xa0], &group));
    Inputs::from_bytes("color.mkv", data.into(), None).unwrap()
}

pub fn prores_samples(tag: &[u8; 4], width: u8) -> analyzer_core::AnalysisSession {
    prores_with_matrix(tag, width, 1)
}

pub fn prores_with_matrix(
    tag: &[u8; 4],
    width: u8,
    first_matrix: u8,
) -> analyzer_core::AnalysisSession {
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], b"V_PRORES"));
    entry.extend(element(&[0x63, 0xa2], tag));
    entry.extend(element(&[0xe0], &[0xb0, 0x81, width, 0xba, 0x81, 160]));
    let mut data = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &entry),
    ));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x80");
    // A 160x160 grey frame with one macroblock per slice. The first two
    // samples differ only in framing. The last adds a lossless alpha run
    // of 0x3fff over each macroblock, independently of the colour depth.
    let opaque = &[0x30, 5, 0, 2, 0, 2, 0x82, 0x30, 0x82, 0x30, 0x82, 0x30][..];
    let alpha = &[
        0x40, 5, 0, 2, 0, 2, 0, 2, 0x82, 0x30, 0x82, 0x30, 0x82, 0x30, 0xa0, 0, 0, 0x7f, 0x80,
    ][..];
    for (i, slice) in [opaque, opaque, alpha].into_iter().enumerate() {
        let mut body = vec![
            0,
            20,
            0,
            1,
            b't',
            b'e',
            b's',
            b't',
            0,
            160,
            0,
            160,
            0xc0,
            0x13,
            1,
            1,
            if i == 0 { first_matrix } else { 1 },
            if i == 2 { 2 } else { 0 },
            0,
            0,
            0x40,
        ];
        let len = 8 + 100 * (2 + slice.len() as u32);
        body.extend(len.to_be_bytes());
        body.extend([0, 100, 0]);
        body.extend([0, slice.len() as u8].repeat(100));
        body.extend(slice.repeat(100));
        let mut block = vec![0x81, 0, i as u8, 0x80];
        if i == 1 {
            block.extend((body.len() as u32 + 8).to_be_bytes());
            block.extend(b"icpf");
        }
        block.extend(body);
        data.extend(element(&[0xa3], &block));
    }
    Inputs::from_bytes("frame.mkv", data.into(), None).unwrap()
}

pub fn ivf_frames(ivf: &'static [u8]) -> Vec<&'static [u8]> {
    let session = Inputs::from_bytes("ref.ivf", ivf.into(), None).unwrap();
    session
        .frames
        .iter()
        .map(|f| &ivf[f.payload_range.clone()])
        .collect()
}

pub fn webm(
    codec: &[u8],
    [w, h]: [u8; 2],
    private: &[u8],
    packets: &[&[u8]],
) -> analyzer_core::AnalysisSession {
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], codec));
    if !private.is_empty() {
        entry.extend(element(&[0x63, 0xa2], private));
    }
    entry.extend(element(&[0xe0], &[0xb0, 0x81, w, 0xba, 0x81, h]));
    let mut data = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(b"\x16\x54\xae\x6b", &element(&[0xae], &entry)));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
    for (i, packet) in packets.iter().enumerate() {
        let [hi, lo] = i16::try_from(i).unwrap().to_be_bytes();
        let flags = if i == 0 || *packet == packets[0] {
            0x80
        } else {
            0
        };
        data.extend(element(
            &[0xa3],
            &[&[0x81, hi, lo, flags][..], *packet].concat(),
        ));
    }
    Inputs::from_bytes("clip.webm", data.into(), None).unwrap()
}
