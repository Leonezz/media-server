use dash_formats::{
    errors::DashFormatError,
    mpd::Mpd,
    parser::parse_mpd,
    types::{
        AdaptationSet, ContentType, IsoDuration, Latency, MpdType, Period, Representation,
        SegmentTemplate, SegmentTimelineEntry, ServiceDescription, UtcTiming,
        expand_segment_template,
    },
};
use wire_codec::{ByteWriter, NodeStatus, TextInspect, WireDecode, WireEncode};

#[test]
fn static_vod_mpd_roundtrip() {
    let mpd = Mpd {
        mpd_type: MpdType::Static,
        profiles: "urn:mpeg:dash:profile:isoff-on-demand:2011".to_owned(),
        min_buffer_time: IsoDuration::from_secs_f64(2.0),
        media_presentation_duration: Some(IsoDuration::from_secs_f64(12.5)),
        availability_start_time: None,
        publish_time: None,
        minimum_update_period: None,
        time_shift_buffer_depth: None,
        suggested_presentation_delay: None,
        base_url: Some("https://cdn.example.com/vod/".to_owned()),
        service_descriptions: Vec::new(),
        utc_timings: Vec::new(),
        periods: vec![Period {
            id: Some("p0".to_owned()),
            start: Some(IsoDuration::from_secs_f64(0.0)),
            duration: Some(IsoDuration::from_secs_f64(12.5)),
            base_url: None,
            adaptation_sets: vec![AdaptationSet {
                id: Some(0),
                content_type: Some(ContentType::Video),
                mime_type: Some("video/mp4".to_owned()),
                codecs: Some("avc1.64001f".to_owned()),
                segment_alignment: Some(true),
                start_with_sap: Some(1),
                lang: Some("und".to_owned()),
                base_url: None,
                segment_template: Some(SegmentTemplate {
                    timescale: 1000,
                    duration: Some(4000),
                    start_number: 1,
                    initialization: Some("$RepresentationID$/init.mp4".to_owned()),
                    media: Some("$RepresentationID$/seg_$Number%05d$.m4s".to_owned()),
                    presentation_time_offset: None,
                    availability_time_offset: None,
                    availability_time_complete: None,
                    timeline: Vec::new(),
                }),
                representations: vec![
                    Representation {
                        id: "720p".to_owned(),
                        bandwidth: 2_500_000,
                        codecs: Some("avc1.64001f".to_owned()),
                        mime_type: Some("video/mp4".to_owned()),
                        width: Some(1280),
                        height: Some(720),
                        frame_rate: Some("30/1".to_owned()),
                        audio_sampling_rate: None,
                        base_url: None,
                        segment_template: None,
                    },
                    Representation {
                        id: "audio".to_owned(),
                        bandwidth: 128_000,
                        codecs: Some("mp4a.40.2".to_owned()),
                        mime_type: Some("audio/mp4".to_owned()),
                        width: None,
                        height: None,
                        frame_rate: None,
                        audio_sampling_rate: Some(48_000),
                        base_url: None,
                        segment_template: None,
                    },
                ],
            }],
        }],
    };

    let xml = mpd.to_xml();
    let parsed = parse_mpd(&xml).unwrap();
    assert_eq!(parsed, mpd);
}

