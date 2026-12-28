use std::io::Write;

use flate2::{Compression, write::GzEncoder};
use moq_formats::{
    loc::decode_track_properties,
    msf::{MAX_CATALOG_BYTES, MSF_COMPRESSION},
    transport::{kvp::RawKeyValuePair, params::TrackPropertySummary},
};

use super::*;

const SNAPSHOT: &[u8] =
    br#"{"version":"draft-02","tracks":[{"name":"source","packaging":"loc","isLive":true}]}"#;
const UPDATE: &[u8] = br#"{"generatedAt":1,"deltaUpdate":[
    {"op":"clone","tracks":[{"parentName":"source","name":"child"}]},
    {"op":"update","tracks":[{"parentName":"child","width":320}]},
    {"op":"remove","tracks":[{"name":"source"}]}
]}"#;

fn named(namespace: &'static [u8], name: &str) -> FullTrackName {
    FullTrackName::new(TrackNamespace(vec![Bytes::from_static(namespace)]), name)
}

fn receive(
    engine: &mut MoqIngestEngine,
    group: u64,
    object: u64,
    properties: &[LocProperty],
    data: &[u8],
) -> MoqAdapterResult<Vec<MoqIngestItem>> {
    engine.on_media_object(
        &FullTrackName::new(engine.catalog_namespace.clone(), "catalog"),
        GroupId(group),
        ObjectId(object),
        properties,
        Bytes::copy_from_slice(data),
    )
}

#[test]
fn catalog_decoder_requires_a_contiguous_prefix_and_recovers_at_a_snapshot() {
    let mut engine = MoqIngestEngine::new();
    assert!(matches!(
        receive(&mut engine, 0, 1, &[], UPDATE),
        Err(MoqAdapterError::CatalogGap { .. })
    ));
    assert!(receive(&mut engine, 0, 0, &[], UPDATE).is_err());
    assert_eq!(engine.last_catalog_location(), None);
    assert_eq!(engine.catalog_gap().unwrap().object, ObjectId(1));
    receive(&mut engine, 2, 0, &[], SNAPSHOT).unwrap();
    assert_eq!(engine.catalog_gap(), None);
    assert!(receive(&mut engine, 2, 1, &[], SNAPSHOT).is_err());
    assert!(matches!(
        receive(&mut engine, 2, 2, &[], UPDATE),
        Err(MoqAdapterError::CatalogGap { .. })
    ));
    assert_eq!(engine.last_catalog_location().unwrap().object, ObjectId(0));
    let missing = Location {
        group: GroupId(2),
        object: ObjectId(2),
    };
    assert_eq!(engine.catalog_gap(), Some(missing));
    receive(&mut engine, 2, 1, &[], UPDATE).unwrap();
    assert_eq!(engine.catalog_gap(), Some(missing));
    assert_eq!(engine.catalog().unwrap().tracks[0].name, "child");
    let chained = br#"{"generatedAt":2,"deltaUpdate":[
       {"op":"update","tracks":[{"parentName":"child","height":240}]}
    ]}"#;
    receive(&mut engine, 2, 2, &[], chained).unwrap();
    assert_eq!(engine.catalog().unwrap().tracks[0].height, Some(240));
    assert_eq!(engine.catalog_gap(), None);
    engine.note_catalog_gap(missing);
    assert_eq!(engine.catalog_gap(), None);
    assert!(receive(&mut engine, 2, 3, &[], UPDATE).is_err());
    assert!(receive(&mut engine, 3, 1, &[], UPDATE).is_err());
    assert_eq!(engine.last_catalog_location().unwrap().object, ObjectId(2));
    receive(&mut engine, 4, 0, &[], SNAPSHOT).unwrap();
    assert!(receive(&mut engine, 2, 3, &[], UPDATE).unwrap().is_empty());
    assert_eq!(engine.catalog().unwrap().tracks[0].name, "source");
    receive(
        &mut engine,
        5,
        0,
        &[],
        br#"{"version":"draft-02","isComplete":true,"tracks":[]}"#,
    )
    .unwrap();
    assert!(receive(&mut engine, 6, 0, &[], SNAPSHOT).is_err());
    assert_eq!(engine.catalog().unwrap().is_complete, Some(true));
}

