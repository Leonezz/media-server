use super::{check_record, invalid};
use crate::{CueSheet, Picture, PictureMedia, PictureType};
use wire_codec::{BitHit, BitPos, FieldRole, SyntaxValue, WireDecode, WireInspect};

pub(super) fn picture(kind: u32, media: &[u8], description: &[u8], data: &[u8]) -> Vec<u8> {
    let mut b = kind.to_be_bytes().to_vec();
    for field in [media, description] {
        b.extend((field.len() as u32).to_be_bytes());
        b.extend(field);
    }
    for value in [u32::MAX, 720, 24, 0, data.len() as u32] {
        b.extend(value.to_be_bytes());
    }
    b.extend(data);
    b
}

#[test]
fn pictures_keep_original_bytes_and_never_use_image_dimensions_as_lengths() {
    let raw = picture(3, b"image/png", "封面".as_bytes(), b"\x89PNG\0secret");
    let (v, t) = check_record::<Picture>(&raw);
    assert_eq!(v.picture_type(), PictureType::FrontCover);
    assert_eq!(v.media_type(), &PictureMedia::Embedded("image/png".into()));
    assert_eq!(v.description(), "封面");
    assert_eq!(
        (v.width(), v.height(), v.depth(), v.colors()),
        (u32::MAX, 720, 24, 0)
    );
    assert_eq!(v.data(), &raw[47..]);
    let desc = t.find_by_path("description").unwrap();
    assert_eq!(desc.role(), FieldRole::Stored);
    assert_eq!(desc.span.byte_range(), 21..27);
    assert_eq!(&raw[desc.span.byte_range()], "封面".as_bytes());
    assert_eq!(t.node_at_bit(BitPos::new(26, 7)), BitHit::Node(desc.id));
    let width = t.find_by_path("width").unwrap();
    assert_eq!(width.value, SyntaxValue::UInt(u32::MAX.into()));
    assert_eq!(width.span.byte_range(), 27..31);
    let debug = format!("{v:?}");
    assert!(!debug.contains("secret") && !debug.contains("封面"));
    for kind in (0..=21).chain([u32::MAX]) {
        let r = picture(kind, b"-->", b"", b"../private.png");
        let uri = Picture::decode_exact(&r[..]).unwrap();
        assert_eq!(u32::from(uri.picture_type()), kind);
        assert_eq!(
            matches!(uri.picture_type(), PictureType::Reserved(_)),
            kind > 20
        );
        assert_eq!(uri.media_type(), &PictureMedia::Uri);
        assert_eq!(uri.data().as_ref(), b"../private.png");
        assert!(!format!("{uri:?}").contains("private"));
    }
    let link = picture(u32::MAX, b"-->", b"", b"cover.png");
    let (_, tree) = check_record::<Picture>(&link);
    let data = tree.find_by_path("data").unwrap();
    assert_eq!(data.span.byte_range(), 35..44);
}

#[test]
fn picture_text_and_cumulative_lengths_fail_at_the_original_field() {
    let raw = picture(4, b"-->", b"x", b"./cover");
    for (index, value, path, code) in [
        (8, b'\n', "media_type", "flac.picture_media"),
        (15, 0xff, "description", "flac.picture_description"),
        (37, 0, "data", "flac.picture_uri"),
        (4, 1, "media_type_length", "wire.length_overflow"),
        (11, 1, "description_length", "wire.length_overflow"),
        (32, 1, "data_length", "wire.length_overflow"),
    ] {
        let mut bad = raw.clone();
        bad[index] = value;
        invalid::<Picture>(&bad, path, code);
    }
    let mut over = raw;
    // The image alone fits in 24 bits. Header + MIME + description + image does not.
    over[32..36].copy_from_slice(&(0x0100_0000u32 - 36).to_be_bytes());
    invalid::<Picture>(&over, "data_length", "wire.length_overflow");
    let err = Picture::inspect_slice(&over).parsed.unwrap_err();
    assert!(!format!("{err:?}").contains("cover"));
}

pub(super) fn cue(cd: bool) -> Vec<u8> {
    let mut bytes = vec![0; 396];
    bytes[..13].copy_from_slice(b"0123456789012");
    if cd {
        bytes[128..136].copy_from_slice(&88_200u64.to_be_bytes());
        bytes[136] = 0x80;
    }
    bytes[395] = 3;
    let end = if cd { 170 } else { 255 };
    let step = if cd { 588u64 } else { 123 };
    for (position, number, count) in [(0, 1, 2), (10, 2, 1), (17, end, 0)] {
        bytes.extend((position * step).to_be_bytes());
        bytes.push(number);
        bytes.extend(if number == 1 {
            *b"GBABC1234567"
        } else {
            [0; 12]
        });
        bytes.push(if number == 1 {
            0x40
        } else if number == 2 {
            0x80
        } else {
            0
        });
        bytes.extend([0; 13]);
        bytes.push(count);
        for i in 0..count {
            bytes.extend((u64::from(i) * step).to_be_bytes());
            bytes.push(if count == 1 { 1 } else { i });
            bytes.extend([0; 3]);
        }
    }
    bytes
}