#[test]
fn dynamic_ll_dash_cmaf_mpd_roundtrip_and_simulcast_representations() {
    let mpd = Mpd {
        mpd_type: MpdType::Dynamic,
        profiles: "urn:mpeg:dash:profile:cmaf:2019,urn:mpeg:dash:profile:isoff-live:2011"
            .to_owned(),
        min_buffer_time: IsoDuration::from_secs_f64(0.5),
        media_presentation_duration: None,
        availability_start_time: Some("2026-12-14T16:00:00Z".to_owned()),
        publish_time: Some("2026-12-14T16:00:02Z".to_owned()),
        minimum_update_period: Some(IsoDuration::from_secs_f64(0.25)),
        time_shift_buffer_depth: Some(IsoDuration::from_secs_f64(12.0)),
        suggested_presentation_delay: Some(IsoDuration::from_secs_f64(0.75)),
        base_url: None,
        service_descriptions: vec![ServiceDescription {
            id: Some("ll".to_owned()),
            latency: Some(Latency {
                target_ms: Some(750),
                min_ms: Some(250),
                max_ms: Some(2000),
            }),
        }],
        utc_timings: vec![UtcTiming {
            scheme_id_uri: "urn:mpeg:dash:utc:direct:2014".to_owned(),
            value: Some("2026-12-14T16:00:02Z".to_owned()),
        }],
        periods: vec![Period {
            id: Some("p0".to_owned()),
            start: Some(IsoDuration::from_secs_f64(0.0)),
            duration: None,
            base_url: None,
            adaptation_sets: vec![AdaptationSet {
                id: Some(0),
                content_type: Some(ContentType::Video),
                mime_type: Some("video/mp4".to_owned()),
                codecs: None,
                segment_alignment: Some(true),
                start_with_sap: Some(1),
                lang: None,
                base_url: None,
                segment_template: None,
                representations: vec![
                    Representation {
                        id: "high".to_owned(),
                        bandwidth: 2_000_000,
                        codecs: Some("avc1.64001f,Opus".to_owned()),
                        mime_type: Some("video/mp4".to_owned()),
                        width: Some(1280),
                        height: Some(720),
                        frame_rate: None,
                        audio_sampling_rate: None,
                        base_url: Some("layers/high/".to_owned()),
                        segment_template: Some(SegmentTemplate {
                            timescale: 1000,
                            duration: None,
                            start_number: 10,
                            initialization: Some("init.mp4".to_owned()),
                            media: Some("seg_$Number$.m4s".to_owned()),
                            presentation_time_offset: Some(20_000),
                            availability_time_offset: Some(1.75),
                            availability_time_complete: Some(false),
                            timeline: vec![
                                SegmentTimelineEntry {
                                    t: Some(20_000),
                                    d: 2000,
                                    r: None,
                                },
                                SegmentTimelineEntry {
                                    t: Some(22_000),
                                    d: 2000,
                                    r: Some(1),
                                },
                            ],
                        }),
                    },
                    Representation {
                        id: "low".to_owned(),
                        bandwidth: 600_000,
                        codecs: Some("avc1.42e01e,Opus".to_owned()),
                        mime_type: Some("video/mp4".to_owned()),
                        width: Some(640),
                        height: Some(360),
                        frame_rate: None,
                        audio_sampling_rate: None,
                        base_url: Some("layers/low/".to_owned()),
                        segment_template: Some(SegmentTemplate {
                            timescale: 1000,
                            duration: None,
                            start_number: 10,
                            initialization: Some("init.mp4".to_owned()),
                            media: Some("seg_$Number$.m4s".to_owned()),
                            presentation_time_offset: None,
                            availability_time_offset: Some(1.75),
                            availability_time_complete: Some(false),
                            timeline: vec![SegmentTimelineEntry {
                                t: Some(20_000),
                                d: 2000,
                                r: None,
                            }],
                        }),
                    },
                ],
            }],
        }],
    };

    let xml = mpd.to_xml();
    let parsed = parse_mpd(&xml).unwrap();
    assert_eq!(parsed, mpd);
}

#[test]
fn segment_template_expansion_handles_all_standard_identifiers() {
    assert_eq!(
        expand_segment_template("init-$RepresentationID$.mp4", "v0", None, None).unwrap(),
        "init-v0.mp4"
    );
    assert_eq!(
        expand_segment_template(
            "chunk-$RepresentationID$-$Number%05d$-$Time$.m4s",
            "720p",
            Some(42),
            Some(84_000)
        )
        .unwrap(),
        "chunk-720p-00042-84000.m4s"
    );
    assert_eq!(
        expand_segment_template("$$literal/$Number$.m4s", "a", Some(7), None).unwrap(),
        "$literal/7.m4s"
    );
    assert!(matches!(
        expand_segment_template("seg_$Number$.m4s", "a", None, None),
        Err(DashFormatError::InvalidTemplate(_))
    ));
}

#[test]
fn iso_duration_parses_standard_forms_and_rejects_invalid() {
    assert_eq!(IsoDuration::parse("PT0S").unwrap().as_secs_f64(), 0.0);
    assert_eq!(IsoDuration::parse("PT2.5S").unwrap().as_secs_f64(), 2.5);
    assert_eq!(IsoDuration::parse("PT1M30.5S").unwrap().as_secs_f64(), 90.5);
    assert_eq!(
        IsoDuration::parse("P1DT1H1M1S").unwrap().as_secs_f64(),
        90_061.0
    );
    assert!(IsoDuration::parse("2S").is_err());
    assert!(IsoDuration::parse("PT").is_err());
    assert!(IsoDuration::parse("").is_err());
}