#[test]
fn msf_770_snapshot_preserves_ended_publish_tracks_and_the_live_decoder_on_rejection() {
    let audio = named(b"home", "audio");
    let mut engine = MoqIngestEngine::new().with_catalog_namespace(audio.namespace.clone());
    let snapshot = |namespace: &str, live: bool| {
        format!(
            r#"{{"version":"draft-02","tracks":[
                {{"name":"audio","packaging":"loc","isLive":true,"codec":"opus",
                  "samplerate":48000,"channelConfig":"2","bitrate":64000}}
            ],"publishTracks":[
                {{"name":"log","namespace":"{namespace}","packaging":"moqlog","role":"log","isLive":{live}}}
            ]}}"#
        )
    };
    receive(&mut engine, 1, 0, &[], snapshot("home", true).as_bytes()).unwrap();
    receive(&mut engine, 2, 0, &[], snapshot("home", false).as_bytes()).unwrap();
    let packet = Bytes::from_static(&[0x84, 0xff, 0xfe]);
    engine
        .on_media_object(
            &audio,
            GroupId(7),
            ObjectId(0),
            &[LocProperty::Timestamp(100_000)],
            packet.clone(),
        )
        .unwrap();
    let config = engine.track_config(&audio).unwrap().clone();
    let position = engine.last_catalog_location();
    let resumed = snapshot("home", true).replace(r#""namespace":"home","#, "");
    assert!(matches!(
        receive(&mut engine, 3, 0, &[], resumed.as_bytes()),
        Err(MoqAdapterError::InvalidCatalogGroup(_))
    ));
    assert_eq!(engine.last_catalog_location(), position);
    assert!(!engine.catalog().unwrap().publish_tracks[0].is_live);
    assert!(Arc::ptr_eq(&config, engine.track_config(&audio).unwrap()));
    let next = engine
        .on_media_object(&audio, GroupId(7), ObjectId(1), &[], packet)
        .unwrap();
    assert_eq!(next[0].frame.get_presentation_timestamp_ns(), 102_500_000);
    // A different namespace can publish the same bare name at the rejected position.
    receive(&mut engine, 3, 0, &[], snapshot("other", true).as_bytes()).unwrap();
    assert!(engine.catalog().unwrap().publish_tracks[0].is_live);
}

#[test]
fn msf_770_equivalent_property_aliases_preserve_the_opus_clock_and_config() {
    let audio = named(b"home", "audio");
    let packet = Bytes::from_static(&[0x84, 0xff, 0xfe]);
    let init = LocProperty::AudioConfig(Bytes::from_static(
        b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0",
    ));
    for kind in ["track-property", "object-property"] {
        let mut engine = MoqIngestEngine::new().with_catalog_namespace(audio.namespace.clone());
        let snapshot = format!(
            r#"{{"version":"draft-02","tracks":[
                {{"name":"audio","packaging":"loc","isLive":true,"codec":"opus",
                  "samplerate":48000,"channelConfig":"2","bitrate":64000,"initRef":"A"}}
            ],"initDataList":[
                {{"id":"A","type":"{kind}","data":"0x0F"}},{{"id":"B","type":"{kind}","data":"0x0f"}}
            ]}}"#
        );
        receive(&mut engine, 1, 0, &[], snapshot.as_bytes()).unwrap();
        let mut props = vec![LocProperty::Timestamp(100_000)];
        if kind == "track-property" {
            engine
                .set_track_properties(&audio, std::slice::from_ref(&init))
                .unwrap();
        } else {
            props.push(init.clone());
        }
        engine
            .on_media_object(&audio, GroupId(7), ObjectId(0), &props, packet.clone())
            .unwrap();
        let config = engine.track_config(&audio).unwrap().clone();
        let alias = br#"{"generatedAt":2,"deltaUpdate":[
            {"op":"update","tracks":[{"parentName":"audio","initRef":"B"}]}
        ]}"#;
        let changes = receive(&mut engine, 1, 1, &[], alias).unwrap();
        assert!(
            !changes
                .iter()
                .any(|item| matches!(item.frame, MediaFrame::AudioConfig { .. }))
        );
        assert!(Arc::ptr_eq(&config, engine.track_config(&audio).unwrap()));
        let next = engine
            .on_media_object(&audio, GroupId(7), ObjectId(1), &[], packet.clone())
            .unwrap();
        assert_eq!(next[0].frame.get_presentation_timestamp_ns(), 102_500_000);
        assert!(next[0].inferred_timestamp);
    }
}