#[test]
fn cuesheets_keep_track_and_index_offsets_in_separate_sample_domains() {
    for cd in [false, true] {
        let raw = cue(cd);
        let (v, t) = check_record::<CueSheet>(&raw);
        assert_eq!(v.catalog(), "0123456789012");
        assert_eq!(v.lead_in(), if cd { 88_200 } else { 0 });
        assert_eq!(v.is_cd(), cd);
        let tracks = v.tracks();
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].isrc(), Some(b"GBABC1234567"));
        assert_eq!(tracks[1].isrc(), None);
        assert!(tracks[0].pre_emphasis() && !tracks[0].non_audio());
        assert!(!tracks[1].pre_emphasis() && tracks[1].non_audio());
        let step = if cd { 588u64 } else { 123 };
        assert_eq!(tracks[0].indices()[1].offset, step);
        assert_eq!(tracks[1].offset(), 10 * step);
        assert_eq!(tracks[1].indices()[0].offset, 0);
        assert_eq!(tracks[2].number().get(), if cd { 170 } else { 255 });
        assert!(tracks[2].is_lead_out());
        let point = t.find_by_path("tracks[0].indices[1].number").unwrap();
        assert_eq!(point.span.byte_range(), 452..453);
        assert_eq!(point.value, SyntaxValue::UInt(1));
        assert_eq!(t.node_at_bit(point.span.start), BitHit::Node(point.id));
        let flag = t.find_by_path("tracks[0].flags.pre_emphasis").unwrap();
        assert_eq!(flag.span.start, BitPos::new(417, 1));
        assert_eq!(t.node_at_bit(flag.span.start), BitHit::Node(flag.id));
        assert!(!format!("{v:?} {tracks:?}").contains("12345"));
    }
}

#[test]
fn cuesheet_invalid_fields_are_local_and_cd_rules_are_conditional() {
    let raw = cue(true);
    for (i, v, path, code) in [
        (0, b'A', "catalog", "flac.cue_catalog"),
        (16, b'1', "catalog", "flac.cue_catalog"),
        (133, 0, "lead_in", "flac.cue_lead_in"),
        (136, 0x81, "flags.reserved_bits", "flac.cue_reserved"),
        (251, 1, "reserved", "flac.cue_reserved"),
        (395, 0, "track_count", "flac.cue_track_count"),
        (395, 101, "track_count", "flac.cue_track_count"),
        (403, 1, "tracks[0].offset", "flac.cue_offset"),
        (404, 100, "tracks[0].number", "flac.cue_track_number"),
        (405, 0, "tracks[0].isrc", "flac.cue_isrc"),
        (
            417,
            0x41,
            "tracks[0].flags.reserved_bits",
            "flac.cue_reserved",
        ),
        (418, 1, "tracks[0].reserved", "flac.cue_reserved"),
        (431, 0, "tracks[0].index_count", "flac.cue_index_count"),
        (431, 101, "tracks[0].index_count", "flac.cue_index_count"),
        (439, 1, "tracks[0].indices[0].offset", "flac.cue_offset"),
        (
            440,
            2,
            "tracks[0].indices[0].number",
            "flac.cue_index_number",
        ),
        (441, 1, "tracks[0].indices[0].reserved", "flac.cue_reserved"),
        (
            452,
            2,
            "tracks[0].indices[1].number",
            "flac.cue_index_number",
        ),
        (464, 1, "tracks[1].number", "flac.cue_track_duplicate"),
        (512, 255, "tracks[2].number", "flac.cue_track_number"),
        (539, 1, "tracks[2].index_count", "flac.cue_index_count"),
    ] {
        let mut bad = raw.clone();
        bad[i] = v;
        invalid::<CueSheet>(&bad, path, code);
    }
    let mut non_cd = cue(false);
    non_cd[512] = 170;
    invalid::<CueSheet>(&non_cd, "tracks[2].number", "flac.cue_track_number");
    let mut absent = raw;
    absent[..128].fill(0);
    assert_eq!(CueSheet::decode_exact(&absent[..]).unwrap().catalog(), "");
}