#[test]
fn text_inspect_records_exact_xml_spans_and_invalid_diagnostics() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="dynamic" profiles="urn:mpeg:dash:profile:cmaf:2019" minBufferTime="PT0.5S">
  <ServiceDescription id="ll">
    <Latency target="750" min="250" max="2000"/>
  </ServiceDescription>
  <Period id="p0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <Representation id="main" bandwidth="1500000" width="1280" height="720">
        <SegmentTemplate timescale="1000" startNumber="0" initialization="init.mp4" media="seg_$Number$.m4s" availabilityTimeOffset="1.75" availabilityTimeComplete="false">
          <SegmentTimeline>
            <S t="0" d="2000"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>
"#;

    let report = Mpd::inspect_text(xml);
    assert!(report.is_ok(), "tree:\n{}", report.tree);
    assert_eq!(report.parsed.unwrap(), parse_mpd(xml).unwrap());

    let slice = |path: &str| -> &str {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing syntax path `{path}` in:\n{}", report.tree));
        &xml[node.span.byte_range()]
    };

    assert_eq!(slice("mpd_type"), "dynamic");
    assert_eq!(slice("min_buffer_time.seconds"), "PT0.5S");
    assert_eq!(slice("service_description[0].latency.target_ms"), "750");
    assert_eq!(
        slice("period[0].adaptation_sets[0].representations[0].bandwidth"),
        "1500000"
    );
    assert_eq!(
        slice("period[0].adaptation_sets[0].representations[0].width"),
        "1280"
    );
    assert_eq!(
        slice("period[0].adaptation_sets[0].representations[0].segment_template.timescale"),
        "1000"
    );
    assert_eq!(
        slice(
            "period[0].adaptation_sets[0].representations[0].segment_template.timeline_entry[0].d"
        ),
        "2000"
    );

    let bad_bw = r#"<MPD type="dynamic" profiles="urn:mpeg:dash:profile:cmaf:2019" minBufferTime="PT0.5S"><Period><AdaptationSet><Representation id="r0" bandwidth="oops"/></AdaptationSet></Period></MPD>"#;
    let bad_report = Mpd::inspect_text(bad_bw);
    assert!(matches!(
        bad_report.parsed,
        Err(DashFormatError::InvalidNumber {
            context: "bandwidth",
            ..
        })
    ));
    assert!(!bad_report.tree.diagnostics.is_empty());
    let bw_node = bad_report
        .tree
        .find_by_path("period[0].adaptation_sets[0].representations[0].bandwidth")
        .unwrap();
    assert_eq!(bw_node.status, NodeStatus::Invalid);
    assert_eq!(&bad_bw[bw_node.span.byte_range()], "oops");

    let missing_d = r#"<MPD type="static" profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><Representation id="r0" bandwidth="100"><SegmentTemplate><SegmentTimeline><S t="0"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
    let missing_d_rep = Mpd::inspect_text(missing_d);
    assert!(matches!(
        missing_d_rep.parsed,
        Err(DashFormatError::MissingAttribute {
            element: "S",
            name: "d"
        })
    ));
    assert!(!missing_d_rep.tree.diagnostics.is_empty());

    let wrong_close = r#"<MPD profiles="p" minBufferTime="PT1S"><Period></Wrong></MPD>"#;
    assert!(matches!(
        parse_mpd(wrong_close),
        Err(DashFormatError::MismatchedClosingTag { .. })
    ));
}

#[test]
fn wire_encode_and_decode_exact_roundtrip() {
    let mpd = Mpd {
        mpd_type: MpdType::Static,
        profiles: "urn:mpeg:dash:profile:cmaf:2019".to_owned(),
        min_buffer_time: IsoDuration::from_secs_f64(1.0),
        media_presentation_duration: Some(IsoDuration::from_secs_f64(4.0)),
        availability_start_time: None,
        publish_time: None,
        minimum_update_period: None,
        time_shift_buffer_depth: None,
        suggested_presentation_delay: None,
        base_url: None,
        service_descriptions: Vec::new(),
        utc_timings: Vec::new(),
        periods: Vec::new(),
    };

    let mut buf = bytes::BytesMut::new();
    let mut writer = ByteWriter::new(&mut buf);
    mpd.encode(&mut writer).unwrap();
    let decoded = Mpd::decode_exact(buf.freeze()).unwrap();
    assert_eq!(decoded, mpd);
}