#[test]
fn short_catalog_fill_preserves_the_furthest_missing_location_until_a_new_snapshot() {
    let mut engine = MoqIngestEngine::new();
    let end = Location {
        group: GroupId(1),
        object: ObjectId(4),
    };
    engine.note_catalog_gap(end);
    receive(&mut engine, 1, 0, &[], SNAPSHOT).unwrap();
    engine.note_catalog_gap(Location {
        object: ObjectId(1),
        ..end
    });
    assert!(receive(&mut engine, 1, 3, &[], UPDATE).is_err());
    assert!(receive(&mut engine, 2, 0, &[], UPDATE).is_err());
    assert_eq!(engine.catalog_gap(), Some(end));
    receive(&mut engine, 2, 0, &[], SNAPSHOT).unwrap();
    assert_eq!(engine.catalog_gap(), None);
    engine.note_catalog_gap(end);
    assert_eq!(engine.catalog_gap(), None);
}

fn gzip(input: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(input).unwrap();
    encoder.finish().unwrap()
}

fn gzip_members(input: &[u8]) -> Vec<u8> {
    let (first, second) = input.split_at(input.len() / 2);
    [gzip(first), gzip(second)].concat()
}

fn compression(n: u64) -> LocProperty {
    LocProperty::Unknown(RawKeyValuePair::even(MSF_COMPRESSION, n).unwrap())
}

#[test]
fn catalog_compression_is_exclusive_and_checks_the_entire_gzip_object() {
    let mut engine = MoqIngestEngine::new();
    let compressed = gzip(SNAPSHOT);
    let gzip_prop = [compression(1)];
    let immutable = LocProperty::Unknown(
        RawKeyValuePair::odd(
            TrackPropertySummary::IMMUTABLE_PROPERTIES,
            Bytes::from_static(&[0x78, 1]),
        )
        .unwrap(),
    );
    receive(&mut engine, 1, 0, &[immutable], &compressed).unwrap();
    receive(&mut engine, 1, 1, &[compression(0)], UPDATE).unwrap();
    let members = gzip_members(SNAPSHOT);
    let mut bad_tail = members.clone();
    bad_tail.extend_from_slice(b"trailing");
    let mut incorrect_check = compressed.clone();
    let crc = incorrect_check.len() - 8;
    incorrect_check[crc] ^= 0x01;
    let mut bad_second = members.clone();
    let crc = bad_second.len() - 8;
    bad_second[crc] ^= 0x01;
    for bad in [
        &compressed[..compressed.len() - 1],
        &incorrect_check,
        &members[..members.len() - 1],
        &bad_second,
        &bad_tail,
        &gzip(&vec![b' '; MAX_CATALOG_BYTES + 1]),
    ] {
        assert!(matches!(
            receive(&mut engine, 2, 0, &gzip_prop, bad),
            Err(MoqAdapterError::InvalidCompression)
        ));
    }
    assert!(receive(&mut engine, 2, 0, &[compression(2)], SNAPSHOT).is_err());
    assert!(
        receive(
            &mut engine,
            2,
            0,
            &[compression(0), compression(0)],
            SNAPSHOT
        )
        .is_err()
    );
    assert_eq!(engine.last_catalog_location().unwrap().group, GroupId(1));
    let name = FullTrackName::new(TrackNamespace(vec![]), "catalog");
    engine.set_track_properties(&name, &gzip_prop).unwrap();
    assert!(receive(&mut engine, 2, 0, &gzip_prop, &compressed).is_err());
    receive(&mut engine, 2, 0, &[], &members).unwrap();
    assert_eq!(engine.catalog().unwrap().tracks[0].name, "source");
}

const AUDIO_CATALOG: &[u8] = br#"{"version":"draft-02","tracks":[
    {"name":"sound","packaging":"loc","isLive":true,"role":"audio",
     "codec":"mp4a.40.2","bitrate":96000,"samplerate":44100,"channelConfig":"2","initRef":"a"}
    ],"initDataList":[{"id":"a","type":"object-property","data":"0x0F"}]}"#;

#[test]
fn media_compression_is_resolved_before_decoding_and_never_leaks_compressed_audio() {
    let name = FullTrackName::new(TrackNamespace(vec![]), "sound");
    let raw = Bytes::from_static(&[1, 2, 3, 4]);
    let coded = Bytes::from(gzip_members(&raw));
    let init = LocProperty::AudioConfig(Bytes::from_static(&[0x12, 0x10]));
    let pts = LocProperty::Timestamp(123);
    for on_track in [true, false] {
        let mut engine = MoqIngestEngine::new();
        if on_track {
            engine
                .set_track_properties(&name, &[compression(1)])
                .unwrap();
        }
        receive(&mut engine, 0, 0, &[], AUDIO_CATALOG).unwrap();
        let mut props = vec![pts.clone(), init.clone()];
        if !on_track {
            props.push(compression(1));
        }
        let mut invalid = props.clone();
        invalid.push(compression(0));
        assert!(
            engine
                .on_media_object(&name, GroupId(1), ObjectId(0), &invalid, coded.clone())
                .is_err()
        );
        assert!(
            engine
                .on_media_object(&name, GroupId(1), ObjectId(0), &props, raw.clone())
                .is_err()
        );
        assert!(engine.track_config(&name).is_none());
        assert!(
            engine
                .set_track_properties(&name, &[compression(9)])
                .is_err()
        );
        let frames = engine
            .on_media_object(&name, GroupId(1), ObjectId(0), &props, coded.clone())
            .unwrap();
        assert!(
            matches!(frames.as_slice(), [MoqIngestItem { frame: MediaFrame::AudioConfig { .. }, .. },
            MoqIngestItem { frame: MediaFrame::Audio { payload, .. }, .. }] if *payload == raw)
        );
        let invalid = [pts.clone(), compression(8)];
        assert!(
            engine
                .on_media_object(&name, GroupId(1), ObjectId(1), &invalid, raw.clone())
                .is_err()
        );
        if !on_track {
            let next = engine
                .on_media_object(
                    &name,
                    GroupId(1),
                    ObjectId(1),
                    std::slice::from_ref(&pts),
                    raw.clone(),
                )
                .unwrap();
            assert!(
                matches!(&next[0].frame, MediaFrame::Audio { payload, .. } if payload.as_ptr() == raw.as_ptr())
            );
        }
    }
    let payload = Bytes::from(gzip_members(&[0; 4096]));
    assert_eq!(
        msf_payload(payload, Some(MsfCompression::Gzip), &[], 4096)
            .unwrap()
            .len(),
        4096
    );
    let payload = Bytes::from(gzip_members(&[0; 4097]));
    assert!(matches!(
        msf_payload(payload, Some(MsfCompression::Gzip), &[], 4096),
        Err(MoqAdapterError::InvalidCompression)
    ));
}

#[test]
fn namespaced_track_properties_and_object_initialization_use_separate_clocks() {
    let home = named(b"home", "sound");
    let other = named(b"other", "sound");
    let catalog=br#"{"version":"draft-02","tracks":[
      {"name":"sound","isLive":true,"packaging":"loc","role":"audio","codec":"mp4a.40.2","bitrate":128000,"samplerate":44100,"channelConfig":"2","initRef":"track","timescale":90000},
      {"name":"sound","namespace":"other","isLive":true,"packaging":"loc","role":"audio","codec":"mp4a.40.2","bitrate":128000,"samplerate":44100,"channelConfig":"2","initRef":"object","packagingMetadata":"streamMapping=object"}
    ],"initDataList":[
      {"id":"track","type":"track-property","data":"0x0F"},
      {"id":"object","type":"object-property","data":"0x0F"}
    ]}"#;
    let asc = Bytes::from_static(&[0x12, 0x10]);
    let track_properties = decode_track_properties(&[
        RawKeyValuePair::even(LocProperty::ID_TIMESCALE, 44100).unwrap(),
        RawKeyValuePair::odd(LocProperty::ID_AUDIO_CONFIG, asc.clone()).unwrap(),
    ])
    .unwrap();
    for before in [true, false] {
        let mut engine = MoqIngestEngine::new().with_catalog_namespace(home.namespace.clone());
        if before {
            engine
                .set_track_properties(&home, &track_properties)
                .unwrap();
        }
        receive(&mut engine, 0, 0, &[], catalog).unwrap();
        assert_eq!(engine.declared_media_track_names().len(), 2);
        assert_eq!(engine.track_config(&home).is_some(), before);
        let config = engine
            .set_track_properties(&home, &track_properties)
            .unwrap();
        assert_eq!(config.len(), usize::from(!before));
        assert!(engine.track_config(&other).is_none());
        // A mutable configuration belongs on objects. A configured track's
        // immutable AAC decoder record cannot silently switch to 48 kHz.
        assert!(
            engine
                .set_track_properties(&other, &track_properties)
                .is_err()
        );
        assert!(
            engine
                .set_track_properties(
                    &home,
                    &[LocProperty::AudioConfig(Bytes::from_static(&[0x11, 0x90])),]
                )
                .is_err()
        );
        assert!(engine.track_config(&home).is_some());
        assert!(engine.track_config(&other).is_none());
        assert!(
            engine
                .set_track_properties(&home, &[LocProperty::Timestamp(4)])
                .is_err()
        );
        let sample = Bytes::from_static(&[1, 2]);
        let from_track = engine
            .on_media_object(
                &home,
                GroupId(3),
                ObjectId(0),
                &[LocProperty::Timestamp(44100)],
                sample.clone(),
            )
            .unwrap();
        assert_eq!(
            from_track[0].frame.get_presentation_timestamp_ns(),
            1_000_000_000
        );
        let from_object = engine
            .on_media_object(
                &home,
                GroupId(3),
                ObjectId(1),
                &[
                    LocProperty::Timescale(NonZeroU64::new(48_000).unwrap()),
                    LocProperty::Timestamp(24000),
                ],
                sample.clone(),
            )
            .unwrap();
        assert_eq!(
            from_object[0].frame.get_presentation_timestamp_ns(),
            500_000_000
        );
        assert!(
            engine
                .on_media_object(
                    &other,
                    GroupId(4),
                    ObjectId(0),
                    &[LocProperty::Timestamp(123)],
                    sample.clone()
                )
                .is_err()
        );
        let object_properties = [
            LocProperty::Timestamp(123),
            LocProperty::AudioConfig(asc.clone()),
        ];
        let first = engine
            .on_media_object(
                &other,
                GroupId(4),
                ObjectId(0),
                &object_properties,
                sample.clone(),
            )
            .unwrap();
        assert_eq!(first.len(), 2);
        assert!(matches!(first[0].frame, MediaFrame::AudioConfig { .. }));
        assert_eq!(first[1].frame.get_presentation_timestamp_ns(), 123_000);
        assert_eq!(first[1].track_name.as_ref(), Some(&other));
        let repeat = engine
            .on_media_object(&other, GroupId(5), ObjectId(0), &object_properties, sample)
            .unwrap();
        assert_eq!(repeat.len(), 1);
    }
}

#[test]
fn unselected_codecs_remain_in_the_catalog_without_requiring_a_decoder() {
    let catalog = br#"{"version":"draft-02","tracks":[
        {"name":"sound","packaging":"loc","isLive":true,"role":"audio",
         "codec":"mp4a.40.34","bitrate":96000,"samplerate":48000,"channelConfig":"2"},
        {"name":"video","packaging":"loc","isLive":true,"role":"video",
         "codec":"vp8","bitrate":96000,"framerate":30,"width":320,"height":240}
    ]}"#;
    let video = FullTrackName::new(TrackNamespace(vec![]), "video");
    let audio = FullTrackName::new(TrackNamespace(vec![]), "sound");
    for selection in [
        MediaSelection::Roles {
            video: true,
            audio: false,
        },
        MediaSelection::Track(video.clone()),
    ] {
        let mut engine = MoqIngestEngine::new().with_media_selection(selection);
        receive(&mut engine, 0, 0, &[], catalog).unwrap();
        assert_eq!(engine.catalog().unwrap().tracks.len(), 2);
        assert_eq!(engine.declared_media_track_names(), vec![video.clone()]);
        let delta = br#"{"generatedAt":2,"deltaUpdate":[
            {"op":"update","tracks":[{"parentName":"sound","bitrate":128000}]}
        ]}"#;
        receive(&mut engine, 0, 1, &[], delta).unwrap();
        assert_eq!(engine.catalog().unwrap().tracks[0].bitrate, Some(128000));
        assert!(engine.track_config(&audio).is_none());
        assert!(engine.track_config(&video).is_some());
    }
    let mut engine = MoqIngestEngine::new().with_media_selection(MediaSelection::Track(audio));
    let error = receive(&mut engine, 0, 0, &[], catalog).unwrap_err();
    assert!(
        yams_diagnostics::typed_causes::<MoqAdapterError>(&error)
            .any(|cause| matches!(cause, MoqAdapterError::UnsupportedAudioCodec))
    );
    assert!(engine.catalog().is_none());
}

#[test]
fn deferred_initialization_rejects_invalid_declarations_before_subscribing() {
    let mut engine = MoqIngestEngine::new();
    let unsupported = br#"{"version":"draft-02","tracks":[
        {"name":"sound","packaging":"loc","isLive":true,"role":"audio",
         "codec":"mp4a.40.34","bitrate":96000,"samplerate":48000,"channelConfig":"2","initRef":"a"}
        ],"initDataList":[{"id":"a","type":"object-property","data":"0x0F"}]}"#;
    let error = receive(&mut engine, 7, 0, &[], unsupported).unwrap_err();
    assert!(
        yams_diagnostics::typed_causes::<MoqAdapterError>(&error)
            .any(|cause| matches!(cause, MoqAdapterError::UnsupportedAudioCodec))
    );
    assert!(engine.catalog().is_none());

    let name = FullTrackName::new(engine.catalog_namespace.clone(), "sound");
    engine
        .set_track_properties(
            &name,
            &[LocProperty::AudioConfig(Bytes::from_static(&[0x12, 0x10]))],
        )
        .unwrap();
    let conflicting = br#"{"version":"draft-02","tracks":[
        {"name":"sound","packaging":"loc","isLive":true,"role":"audio",
         "codec":"mp4a.40.2","bitrate":96000,"samplerate":44100,"channelConfig":"2","initRef":"a"}
        ],"initDataList":[{"id":"a","type":"object-property","data":"0x0F"}]}"#;
    assert!(matches!(
        receive(&mut engine, 7, 0, &[], conflicting),
        Err(MoqAdapterError::InvalidTrack {
            issue: "unexpected_track_initialization",
            ..
        })
    ));
    assert!(engine.catalog().is_none());
    assert!(engine.last_catalog_location().is_none());
}

#[test]
fn inspection_exposes_only_committed_media_fields_and_replaces_untrusted_identifiers() {
    let mut engine = MoqIngestEngine::new();
    assert!(engine.catalog_for_inspection().unwrap().is_none());
    let raw = br#"{"version":"draft-02","tracks":[
      {"name":"sound?token=PRIVATE","namespace":"PRIVATE","label":"PRIVATE",
       "isLive":true,"packaging":"loc","packagingMetadata":"vendor=PRIVATE",
       "codec":"opus","bitrate":96000,"samplerate":48000,"channelConfig":"2",
       "authInfo":{"cat":"PRIVATE"},"connectionURI":"moqt://PRIVATE"},
      {"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":600000,
       "initRef":"PRIVATE"}
      ],"initDataList":[{"id":"PRIVATE","type":"object-property","data":"0x0D"}]}"#;
    receive(&mut engine, 0, 0, &[], raw).unwrap();
    let data = engine.catalog_for_inspection().unwrap().unwrap();
    assert!(!std::str::from_utf8(&data).unwrap().contains("PRIVATE"));
    let MsfCatalogDocument::Snapshot(safe) = MsfCatalogDocument::from_json_slice(&data).unwrap()
    else {
        panic!()
    };
    assert_eq!(safe.tracks.len(), 2);
    assert_eq!(safe.tracks[1].name, "video");
    assert!(matches!(
        safe.init_source(&safe.tracks[1]).unwrap(),
        Some(MsfInitSource::ObjectProperty(LocProperty::ID_VIDEO_CONFIG))
    ));
    assert!(engine.catalog().unwrap().tracks[0].auth_info.is_some());
}
