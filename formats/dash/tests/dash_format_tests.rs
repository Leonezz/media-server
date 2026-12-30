use dash_formats::{
    errors::DashFormatError,
    mpd::Mpd,
    parser::parse_mpd,
    types::{
        AdaptationSet, AudioSamplingRate, ContentType, IsoDuration, Latency, MpdType, Period,
        Representation, SegmentTemplate, SegmentTimelineEntry, ServiceDescription, UtcTiming,
        expand_segment_template,
    },
};
use wire_codec::{
    ByteWriter, NodeStatus, TextInspect, ValueDomain, ValueKey, ValueStatus, WireDecode, WireEncode,
};

#[test]
fn audio_channel_descriptors_preserve_hierarchy_order_and_source_positions() {
    use wire_codec::BitHit;

    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet>
      <AudioChannelConfiguration schemeIdUri="urn:mpeg:mpegB:cicp:ChannelConfiguration" value="6"/>
      <Representation id="ac3" bandwidth="320000" codecs="ac-3">
        <AudioChannelConfiguration schemeIdUri="tag:dolby.com,2014:dash:audio_channel_configuration:2011" value="F801"/>
        <AudioChannelConfiguration schemeIdUri="urn:test" value="x&amp;y" id="二"/>
      </Representation>
    </AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml).unwrap();
    let set = &parsed.periods[0].adaptation_sets[0];
    assert_eq!(
        set.audio_channel_configurations[0].value.as_deref(),
        Some("6")
    );
    let channels = &set.representations[0].audio_channel_configurations;
    assert_eq!(channels[0].value.as_deref(), Some("F801"));
    assert_eq!(channels[1].value.as_deref(), Some("x&y"));
    assert_eq!(channels[1].id.as_deref(), Some("二"));
    for wire in [xml.to_owned(), parsed.try_to_xml().unwrap()] {
        let report = Mpd::inspect_text(&wire);
        assert_eq!(report.parsed.unwrap(), parsed);
        let dolby = report.tree.find_by_path(
            "period[0].adaptation_sets[0].representations[0].audio_channel_configurations[0].scheme_id_uri",
        ).unwrap();
        assert!(dolby.value_info().unwrap().refs.iter().any(|r| {
            r.spec == &media_standards::ETSI_TS_102_366_V141 && r.clause == Some("I.1.2.1")
        }));
        for (field, token) in [
            ("audio_channel_configurations[0].value", "6"),
            (
                "representations[0].audio_channel_configurations[0].value",
                "F801",
            ),
            (
                "representations[0].audio_channel_configurations[1].scheme_id_uri",
                "urn:test",
            ),
            (
                "representations[0].audio_channel_configurations[1].value",
                "x&amp;y",
            ),
        ] {
            let path = format!("period[0].adaptation_sets[0].{field}");
            let node = report.tree.find_by_path(&path).unwrap();
            assert_eq!(&wire[node.span.byte_range()], token);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
    }
    let bad = xml.replace("urn:test", "  ");
    let report = Mpd::inspect_text(&bad);
    for err in [report.parsed.unwrap_err(), parse_mpd(&bad).unwrap_err()] {
        assert!(matches!(
            err,
            DashFormatError::InvalidAttribute {
                name: "AudioChannelConfiguration@schemeIdUri",
                byte_offset: Some(_),
                ..
            }
        ));
    }
    let node = report.tree.find_by_path(
        "period[0].adaptation_sets[0].representations[0].audio_channel_configurations[1].scheme_id_uri",
    ).unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(&bad[node.span.byte_range()], "  ");
}

#[test]
fn adaptation_set_rates_roundtrip_with_typed_inspection_and_validation() {
    let xml = r#"<MPD profiles="p" type="dynamic" minBufferTime="PT1S">
      <Period><AdaptationSet frameRate="30000/1001" audioSamplingRate="48000">
        <Representation id="x" bandwidth="100" frameRate="24" audioSamplingRate="44100"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let parsed = parse_mpd(xml).unwrap();
    let report = Mpd::inspect_text(xml);
    assert_eq!(report.parsed.unwrap(), parsed);
    for (field, value) in [
        ("frame_rate", "30000/1001"),
        ("audio_sampling_rate", "48000"),
    ] {
        let path = format!("period[0].adaptation_sets[0].{field}");
        let node = report.tree.find_by_path(&path).expect("typed rate field");
        assert_eq!(&xml[node.span.byte_range()], value);
    }
    let rendered = parsed.try_to_xml().unwrap();
    assert_eq!(parse_mpd(&rendered).unwrap(), parsed);
    assert!(rendered.contains(r#"frameRate="30000/1001""#));
    assert!(rendered.contains(r#"audioSamplingRate="48000""#));
    let invalid = xml.replace("48000", "0");
    assert!(parse_mpd(&invalid).is_err());
    assert!(Mpd::inspect_text(&invalid).parsed.is_err());
}

#[test]
fn audio_rate_interval_preserves_both_endpoints_and_source() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet audioSamplingRate="24000&#32;48000"><Representation id="x" bandwidth="64" audioSamplingRate="32000 44100"/></AdaptationSet></Period></MPD>"#;
    let report = Mpd::inspect_text(xml);
    let mpd = parse_mpd(xml).unwrap();
    assert_eq!(report.parsed.unwrap(), mpd);
    let rendered = mpd.try_to_xml().unwrap();
    assert!(rendered.contains(r#"audioSamplingRate="24000 48000""#));
    assert!(rendered.contains(r#"audioSamplingRate="32000 44100""#));
    assert_eq!(parse_mpd(&rendered).unwrap(), mpd);
    let mut invalid_mpd = mpd;
    invalid_mpd.periods[0].adaptation_sets[0].audio_sampling_rate =
        Some(AudioSamplingRate::Range {
            min: 48000,
            max: 24000,
        });
    assert!(invalid_mpd.try_to_xml().is_err());
    let path = "period[0].adaptation_sets[0].audio_sampling_rate";
    let node = report.tree.find_by_path(path).unwrap();
    assert_eq!(&xml[node.span.byte_range()], "24000&#32;48000");
    for bad in ["0 48000", "44100 0", "48000 24000", "8000 24000 48000"] {
        let invalid = xml.replace("24000&#32;48000", bad);
        assert!(parse_mpd(&invalid).is_err());
        let report = Mpd::inspect_text(&invalid);
        assert!(report.parsed.is_err());
        assert_eq!(
            report.tree.find_by_path(path).unwrap().status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn calendar_durations_do_not_lose_months_during_serialization() {
    let duration = IsoDuration::parse("P1Y2M3DT4H5M6.25S").unwrap();
    let rendered = duration.to_string();
    assert!(rendered.starts_with("P1Y2M"));
    let report = IsoDuration::inspect_text("P1Y2M3DT4H5M6.25S");
    assert_eq!(report.parsed.unwrap(), duration);
    let node = report.tree.find_by_path("calendar_duration").unwrap();
    assert_eq!(node.span.byte_range(), 0.."P1Y2M3DT4H5M6.25S".len());
    assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Contextual));
    assert!(report.tree.find_by_path("seconds").is_none());
    assert_eq!(IsoDuration::parse("P12M").unwrap().to_string(), "P1Y");
    assert!(IsoDuration::parse("P18446744073709551615Y").is_err());
    assert_eq!(IsoDuration::parse(&rendered).unwrap(), duration);
    assert_ne!(
        IsoDuration::parse("P1M").unwrap(),
        IsoDuration::parse("P30D").unwrap()
    );
}

#[test]
fn static_vod_mpd_roundtrip() {
    let mpd = Mpd {
        mpd_type: MpdType::Static,
        profiles: "urn:mpeg:dash:profile:isoff-on-demand:2011".to_owned(),
        min_buffer_time: IsoDuration::try_from_secs_f64(2.0).unwrap(),
        media_presentation_duration: Some(IsoDuration::try_from_secs_f64(12.5).unwrap()),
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
            start: Some(IsoDuration::try_from_secs_f64(0.0).unwrap()),
            duration: Some(IsoDuration::try_from_secs_f64(12.5).unwrap()),
            base_url: None,
            segment_base: None,
            segment_template: None,
            service_descriptions: Vec::new(),
            event_streams: Vec::new(),
            adaptation_sets: vec![AdaptationSet {
                id: Some(0),
                content_type: Some(ContentType::Video),
                mime_type: Some("video/mp4".to_owned()),
                codecs: Some("avc1.64001f".to_owned()),
                frame_rate: None,
                audio_sampling_rate: None,
                audio_channel_configurations: Vec::new(),
                content_protections: Vec::new(),
                roles: Vec::new(),
                inband_event_streams: Vec::new(),
                segment_alignment: Some(true),
                start_with_sap: Some(1),
                lang: Some("und".to_owned()),
                base_url: None,
                segment_base: None,
                segment_template: Some(SegmentTemplate {
                    timescale: 1000,
                    has_timescale: true,
                    duration: Some(4000),
                    start_number: 1,
                    has_start_number: true,
                    initialization: Some("$RepresentationID$/init.mp4".to_owned()),
                    media: Some("$RepresentationID$/seg_$Number%05d$.m4s".to_owned()),
                    presentation_time_offset: None,
                    availability_time_offset: None,
                    availability_time_complete: None,
                    timeline: Vec::new(),
                    ..Default::default()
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
                        audio_channel_configurations: Vec::new(),
                        content_protections: Vec::new(),
                        inband_event_streams: Vec::new(),
                        base_url: None,
                        segment_base: None,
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
                        audio_sampling_rate: Some(AudioSamplingRate::Single(48_000)),
                        audio_channel_configurations: Vec::new(),
                        content_protections: Vec::new(),
                        inband_event_streams: Vec::new(),
                        base_url: None,
                        segment_base: None,
                        segment_template: None,
                    },
                ],
            }],
        }],
    };

    let xml = mpd.try_to_xml().unwrap();
    let parsed = parse_mpd(&xml).unwrap();
    assert_eq!(parsed, mpd);
}

#[test]
fn dynamic_ll_dash_cmaf_mpd_roundtrip_and_simulcast_representations() {
    let mpd = Mpd {
        mpd_type: MpdType::Dynamic,
        profiles: "urn:mpeg:dash:profile:cmaf:2019,urn:mpeg:dash:profile:isoff-live:2011"
            .to_owned(),
        min_buffer_time: IsoDuration::try_from_secs_f64(0.5).unwrap(),
        media_presentation_duration: None,
        availability_start_time: Some("2026-12-14T16:00:00Z".to_owned()),
        publish_time: Some("2026-12-14T16:00:02Z".to_owned()),
        minimum_update_period: Some(IsoDuration::try_from_secs_f64(0.25).unwrap()),
        time_shift_buffer_depth: Some(IsoDuration::try_from_secs_f64(12.0).unwrap()),
        suggested_presentation_delay: Some(IsoDuration::try_from_secs_f64(0.75).unwrap()),
        base_url: None,
        service_descriptions: vec![ServiceDescription {
            id: 0,
            scopes: Vec::new(),
            latencies: vec![Latency {
                reference_id: None,
                target_ms: Some(750),
                min_ms: Some(250),
                max_ms: Some(2000),
            }],
        }],
        utc_timings: vec![UtcTiming {
            scheme_id_uri: "urn:mpeg:dash:utc:direct:2014".to_owned(),
            value: Some("2026-12-14T16:00:02Z".to_owned()),
        }],
        periods: vec![Period {
            id: Some("p0".to_owned()),
            start: Some(IsoDuration::try_from_secs_f64(0.0).unwrap()),
            duration: None,
            base_url: None,
            segment_base: None,
            segment_template: None,
            service_descriptions: Vec::new(),
            event_streams: Vec::new(),
            adaptation_sets: vec![AdaptationSet {
                id: Some(0),
                content_type: Some(ContentType::Video),
                mime_type: Some("video/mp4".to_owned()),
                codecs: None,
                frame_rate: None,
                audio_sampling_rate: None,
                audio_channel_configurations: Vec::new(),
                content_protections: Vec::new(),
                roles: Vec::new(),
                inband_event_streams: Vec::new(),
                segment_alignment: Some(true),
                start_with_sap: Some(1),
                lang: None,
                base_url: None,
                segment_base: None,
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
                        audio_channel_configurations: Vec::new(),
                        content_protections: Vec::new(),
                        inband_event_streams: Vec::new(),
                        base_url: Some("layers/high/".to_owned()),
                        segment_base: None,
                        segment_template: Some(SegmentTemplate {
                            timescale: 1000,
                            has_timescale: true,
                            duration: None,
                            start_number: 10,
                            has_start_number: true,
                            initialization: Some("init.mp4".to_owned()),
                            media: Some("seg_$Number$.m4s".to_owned()),
                            presentation_time_offset: Some(20_000),
                            availability_time_offset: Some(1.75),
                            availability_time_complete: Some(false),
                            timeline: vec![
                                SegmentTimelineEntry {
                                    t: Some(20_000),
                                    d: Some(2000),
                                    ..Default::default()
                                },
                                SegmentTimelineEntry {
                                    t: Some(22_000),
                                    d: Some(2000),
                                    r: Some(1),
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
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
                        audio_channel_configurations: Vec::new(),
                        content_protections: Vec::new(),
                        inband_event_streams: Vec::new(),
                        base_url: Some("layers/low/".to_owned()),
                        segment_base: None,
                        segment_template: Some(SegmentTemplate {
                            timescale: 1000,
                            has_timescale: true,
                            duration: None,
                            start_number: 10,
                            has_start_number: true,
                            initialization: Some("init.mp4".to_owned()),
                            media: Some("seg_$Number$.m4s".to_owned()),
                            presentation_time_offset: None,
                            availability_time_offset: Some(1.75),
                            availability_time_complete: Some(false),
                            timeline: vec![SegmentTimelineEntry {
                                t: Some(20_000),
                                d: Some(2000),
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                    },
                ],
            }],
        }],
    };

    let xml = mpd.try_to_xml().unwrap();
    // Parsing our own output also accepts legacy unsorted elements. Check the
    // schema sequence independently of the reader.
    assert!(xml.find("</ServiceDescription>").unwrap() < xml.find("<Period ").unwrap());
    assert!(xml.rfind("</Period>").unwrap() < xml.find("<UTCTiming ").unwrap());
    let parsed = parse_mpd(&xml).unwrap();
    assert_eq!(parsed, mpd);
}

#[test]
fn segment_template_expansion_handles_all_standard_identifiers() {
    assert_eq!(
        expand_segment_template("init-$RepresentationID$.mp4", "v0", None, None, None).unwrap(),
        "init-v0.mp4"
    );
    assert_eq!(
        expand_segment_template(
            "chunk-$RepresentationID$-$Bandwidth%08d$-$Number%05d$-$Time%04x$.m4s",
            "720p",
            Some(2_500_000),
            Some(42),
            Some(0x1f4)
        )
        .unwrap(),
        "chunk-720p-02500000-00042-01f4.m4s"
    );
    assert_eq!(
        expand_segment_template("$$literal/$Number$.m4s", "a", None, Some(7), None).unwrap(),
        "$literal/7.m4s"
    );
    assert!(matches!(
        expand_segment_template("seg_$Number$.m4s", "a", None, None, None),
        Err(DashFormatError::InvalidTemplate(_))
    ));
}

#[test]
fn duration_and_availability_offset_preserve_small_decimals_and_normalize_zero() {
    let mut mpd=parse_mpd(r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><SegmentTemplate timescale="1" duration="1" media="seg.m4s" availabilityTimeOffset="0"/></AdaptationSet></Period></MPD>"#).unwrap();
    for seconds in [-0.0, 0.000000123456789, 1.00000007] {
        mpd.min_buffer_time = IsoDuration::try_from_secs_f64(seconds).unwrap();
        mpd.periods[0].adaptation_sets[0]
            .segment_template
            .as_mut()
            .unwrap()
            .availability_time_offset = Some(seconds);
        let xml = mpd.try_to_xml().unwrap();
        assert!(
            !xml.contains("PT-0S") && !xml.contains("availabilityTimeOffset=\"-0\""),
            "{xml}"
        );
        assert_eq!(parse_mpd(&xml).unwrap(), mpd);
    }
}

#[test]
fn iso_duration_parses_standard_forms_and_rejects_invalid() {
    for input in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.25] {
        assert!(matches!(
            IsoDuration::try_from_secs_f64(input),
            Err(DashFormatError::InvalidDuration(_))
        ));
    }
    assert_eq!(IsoDuration::parse("PT0S").unwrap().as_secs_f64(), Some(0.0));
    assert_eq!(
        IsoDuration::parse("PT2.5S").unwrap().as_secs_f64(),
        Some(2.5)
    );
    assert_eq!(
        IsoDuration::parse("PT1M30.5S").unwrap().as_secs_f64(),
        Some(90.5)
    );
    assert_eq!(
        IsoDuration::parse("P1DT1H1M1S").unwrap().as_secs_f64(),
        Some(90_061.0)
    );
    assert!(IsoDuration::parse("2S").is_err());
    assert!(IsoDuration::parse("PT").is_err());
    assert!(IsoDuration::parse("").is_err());
}

#[test]
fn text_inspect_records_exact_xml_spans_and_invalid_diagnostics() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="dynamic" profiles="urn:mpeg:dash:profile:cmaf:2019" minBufferTime="PT0.5S">
  <ServiceDescription id="0">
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
    assert_eq!(slice("service_description[0].latency[0].target_ms"), "750");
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
        min_buffer_time: IsoDuration::try_from_secs_f64(1.0).unwrap(),
        media_presentation_duration: Some(IsoDuration::try_from_secs_f64(4.0).unwrap()),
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

#[test]
fn dash_review_regressions_safe_xml_cdata_entities_templates_and_validation() {
    // 1. Unknown elements with plain text, nested elements, comments, CDATA, and dual audioSamplingRate
    let rich_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:cenc="urn:mpeg:cenc:2013" type="dynamic" profiles="urn:mpeg:dash:profile:cmaf:2019" minBufferTime="PT1.5S">
  <ProgramInformation>
    <Title>Live &amp; Direct</Title>
    <Source><![CDATA[Studio <A&B>]]></Source>
  </ProgramInformation>
  <Location>https://cdn.example.com/live/manifest.mpd</Location>
  <BaseURL><!-- mid comment --><![CDATA[https://cdn.example.com/live/?a=1&b=2]]></BaseURL>
  <Period id="p0">
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed">
        <cenc:pssh>AAAAOHBzc2gAAAAA7e+LqXnWSs6jyCfc1R0h7QAAABgIARIQ</cenc:pssh>
      </ContentProtection>
      <Representation id="heaac" bandwidth="64000" codecs="mp4a.40.5" audioSamplingRate="24000 48000">
        <SegmentTemplate initialization="init_$RepresentationID$_$Bandwidth$.mp4" media="seg_$Number%04X$_$Time%06o$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>
"#;
    let report = Mpd::inspect_text(rich_xml);
    assert!(report.is_ok(), "tree:\n{}", report.tree);
    let mpd = report.parsed.unwrap();
    assert_eq!(mpd, parse_mpd(rich_xml).unwrap());
    assert_eq!(
        mpd.base_url.as_deref(),
        Some("https://cdn.example.com/live/?a=1&b=2")
    );
    let rep = &mpd.periods[0].adaptation_sets[0].representations[0];
    assert_eq!(
        rep.audio_sampling_rate,
        Some(AudioSamplingRate::Range {
            min: 24_000,
            max: 48_000
        })
    );
    let tpl = rep.segment_template.as_ref().unwrap();
    assert_eq!(tpl.timescale, 1);
    assert_eq!(tpl.start_number, 1);
    assert_eq!(
        tpl.resolve_initialization(&rep.id, Some(rep.bandwidth))
            .unwrap()
            .as_deref(),
        Some("init_heaac_64000.mp4")
    );
    assert_eq!(
        tpl.resolve_media(&rep.id, Some(rep.bandwidth), 0x2a, Some(0o755))
            .unwrap()
            .as_deref(),
        Some("seg_002A_000755.m4s")
    );

    // Confirm traced `period[0]` span covers the entire <Period>...</Period> block in safe Rust!
    let period_node = report.tree.find_by_path("period[0]").unwrap();
    let period_slice = &rich_xml[period_node.span.byte_range()];
    assert!(period_slice.starts_with("<Period id=\"p0\">"));
    assert!(period_slice.ends_with("</Period>"));

    // 2. SegmentTemplate::default() uses timescale=1, start_number=1, and @initialization rejects $Number$/$Time$
    let def_tpl = SegmentTemplate {
        initialization: Some("init_$Number$.mp4".to_owned()),
        ..SegmentTemplate::default()
    };
    assert_eq!(def_tpl.timescale, 1);
    assert_eq!(def_tpl.start_number, 1);
    assert!(def_tpl.resolve_initialization("v0", Some(1000)).is_err());

    // 3. format_template_u64 width <= 64 DoS cap & format specifiers %0[width][diuxXo]
    assert!(
        expand_segment_template("seg_$Number%09999999999d$.m4s", "v", None, Some(1), None).is_err()
    );
    assert!(expand_segment_template("seg_$Number%065d$.m4s", "v", None, Some(1), None).is_err());
    assert_eq!(
        expand_segment_template(
            "seg_$Number%04i$_$Number%04u$.m4s",
            "v",
            None,
            Some(7),
            None
        )
        .unwrap(),
        "seg_0007_0007.m4s"
    );

    // 4. Strict XML attributes, entities, timescale="0", and root-level inspect_text diagnostics
    for bad_xml in [
        "",
        "not xml",
        r#"<MPD type="static"profiles="p" minBufferTime="PT1S"/>"#, // missing whitespace between attrs
        r#"<MPD type="static" type="dynamic" profiles="p" minBufferTime="PT1S"/>"#, // duplicate attr
        r#"<MPD 1bad="x" profiles="p" minBufferTime="PT1S"/>"#, // invalid XML Name
        r#"<MPD profiles="p&unknown;" minBufferTime="PT1S"/>"#, // unknown entity
        r#"<MPD profiles="p&amp" minBufferTime="PT1S"/>"#,      // unclosed entity
        r#"<MPD profiles="p&#0;" minBufferTime="PT1S"/>"#,      // illegal XML 1.0 NUL entity
        r#"<MPD profiles="p&#x0;" minBufferTime="PT1S"/>"#,     // illegal XML 1.0 hex NUL entity
        r#"<MPD type="static"/>"#,                              // missing profiles & minBufferTime
        r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><SegmentTemplate timescale="0"/></AdaptationSet></Period></MPD>"#,
        r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><Representation id="a" bandwidth="1" audioSamplingRate="0"/></AdaptationSet></Period></MPD>"#,
    ] {
        assert!(
            parse_mpd(bad_xml).is_err(),
            "expected failure for: {bad_xml}"
        );
        let rep = Mpd::inspect_text(bad_xml);
        assert!(rep.parsed.is_err());
        assert!(
            !rep.tree.diagnostics.is_empty(),
            "expected non-empty diagnostics for: {bad_xml}"
        );
    }

    // 5. Strict ISO 8601 duration ordering & digits
    for bad_dur in [
        "P1D2Y", "P1Y1Y", "PT1S2M", "PT1M1M", "PT.5S", "PT5.S", "P1.5D", "PT1.5H",
    ] {
        assert!(
            IsoDuration::parse(bad_dur).is_err(),
            "expected duration failure for `{bad_dur}`"
        );
    }
    let calendar = IsoDuration::parse("P1Y2M3DT4H5M6.25S").unwrap();
    assert_eq!(calendar.as_secs_f64(), None);
    assert_eq!(
        calendar.components(),
        (14, 3.0 * 86_400.0 + 4.0 * 3_600.0 + 300.0 + 6.25)
    );

    // 6. Mpd::validate(), try_to_xml(), and WireEncode validation
    let mut bad_mpd = mpd.clone();
    bad_mpd.periods[0].adaptation_sets[0].representations[0]
        .segment_template
        .as_mut()
        .unwrap()
        .timescale = 0;
    assert!(bad_mpd.validate().is_err());
    assert!(bad_mpd.try_to_xml().is_err());
    let mut enc_buf = bytes::BytesMut::new();
    assert!(bad_mpd.encode(&mut ByteWriter::new(&mut enc_buf)).is_err());

    let mut bad_ctrl_mpd = mpd.clone();
    bad_ctrl_mpd.profiles = "urn:bad\0profile".to_owned();
    assert!(bad_ctrl_mpd.validate().is_err());
    assert!(bad_ctrl_mpd.try_to_xml().is_err());
    assert!(dash_formats::writer::render_mpd(&bad_ctrl_mpd).is_err());
    let mut prefix = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(
        bad_ctrl_mpd
            .encode(&mut ByteWriter::new(&mut prefix))
            .is_err()
    );
    assert_eq!(prefix.as_ref(), b"prefix");

    let mut bad_ato_mpd = mpd;
    bad_ato_mpd.periods[0].adaptation_sets[0].representations[0]
        .segment_template
        .as_mut()
        .unwrap()
        .availability_time_offset = Some(-1.0);
    assert!(bad_ato_mpd.validate().is_err());
}

#[test]
fn xml_element_nesting_depth_enforces_max_across_parse_and_inspect() {
    use dash_formats::parser::MAX_XML_DEPTH;
    use wire_codec::{InspectTextReader, PlainTextReader, TextCursor};

    // Build an MPD with total XML element nesting depth `total_depth`:
    // <MPD> (depth 1) -> <Period> (depth 2) -> (total_depth - 2) nested unknown <ext> elements.
    let build_nested_mpd = |total_depth: usize| -> String {
        assert!(total_depth >= 2);
        let unknown_layers = total_depth - 2;
        let mut s = String::from(
            r#"<MPD type="static" profiles="urn:mpeg:dash:profile:cmaf:2019" minBufferTime="PT1S"><Period id="p0">"#,
        );
        for _ in 0..unknown_layers {
            s.push_str("<ext>");
        }
        for _ in 0..unknown_layers {
            s.push_str("</ext>");
        }
        s.push_str("</Period></MPD>");
        s
    };

    // 1. Exactly MAX_XML_DEPTH succeeds in parse, decode_exact, and inspect_text with identical consumption.
    let ok_xml = build_nested_mpd(MAX_XML_DEPTH);
    let parsed_ok = Mpd::parse(&ok_xml).expect("exact MAX_XML_DEPTH must succeed");
    let decoded_ok =
        Mpd::decode_exact(bytes::Bytes::copy_from_slice(ok_xml.as_bytes())).expect("decode_exact");
    assert_eq!(parsed_ok, decoded_ok);

    let mut plain_ok = PlainTextReader::new(&ok_xml);
    let plain_mpd = Mpd::decode_text(&mut plain_ok).unwrap();
    let mut inspect_ok = InspectTextReader::new_root(Mpd::SCHEMA.root, &ok_xml);
    let inspect_res = Mpd::decode_text(&mut inspect_ok);
    let ok_offset_plain = plain_ok.current_offset();
    let ok_offset_inspect = inspect_ok.current_offset();
    let report_ok = inspect_ok.finish(inspect_res);
    assert!(report_ok.is_ok(), "tree:\n{}", report_ok.tree);
    assert_eq!(plain_mpd, report_ok.parsed.unwrap());
    assert_eq!(ok_offset_plain, ok_xml.len());
    assert_eq!(ok_offset_inspect, ok_offset_plain);

    // 2. MAX_XML_DEPTH + 1 fails before recursing further, with identical error, offset, and span!
    let too_deep_xml = build_nested_mpd(MAX_XML_DEPTH + 1);
    let parse_err = Mpd::parse(&too_deep_xml).expect_err("MAX_XML_DEPTH + 1 must be rejected");
    assert!(matches!(
        parse_err,
        DashFormatError::NestingTooDeep {
            max: MAX_XML_DEPTH,
            ..
        }
    ));
    let decode_err = Mpd::decode_exact(bytes::Bytes::copy_from_slice(too_deep_xml.as_bytes()))
        .expect_err("decode_exact must reject MAX_XML_DEPTH + 1");
    assert!(matches!(
        decode_err,
        DashFormatError::NestingTooDeep {
            max: MAX_XML_DEPTH,
            ..
        }
    ));
    assert_eq!(parse_err.to_string(), decode_err.to_string());

    let mut plain_fail = PlainTextReader::new(&too_deep_xml);
    let plain_err = Mpd::decode_text(&mut plain_fail).unwrap_err();
    let fail_offset_plain = plain_fail.current_offset();

    let mut inspect_fail = InspectTextReader::new_root(Mpd::SCHEMA.root, &too_deep_xml);
    let inspect_fail_res = Mpd::decode_text(&mut inspect_fail);
    let fail_offset_inspect = inspect_fail.current_offset();
    let report_fail = Mpd::inspect_text(&too_deep_xml);
    let inspect_err = report_fail.parsed.unwrap_err();

    assert!(matches!(
        plain_err,
        DashFormatError::NestingTooDeep {
            max: MAX_XML_DEPTH,
            ..
        }
    ));
    assert!(matches!(
        inspect_err,
        DashFormatError::NestingTooDeep {
            max: MAX_XML_DEPTH,
            ..
        }
    ));
    assert_eq!(plain_err.to_string(), inspect_err.to_string());
    assert_eq!(
        fail_offset_plain, fail_offset_inspect,
        "plain and inspect cursor consumption must match on depth failure"
    );
    assert!(inspect_fail_res.is_err());
    assert!(!report_fail.tree.diagnostics.is_empty());
    let diag = &report_fail.tree.diagnostics[0];
    assert_eq!(diag.span.byte_range().start, fail_offset_plain);
    assert_eq!(&too_deep_xml[diag.span.byte_range()], "<ext>");
}

#[test]
fn xml_rejection_stops_all_cursors_at_the_offending_token_and_covers_it_in_ancestors() {
    use wire_codec::{ByteReader, InspectTextReader, PlainTextReader, TextCursor};

    let root = "<MPD profiles='p' minBufferTime='PT1S'>";
    for (before, bad, after) in [
        (
            "\u{feff}".to_owned(),
            "\u{feff}",
            "<MPD profiles='p' minBufferTime='PT1S'/>   ",
        ),
        (
            String::new(),
            "\u{a0}",
            "<MPD profiles='p' minBufferTime='PT1S'/>",
        ),
        (
            String::new(),
            "text",
            "<MPD profiles='p' minBufferTime='PT1S'/>",
        ),
        (root.to_owned(), "杂散", "</MPD>"),
        (
            String::new(),
            "<bad:MPD profiles='p' minBufferTime='PT1S'/>",
            "",
        ),
        (
            "<MPD profiles='p' minBufferTime='PT1S' xmlns='urn:mpeg:dash:schema:mpd:2011'>".into(),
            "<bad:Period/>",
            "</MPD>",
        ),
        (
            format!("\u{feff}{root}<Period id='开头'><!--中文-->"),
            "<bad:AdaptationSet lang='中文'>",
            "</bad:AdaptationSet></Period></MPD>",
        ),
        (
            format!("{root}<Period><Extension>"),
            "<bad:扩展/>",
            "</Extension></Period></MPD>",
        ),
        (format!("{root}<Period>"), "</Wrong>", "</MPD>"),
        (
            format!("{root}<Period><BaseURL>"),
            "<bad/>",
            "</BaseURL></Period></MPD>",
        ),
        (format!("{root}</MPD>"), "<Extra/>", "\n"),
        (format!("{root}</MPD>"), "\u{3000}", ""),
    ] {
        let xml = format!("{before}{bad}{after}");
        let mut plain = PlainTextReader::new(&xml);
        let mut inspect = InspectTextReader::new_root(Mpd::SCHEMA.root, &xml);
        let mut bytes = ByteReader::from_slice(xml.as_bytes());
        let err = Mpd::decode_text(&mut plain).unwrap_err().to_string();
        let result = Mpd::decode_text(&mut inspect);
        assert_eq!(result.as_ref().unwrap_err().to_string(), err, "{xml}");
        assert_eq!(
            Mpd::decode(&mut bytes).unwrap_err().to_string(),
            err,
            "{xml}"
        );
        assert_eq!(plain.current_offset(), before.len(), "{xml}");
        assert_eq!(inspect.current_offset(), before.len(), "{xml}");
        assert_eq!(bytes.remaining(), bad.len() + after.len(), "{xml}");
        assert_eq!(bytes.into_inner(), &xml.as_bytes()[before.len()..]);
        let report = inspect.finish(result);
        let diag = &report.tree.diagnostics[0];
        assert_eq!(
            report.tree.get(diag.node_id).unwrap().status,
            NodeStatus::Invalid
        );
        assert_eq!(
            diag.span.byte_range(),
            before.len()..before.len() + bad.len(),
            "{xml}"
        );
        for node in &report.tree.nodes {
            assert_eq!(
                node.span.wire_bits(),
                u64::from(node.span.effective_bits),
                "{xml}: {node:?}"
            );
            assert!(!node.span.has_emulation_prevention());
            if let Some(parent) = node.parent {
                let scope = report.tree.nodes[parent.index()].span;
                assert!(
                    scope.start <= node.span.start && node.span.end <= scope.end,
                    "{xml}: {node:?}"
                );
            }
        }
    }
}

#[test]
fn numeric_xml_whitespace_preserves_raw_spans_and_advanced_alternatives() {
    use wire_codec::{BitHit, SyntaxValue};

    for (left, right) in [(" ", " "), ("&#x9;", "&#xD;&#xA;"), ("\t", "\r\n")] {
        let xml = format!(
            "<MPD profiles='p' minBufferTime='PT1S'><!--前-->
             <ServiceDescription id='{left}1{right}'/>
             <Period><AdaptationSet>
               <Representation id='plain' bandwidth='1'><SegmentTemplate duration='1'/></Representation>
               <Representation id='fixed' bandwidth='2'><SegmentTemplate duration='2' endNumber='{left}4{right}' k='{left}2{right}' endSubNumber='{left}0{right}'/></Representation>
               <Representation id='timeline' bandwidth='3'><SegmentTemplate><SegmentTimeline><S d='2' k='{left}2{right}' r='{left}-1{right}'/></SegmentTimeline></SegmentTemplate></Representation>
             </AdaptationSet></Period></MPD>"
        );
        let mpd = Mpd::parse(&xml).unwrap();
        let report = Mpd::inspect_text(&xml);
        assert_eq!(report.parsed.unwrap(), mpd);
        assert!(report.tree.diagnostics.is_empty());
        assert_eq!(Mpd::decode_exact(xml.as_bytes()).unwrap(), mpd);
        assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
        let reps = &mpd.periods[0].adaptation_sets[0].representations;
        reps[0]
            .segment_template
            .as_ref()
            .unwrap()
            .validate_sequential_timing()
            .unwrap();
        for (path, value) in [
            ("service_description[0].id", SyntaxValue::UInt(1)),
            (
                "period[0].adaptation_sets[0].representations[1].segment_template.endNumber",
                SyntaxValue::UInt(4),
            ),
            (
                "period[0].adaptation_sets[0].representations[1].segment_template.k",
                SyntaxValue::UInt(2),
            ),
            (
                "period[0].adaptation_sets[0].representations[1].segment_template.endSubNumber",
                SyntaxValue::UInt(0),
            ),
            (
                "period[0].adaptation_sets[0].representations[2].segment_template.timeline_entry[0].k",
                SyntaxValue::UInt(2),
            ),
            (
                "period[0].adaptation_sets[0].representations[2].segment_template.timeline_entry[0].r",
                SyntaxValue::Int(-1),
            ),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.value, value);
            assert_eq!(
                &xml[node.span.byte_range()],
                format!("{left}{value}{right}")
            );
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
    }
}

#[test]
fn numeric_xml_whitespace_never_erases_internal_space_or_masks_overflow() {
    use std::num::IntErrorKind;

    for (token, kind) in [
        (" 1 2 ", IntErrorKind::InvalidDigit),
        ("&#x9;1&#x9;2 ", IntErrorKind::InvalidDigit),
        ("&#xA0;2", IntErrorKind::InvalidDigit),
        (" &#x9; ", IntErrorKind::Empty),
        (" &#x9;18446744073709551616 ", IntErrorKind::PosOverflow),
    ] {
        let xml = format!(
            "<MPD profiles='中文' minBufferTime='PT1S'><Period><SegmentTemplate endNumber='{token}'/></Period></MPD>"
        );
        let report = Mpd::inspect_text(&xml);
        let node = report
            .tree
            .find_by_path("period[0].segment_template.endNumber")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(&xml[node.span.byte_range()], token);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
        for error in [Mpd::parse(&xml).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(matches!(
                error,
                DashFormatError::InvalidNumber { context: "SegmentTemplate@endNumber", byte_offset, .. }
                    if byte_offset == Some(node.span.byte_range().start)
            ));
            assert_eq!(
                yams_diagnostics::find_source::<std::num::ParseIntError>(&error)
                    .unwrap()
                    .kind(),
                &kind
            );
        }
    }
}

#[test]
fn presentation_type_uses_xml_characters_for_lookup_and_source_bytes_for_positions() {
    use std::fmt::Write;

    use wire_codec::{BitHit, BitPos, InspectLabel, RefRole, SyntaxValue};

    // Each character is literal, decimal or hexadecimal. Put a second copy
    // in a different attribute so searching the input cannot recover the span.
    for (token, kind) in [("static", MpdType::Static), ("dynamic", MpdType::Dynamic)] {
        for mut choices in 0..3usize.pow(token.len() as u32) {
            let mut raw = String::new();
            for ch in token.bytes() {
                match choices % 3 {
                    0 => raw.push(char::from(ch)),
                    1 => write!(raw, "&#{ch};").unwrap(),
                    _ => write!(raw, "&#x{ch:x};").unwrap(),
                }
                choices /= 3;
            }
            let prefix = format!("<MPD profiles='中文-{raw}' minBufferTime='PT1S' type='");
            let xml = format!("{prefix}{raw}'><Period/></MPD>");
            let parsed = parse_mpd(&xml).unwrap();
            let report = Mpd::inspect_text(&xml);
            assert_eq!(parsed.mpd_type, kind);
            assert_eq!(report.parsed.unwrap(), parsed);
            let node = report.tree.find_by_path("mpd_type").unwrap();
            assert_eq!(
                node.span.byte_range(),
                prefix.len()..prefix.len() + raw.len()
            );
            assert_eq!(&xml[node.span.byte_range()], raw);
            assert_eq!(node.value, SyntaxValue::Text(token.into()));
            assert_eq!(node.value_info().unwrap(), kind.value_info().unwrap());
            assert_eq!(
                report
                    .tree
                    .node_at_bit(BitPos::from_byte(prefix.len() + raw.len() - 1)),
                BitHit::Node(node.id)
            );
            assert!(node.semantics().refs().any(|r| {
                r.spec == &media_standards::DASH_MPD_XSD_6
                    && r.role == RefRole::Syntax
                    && r.clause == Some("XSD PresentationType")
            }));
        }
    }
}

#[test]
fn presentation_type_preserves_whitespace_and_distinguishes_an_omitted_default() {
    use wire_codec::SyntaxValue;

    let prefix = "<MPD profiles='中文' minBufferTime='PT1S'";
    let absent = Mpd::inspect_text(&format!("{prefix}><Period/></MPD>"));
    assert_eq!(absent.parsed.unwrap().mpd_type, MpdType::Static);
    assert!(absent.tree.find_by_path("mpd_type").is_none());
    let prefix = format!("{prefix} type='");
    for raw in [
        " static",
        "dynamic ",
        "&#x9;static",
        "dynamic&#32;",
        "sta&#32;tic",
        "dynam&#73;c",
    ] {
        let xml = format!("{prefix}{raw}'><Period/></MPD>");
        let report = Mpd::inspect_text(&xml);
        for err in [parse_mpd(&xml).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(matches!(err, DashFormatError::InvalidAttribute {
                name: "type", byte_offset: Some(at), ..
            } if at == prefix.len()));
        }
        let node = report.tree.find_by_path("mpd_type").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(&xml[node.span.byte_range()], raw);
        assert_eq!(node.value, SyntaxValue::Text(raw.into()));
        assert!(node.value_info().is_none());
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    }
}

#[test]
fn content_type_assignments_use_xml_tokens_even_for_extension_variants() {
    use wire_codec::{InspectLabel, InspectValues};

    let assigned = ["application", "audio", "font", "image", "text", "video"];
    assert_eq!(ContentType::TABLE.entries().len(), assigned.len());
    for token in assigned.into_iter().chain(["muxed", "x-custom", " video "]) {
        let xml = format!(
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet contentType="{token}"/></Period></MPD>"#
        );
        let report = Mpd::inspect_text(&xml);
        let mpd = report.parsed.unwrap();
        let content_type = mpd.periods[0].adaptation_sets[0]
            .content_type
            .as_ref()
            .unwrap();
        let node = report
            .tree
            .find_by_path("period[0].adaptation_sets[0].content_type")
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], token);
        assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Code));
        if assigned.contains(&token) {
            let row = node.value_info().unwrap();
            assert_eq!(row.key, ValueKey::Text(token));
            assert_eq!(row.status, ValueStatus::Assigned);
            assert_eq!(content_type.value_info(), Some(row));
        } else {
            // The parser accepts a multiplexed-stream hint and trims whitespace.
            // Neither spelling is an additional XSD assignment.
            assert_eq!(node.value_info(), None, "{token}");
        }
    }
}

#[test]
fn representation_mime_names_ignore_ascii_case_but_preserve_the_original_attribute() {
    use wire_codec::{BitHit, SyntaxValue};

    for (raw, decoded, registered) in [
        ("video/mp4", "video/mp4", Some("video/mp4")),
        ("ViDeO/Mp4", "ViDeO/Mp4", Some("video/mp4")),
        ("AuDio&#47;Mp4", "AuDio/Mp4", Some("audio/mp4")),
        ("video/X-New", "video/X-New", None),
        (" video/mp4 ", " video/mp4 ", None),
        ("video/mp4;abc=1", "video/mp4;abc=1", None),
    ] {
        let xml = format!(
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet>
              <Representation id="a" bandwidth="1" mimeType="{raw}"/>
            </AdaptationSet></Period></MPD>"#
        );
        let report = Mpd::inspect_text(&xml);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, parse_mpd(&xml).unwrap());
        let representation = &parsed.periods[0].adaptation_sets[0].representations[0];
        assert_eq!(representation.mime_type.as_deref(), Some(decoded));
        let node = report
            .tree
            .find_by_path("period[0].adaptation_sets[0].representations[0].mime_type")
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], raw);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        assert_eq!(node.value, SyntaxValue::Text(decoded.into()));
        assert_eq!(
            node.value_info().map(|row| row.key),
            registered.map(ValueKey::Text),
            "{raw}"
        );
    }
}

#[test]
fn scheme_uri_lookup_collapses_xml_whitespace_without_rewriting_descriptor_strings() {
    use wire_codec::{BitHit, SyntaxValue};

    let xml = r#"<MPD profiles="中文" minBufferTime="PT1S"><Period><AdaptationSet>
      <Role schemeIdUri=" urn:mpeg:dash:role:2011 " value=" main&#x9; "/>
      <Role schemeIdUri="&#x9;urn:mpeg:dash:r&#111;le:2011&#xA;"/>
      <Role schemeIdUri="&#xD;urn:example:&#x9;  &#xA;role "/>
      <Role schemeIdUri="&#xA0;urn:mpeg:dash:role:2011"/>
    </AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml).unwrap();
    let report = Mpd::inspect_text(xml);
    assert_eq!(report.parsed.unwrap(), parsed);
    assert_eq!(Mpd::decode_exact(xml.as_bytes()).unwrap(), parsed);
    assert_eq!(parse_mpd(&parsed.try_to_xml().unwrap()).unwrap(), parsed);
    let roles = &parsed.periods[0].adaptation_sets[0].roles;
    let field = |i, name| {
        report
            .tree
            .find_by_path(&format!("period[0].adaptation_sets[0].roles[{i}].{name}"))
            .unwrap()
    };
    const ROLE: &str = "urn:mpeg:dash:role:2011";
    for (i, raw, decoded, token, registered) in [
        (
            0,
            " urn:mpeg:dash:role:2011 ",
            " urn:mpeg:dash:role:2011 ",
            ROLE,
            true,
        ),
        (
            1,
            "&#x9;urn:mpeg:dash:r&#111;le:2011&#xA;",
            "\turn:mpeg:dash:role:2011\n",
            ROLE,
            true,
        ),
        (
            2,
            "&#xD;urn:example:&#x9;  &#xA;role ",
            "\rurn:example:\t  \nrole ",
            "urn:example: role",
            false,
        ),
        (
            3,
            "&#xA0;urn:mpeg:dash:role:2011",
            "\u{a0}urn:mpeg:dash:role:2011",
            "\u{a0}urn:mpeg:dash:role:2011",
            false,
        ),
    ] {
        assert_eq!(roles[i].scheme_id_uri, decoded);
        let node = field(i, "scheme_id_uri");
        assert_eq!(&xml[node.span.byte_range()], raw);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        assert_eq!(node.value, SyntaxValue::Text(token.into()));
        assert_eq!(
            node.value_info().map(|v| v.key),
            registered.then_some(ValueKey::Text(ROLE))
        );
    }
    let value = field(0, "value");
    assert_eq!(roles[0].value.as_deref(), Some(" main\t "));
    assert_eq!(value.value, SyntaxValue::Text(" main\t ".into()));
    assert_eq!(&xml[value.span.byte_range()], " main&#x9; ");
}

#[test]
fn descriptor_and_mime_lookups_preserve_source_bytes_and_scheme_context() {
    use wire_codec::RefRole;

    let xml = r#"<MPD profiles="p" minBufferTime="PT1S">
      <UTCTiming schemeIdUri="&#xA;urn:mpeg:dash:utc:d&#105;rect:2014 " value="2026-12-24T00:00:00Z"/>
      <Period>
        <EventStream schemeIdUri=" urn:mpeg:dash:event:callback:2015&#x9;"/>
        <AdaptationSet id="7" mimeType="audio&#47;mp4">
          <ContentProtection schemeIdUri=" urn:mpeg:dash:mp4protection:2011 " value="cenc"/>
          <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
          <Role schemeIdUri="urn:test:extension" value="main"/>
          <AudioChannelConfiguration schemeIdUri="&#x9;urn:mpeg:mpegB:cicp:ChannelConfiguration " value="6"/>
          <InbandEventStream schemeIdUri=" urn:mpeg:dash:event:2012&#xA;"/>
          <Representation id="a" bandwidth="1" mimeType="application/x-new"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let report = Mpd::inspect_text(xml);
    assert_eq!(report.parsed.unwrap(), parse_mpd(xml).unwrap());
    let node = |path: &str| {
        report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"))
    };
    let field = |suffix: &str| node(&format!("period[0].adaptation_sets[0].{suffix}"));
    let utc = node("utc_timing[0].scheme_id_uri");
    assert_eq!(
        &xml[utc.span.byte_range()],
        "&#xA;urn:mpeg:dash:utc:d&#105;rect:2014 "
    );
    assert_eq!(&xml[field("mime_type").span.byte_range()], "audio&#47;mp4");
    assert_eq!(
        field("mime_type").value_info().unwrap().key,
        ValueKey::Text("audio/mp4")
    );
    for (item, key) in [
        (utc, "urn:mpeg:dash:utc:direct:2014"),
        (
            node("period[0].event_streams[0].scheme_id_uri"),
            "urn:mpeg:dash:event:callback:2015",
        ),
        (
            field("content_protections[0].scheme_id_uri"),
            "urn:mpeg:dash:mp4protection:2011",
        ),
        (field("roles[0].scheme_id_uri"), "urn:mpeg:dash:role:2011"),
        (
            field("audio_channel_configurations[0].scheme_id_uri"),
            "urn:mpeg:mpegB:cicp:ChannelConfiguration",
        ),
        (
            field("inband_event_streams[0].scheme_id_uri"),
            "urn:mpeg:dash:event:2012",
        ),
    ] {
        assert_eq!(item.value_info().unwrap().key, ValueKey::Text(key));
        assert!(item.semantics().refs().any(|r| {
            r.spec == &media_standards::DASH_MPD_XSD_6
                && r.role == RefRole::Syntax
                && matches!(r.clause, Some("XSD DescriptorType" | "XSD EventStreamType"))
        }));
    }
    assert_eq!(
        field("id").desc.semantics.domain,
        Some(ValueDomain::Identifier)
    );
    for item in [
        field("roles[1].scheme_id_uri"),
        field("representations[0].mime_type"),
    ] {
        assert!(item.desc.semantics.values.is_some());
        assert!(item.value_info().is_none());
    }
    for item in [
        field("roles[0].value"),
        field("roles[1].value"),
        node("utc_timing[0].value"),
    ] {
        assert_eq!(item.desc.semantics.domain, Some(ValueDomain::Contextual));
        assert!(item.value_info().is_none());
    }
}

#[test]
fn xml_attribute_references_decode_typed_values_and_keep_their_source_ranges() {
    let xml = r#"<MPD profiles="p" type="st&#97;tic" minBufferTime="PT&#49;S">
      <Period start="PT&#48;S">
        <AdaptationSet id="&#55;" contentType="v&#105;deo" segmentAlignment="tr&#117;e" startWithSAP="&#49;">
          <Representation id="X" bandwidth="&#49;000000" width="&#54;40">
            <SegmentTemplate timescale="&#49;000" startNumber="&#50;" media="$Number$.m4s"
                availabilityTimeComplete="&#49;" availabilityTimeOffset="&#48;.25">
              <SegmentTimeline><S t="&#48;" d="&#49;000" r="&#45;1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let plain = parse_mpd(xml).unwrap();
    let report = Mpd::inspect_text(xml);
    assert_eq!(report.parsed.unwrap(), plain);
    assert_eq!(plain.mpd_type, MpdType::Static);
    assert_eq!(plain.min_buffer_time.as_secs_f64(), Some(1.0));
    let aset = &plain.periods[0].adaptation_sets[0];
    assert_eq!(aset.id, Some(7));
    assert_eq!(aset.content_type, Some(ContentType::Video));
    let content = report
        .tree
        .find_by_path("period[0].adaptation_sets[0].content_type")
        .unwrap();
    assert_eq!(&xml[content.span.byte_range()], "v&#105;deo");
    assert_eq!(content.value, wire_codec::SyntaxValue::Text("video".into()));
    assert_eq!(content.value_info().unwrap().key, ValueKey::Text("video"));
    assert_eq!(aset.segment_alignment, Some(true));
    assert_eq!(aset.start_with_sap, Some(1));
    let rep = &aset.representations[0];
    assert_eq!(rep.bandwidth, 1_000_000);
    assert_eq!(rep.width, Some(640));
    let template = rep.segment_template.as_ref().unwrap();
    assert_eq!(template.start_number, 2);
    assert_eq!(template.timescale, 1000);
    assert_eq!(template.availability_time_complete, Some(true));
    assert_eq!(template.availability_time_offset, Some(0.25));
    assert_eq!(template.timeline[0].r, Some(-1));
    for (path, raw) in [
        ("mpd_type", "st&#97;tic"),
        ("min_buffer_time.seconds", "PT&#49;S"),
        (
            "period[0].adaptation_sets[0].representations[0].bandwidth",
            "&#49;000000",
        ),
    ] {
        let field = report.tree.find_by_path(path).unwrap();
        assert_eq!(&xml[field.span.byte_range()], raw);
    }
    let invalid = xml.replace("&#49;000000", "&#120;000000");
    let report = Mpd::inspect_text(&invalid);
    assert!(matches!(
        report.parsed,
        Err(DashFormatError::InvalidNumber { .. })
    ));
    assert_eq!(
        &invalid[report.tree.diagnostics[0].span.byte_range()],
        "&#120;000000"
    );
}

#[test]
fn xml_cursor_keeps_raw_utf8_ranges_while_decoding_escaped_values() {
    let xml = "\u{feff}<?xml version='1.0'?><!--开头--><d:MPD xmlns:d='urn:mpeg:dash:schema:mpd:2011' profiles='x&amp;y' minBufferTime='PT1S'><d:Period id='甲&amp;乙'><BaseURL>前<![CDATA[<a>]]>&amp;&#x4E2D;</BaseURL><Extra value='a>b'><Extra/>text</Extra></d:Period></d:MPD>";
    let report = Mpd::inspect_text(xml);
    let parsed = parse_mpd(xml).unwrap();
    assert_eq!(report.parsed.unwrap(), parsed);
    assert_eq!(
        Mpd::decode_exact(bytes::Bytes::from_static(xml.as_bytes())).unwrap(),
        parsed
    );
    assert_eq!(parsed.profiles, "x&y");
    assert_eq!(parsed.periods[0].base_url.as_deref(), Some("前<a>&中"));
    for (path, expected) in [
        ("profiles", "x&amp;y"),
        ("period[0].id", "甲&amp;乙"),
        (
            "period[0]",
            &xml[xml.find("<d:Period").unwrap()..xml.find("</d:MPD>").unwrap()],
        ),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(&xml[node.span.byte_range()], expected);
    }
}

#[test]
fn xml_token_errors_in_skipped_subtrees_keep_the_same_failure_offset() {
    use wire_codec::{InspectTextReader, PlainTextReader, TextCursor};
    for bad in [
        "<a:x></b:x>",
        "<x a='1'a2='2'/>",
        "<x>&unknown;</x>",
        "<x>&#1;</x>",
        "<x><!--a--b--></x>",
        "<x><![CDATA[bad</x>",
        "<!DOCTYPE x>",
    ] {
        let xml = format!(
            "<MPD profiles='p' minBufferTime='PT1S'><Period><ext>{bad}</ext></Period></MPD>"
        );
        let mut plain = PlainTextReader::new(&xml);
        let mut inspect = InspectTextReader::new_root(Mpd::SCHEMA.root, &xml);
        let plain_err = Mpd::decode_text(&mut plain).expect_err(bad);
        let result = Mpd::decode_text(&mut inspect);
        assert_eq!(plain.current_offset(), inspect.current_offset(), "{bad}");
        let report = inspect.finish(result);
        assert_eq!(
            report.parsed.unwrap_err().to_string(),
            plain_err.to_string(),
            "{bad}"
        );
        let diag = report.tree.diagnostics.first().expect("XML error location");
        assert_eq!(
            diag.span.byte_range().start,
            plain.current_offset(),
            "{bad}"
        );
    }
}

#[test]
fn iso_duration_normalizes_negative_zero_to_positive_zero() {
    let dur = IsoDuration::try_from_secs_f64(-0.0).unwrap();
    assert!(dur.as_secs_f64().unwrap().is_sign_positive());
    assert_eq!(dur.to_string(), "PT0S");
}

#[test]
fn template_cannot_combine_duration_and_timeline_across_levels() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><SegmentTemplate timescale="1"/><AdaptationSet><Representation id="r" bandwidth="1"><SegmentTemplate startNumber="3"><SegmentTimeline><S d="2"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
    for key in ["timescale", "startNumber"] {
        let mixed = xml.replace(key, &format!(r#"duration="2" {key}"#));
        let report = Mpd::inspect_text(&mixed);
        for error in [Mpd::parse(&mixed).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(matches!(
                error,
                DashFormatError::InvalidAttribute {
                    name: "SegmentTemplate@duration",
                    byte_offset,
                    ..
                } if byte_offset == mixed.find("2")
            ));
        }
        let path = if key == "timescale" {
            "period[0].segment_template.duration"
        } else {
            "period[0].adaptation_sets[0].representations[0].segment_template.duration"
        };
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
        assert!(report.tree.find_by_path("period[0].adaptation_sets[0].representations[0].segment_template.timeline_entry[0].d").is_some());
    }
    let mut mpd = Mpd::parse(xml).unwrap();
    mpd.periods[0].segment_template.as_mut().unwrap().duration = Some(2);
    assert!(matches!(
        mpd.try_to_xml(),
        Err(DashFormatError::InvalidAttribute {
            name: "SegmentTemplate@duration",
            ..
        })
    ));
}

#[test]
fn inherited_timeline_conflict_marks_only_the_actual_duration_token() {
    use wire_codec::{BitHit, InspectTextReader, PlainTextReader, TextCursor};

    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period id="前">
      <AdaptationSet><SegmentTemplate duration="&#50;"/></AdaptationSet>
      <AdaptationSet><SegmentTemplate><SegmentTimeline><S d="2"/></SegmentTimeline></SegmentTemplate>
        <Representation id="r" bandwidth="2"><SegmentTemplate duration="&#50;"/></Representation>
      </AdaptationSet></Period></MPD>"#;
    let mut plain = PlainTextReader::new(xml);
    let mut traced = InspectTextReader::new_root(Mpd::SCHEMA.root, xml);
    let error = Mpd::decode_text(&mut plain).unwrap_err();
    let result = Mpd::decode_text(&mut traced);
    assert_eq!(plain.current_offset(), traced.current_offset());
    let report = traced.finish(result);
    for err in [error, report.parsed.unwrap_err()] {
        assert!(matches!(
            err,
            DashFormatError::InvalidAttribute { name: "SegmentTemplate@duration", byte_offset, .. }
                if byte_offset == xml.rfind("&#50;")
        ));
    }
    for path in [
        "period[0].adaptation_sets[0].segment_template.duration",
        "period[0].adaptation_sets[1].segment_template.timeline_entry[0].d",
    ] {
        assert_eq!(
            report.tree.find_by_path(path).unwrap().status,
            NodeStatus::Ok
        );
    }
    let node = report
        .tree
        .find_by_path("period[0].adaptation_sets[1].representations[0].segment_template.duration")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(&xml[node.span.byte_range()], "&#50;");
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    assert_eq!(report.tree.diagnostics[0].span, node.span);
}

#[test]
fn empty_segment_timeline_is_not_an_omitted_timing_declaration() {
    for timeline in [
        "<SegmentTimeline/>",
        "<SegmentTimeline>  </SegmentTimeline>",
        r#"<SegmentTimeline><Pattern id="1"><P d="2"/></Pattern></SegmentTimeline>"#,
    ] {
        for duration in ["", r#"duration="2""#] {
            let xml = format!(
                r#"<MPD profiles="p" minBufferTime="PT1S"><Period id="分段"><SegmentTemplate {duration}>{timeline}</SegmentTemplate></Period></MPD>"#
            );
            let report = Mpd::inspect_text(&xml);
            for error in [Mpd::parse(&xml).unwrap_err(), report.parsed.unwrap_err()] {
                assert!(matches!(
                    error,
                    DashFormatError::InvalidAttribute { name: "SegmentTimeline", byte_offset, .. }
                        if byte_offset == xml.find("SegmentTimeline")
                ));
            }
            let diagnostic = &report.tree.diagnostics[0];
            assert_eq!(&xml[diagnostic.span.byte_range()], "SegmentTimeline");
            assert_eq!(
                report.tree.get(diagnostic.node_id).unwrap().status,
                NodeStatus::Invalid
            );
        }
    }
}

#[test]
fn period_segment_template_hierarchy_inheritance_and_inspect_roundtrip() {
    use wire_codec::{InspectTextReader, PlainTextReader, TextCursor};

    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT4S">
    <SegmentTemplate timescale="90000" startNumber="10" initialization="$RepresentationID$/init.mp4" presentationTimeOffset="90000" availabilityTimeOffset="1.5" availabilityTimeComplete="false">
      <SegmentTimeline>
        <S t="90000" d="180000" r="1"/>
      </SegmentTimeline>
    </SegmentTemplate>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate media="$RepresentationID$/seg_$Number$.m4s"/>
      <Representation id="inherit_all" bandwidth="1000000"/>
      <Representation id="override_one" bandwidth="2000000">
        <SegmentTemplate timescale="1" startNumber="1">
          <SegmentTimeline>
            <S t="1" d="2" r="1"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>
"#;

    let mut plain = PlainTextReader::new(xml);
    let parsed_plain = Mpd::decode_text(&mut plain).unwrap();
    let mut inspect = InspectTextReader::new_root(Mpd::SCHEMA.root, xml);
    let res_inspect = Mpd::decode_text(&mut inspect);
    assert_eq!(plain.current_offset(), inspect.current_offset());
    let report = inspect.finish(res_inspect);
    assert!(report.is_ok(), "tree:\n{}", report.tree);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed, parsed_plain);

    let p_ts_node = report
        .tree
        .find_by_path("period[0].segment_template.timescale")
        .expect("period[0].segment_template.timescale");
    assert_eq!(&xml[p_ts_node.span.byte_range()], "90000");

    // Roundtrip XML serialization preserves omitted @timescale/@startNumber on AdaptationSet
    // vs explicit @timescale="1" / @startNumber="1" on Representation!
    let rendered = parsed.try_to_xml().unwrap();
    let reparsed = parse_mpd(&rendered).unwrap();
    assert_eq!(reparsed, parsed);

    let period = &reparsed.periods[0];
    let aset = &period.adaptation_sets[0];
    let inherited = SegmentTemplate::resolve_hierarchy(
        period.segment_template.as_ref(),
        aset.segment_template.as_ref(),
        aset.representations[0].segment_template.as_ref(),
    )
    .unwrap();
    assert_eq!(inherited.timescale, 90_000);
    assert_eq!(inherited.start_number, 10);
    assert_eq!(inherited.duration, None);
    assert_eq!(
        inherited.initialization.as_deref(),
        Some("$RepresentationID$/init.mp4")
    );
    assert_eq!(
        inherited.media.as_deref(),
        Some("$RepresentationID$/seg_$Number$.m4s")
    );
    assert_eq!(inherited.presentation_time_offset, Some(90_000));
    assert_eq!(inherited.availability_time_offset, Some(1.5));
    assert_eq!(inherited.availability_time_complete, Some(false));
    assert_eq!(inherited.timeline.len(), 1);
    assert_eq!(inherited.timeline[0].d, Some(180_000));

    let overridden = SegmentTemplate::resolve_hierarchy(
        period.segment_template.as_ref(),
        aset.segment_template.as_ref(),
        aset.representations[1].segment_template.as_ref(),
    )
    .unwrap();
    assert_eq!(overridden.timescale, 1);
    assert_eq!(overridden.start_number, 1);
    assert_eq!(overridden.duration, None);
    assert_eq!(
        overridden.initialization.as_deref(),
        Some("$RepresentationID$/init.mp4")
    );
    assert_eq!(
        overridden.media.as_deref(),
        Some("$RepresentationID$/seg_$Number$.m4s")
    );
    assert_eq!(overridden.timeline[0].d, Some(2));
}

#[test]
fn empty_or_whitespace_required_attributes_rejected_symmetrically_across_plain_and_inspect() {
    use wire_codec::{InspectTextReader, PlainTextReader, TextCursor};

    for (xml, expected_attr) in [
        (r#"<MPD profiles="" minBufferTime="PT1S"/>"#, "MPD@profiles"),
        (
            r#"<MPD profiles="   &#9; " minBufferTime="PT1S"/>"#,
            "MPD@profiles",
        ),
        (
            r#"<MPD profiles="p" minBufferTime="PT1S"><UTCTiming schemeIdUri=""/></MPD>"#,
            "UTCTiming@schemeIdUri",
        ),
        (
            r#"<MPD profiles="p" minBufferTime="PT1S"><UTCTiming schemeIdUri="  "/></MPD>"#,
            "UTCTiming@schemeIdUri",
        ),
        (
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><Role schemeIdUri="&#x9; &#xA;"/></AdaptationSet></Period></MPD>"#,
            "Role@schemeIdUri",
        ),
        (
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><Representation id="" bandwidth="100"/></AdaptationSet></Period></MPD>"#,
            "Representation@id",
        ),
        (
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><Representation id="   " bandwidth="100"/></AdaptationSet></Period></MPD>"#,
            "Representation@id",
        ),
    ] {
        let mut plain = PlainTextReader::new(xml);
        let plain_err = Mpd::decode_text(&mut plain).unwrap_err();
        let mut inspect = InspectTextReader::new_root(Mpd::SCHEMA.root, xml);
        let inspect_res = Mpd::decode_text(&mut inspect);
        assert_eq!(plain.current_offset(), inspect.current_offset(), "{xml}");
        let report = inspect.finish(inspect_res);
        let inspect_err = report.parsed.unwrap_err();
        assert_eq!(plain_err.to_string(), inspect_err.to_string(), "{xml}");
        assert!(
            matches!(
                plain_err,
                DashFormatError::InvalidAttribute { name, .. } if name == expected_attr
            ),
            "expected InvalidAttribute({expected_attr}), got {plain_err:?}"
        );
        assert!(!report.tree.diagnostics.is_empty(), "{xml}");
    }
}

#[test]
fn signed_templates_report_the_token_byte_offset_without_rendering_the_url() {
    use dash_formats::errors::TemplateError;
    use std::num::ParseIntError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let prefix = "\u{2603}\u{2606}/$$/$RepresentationID$/$Number$?sig=PRIVATE&part=";
    for (bad, code) in [
        ("$PRIVATE", "dash.template_unclosed"),
        ("$PRIVATE$", "dash.template_identifier"),
        ("$Time$", "dash.template_missing_value"),
        ("$Number%0\u{2603}$", "dash.template_format"),
        ("$Number%0PRIVATEd$", "dash.template_width"),
        ("$Number%065d$", "dash.template_width_limit"),
        (
            "$Number%09999999999999999999999999d$",
            "dash.template_width_overflow",
        ),
    ] {
        let template = format!("{prefix}{bad}");
        let error = expand_segment_template(&template, "PRIVATE", None, Some(7), None).unwrap_err();
        assert!(matches!(error, DashFormatError::InvalidTemplate(_)));
        assert!(find_source::<TemplateError>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), code);
        assert!(!report.truncated());
        assert!(
            report
                .to_string()
                .contains(&format!("byte_offset={}", prefix.len()))
        );
        assert_eq!(
            find_source::<ParseIntError>(&error).is_some(),
            code == "dash.template_width_overflow"
        );
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
    }
}

#[test]
fn malformed_mpd_diagnostics_do_not_echo_xml_values_or_unknown_names() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport};

    for text in [
        "<PRIVATE/>",
        "<MPD type='PRIVATE'/>",
        "<MPD minBufferTime='PTPRIVATES'/>",
        "<MPD profiles='p' minBufferTime='PT1S'><Period></PRIVATE></MPD>",
        "<MPD profiles='https://x/?sig=PRIVATE&amp;&PRIVATE;'/>",
        "<MPD profiles='p' minBufferTime='PT1S'><Period><AdaptationSet audioSamplingRate='48000 44100 PRIVATE'/></Period></MPD>",
        "<MPD profiles='p' minBufferTime='PT1S'><Period><SegmentTemplate availabilityTimeComplete='PRIVATE'/></Period></MPD>",
        "<MPD profiles='p' minBufferTime='PT1S'><Period><SegmentTemplate availabilityTimeOffset='PRIVATE'/></Period></MPD>",
    ] {
        let plain = parse_mpd(text).unwrap_err();
        let inspected = Mpd::inspect_text(text);
        let error = inspected.parsed.unwrap_err();
        let plain_report =
            DiagnosticReport::capture(&plain).with_fallback(plain.diagnostic().unwrap());
        let report = DiagnosticReport::capture(&error).with_fallback(error.diagnostic().unwrap());
        assert_eq!(plain_report.code(), report.code());
        assert!(!report.truncated(), "{report}");
        assert!(!inspected.tree.diagnostics.is_empty(), "{text}");
        assert!(report.to_string().contains("byte_offset="), "{report}");
        let rendered = format!(
            "{plain} {plain:?} {plain_report} {error} {error:?} {report} {:?}",
            inspected.tree.diagnostics
        );
        assert!(!rendered.contains("PRIVATE"), "{rendered}");
    }
}

#[test]
fn numeric_diagnostics_point_at_raw_xml_before_entity_expansion() {
    use std::num::{IntErrorKind, ParseIntError};
    use yams_diagnostics::{Diagnostic, Value, find_source};

    let token = "&#57;999999999999999999999999";
    let xml = format!(
        "<MPD profiles='\u{2603}' minBufferTime='PT1S'><Period><AdaptationSet><Representation id='v' bandwidth='{token}'/></AdaptationSet></Period></MPD>"
    );
    let inspected = Mpd::inspect_text(&xml);
    let offset = xml.find(token).unwrap();
    for error in [parse_mpd(&xml).unwrap_err(), inspected.parsed.unwrap_err()] {
        assert_eq!(
            find_source::<ParseIntError>(&error).unwrap().kind(),
            &IntErrorKind::PosOverflow
        );
        let reason = error.diagnostic().unwrap();
        assert_eq!(reason.code(), "dash.invalid_number");
        assert!(
            reason
                .fields()
                .iter()
                .any(|f| f.key == "byte_offset" && f.value == Value::from(offset))
        );
    }
    let field = inspected
        .tree
        .find_by_path("period[0].adaptation_sets[0].representations[0].bandwidth")
        .unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.byte_range(), offset..offset + token.len());
}

#[test]
fn service_description_id_is_numeric_and_required_in_the_sixth_edition() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><ServiceDescription id="4294967295"/><Period/></MPD>"#;
    let report = Mpd::inspect_text(xml);
    let mpd = report.parsed.unwrap();
    assert_eq!(mpd, Mpd::parse(xml).unwrap());
    let id = report
        .tree
        .find_by_path("service_description[0].id")
        .unwrap();
    assert_eq!(id.value, wire_codec::SyntaxValue::UInt(u32::MAX.into()));
    assert_eq!(&xml[id.span.byte_range()], "4294967295");
    assert!(
        mpd.try_to_xml()
            .unwrap()
            .contains(r#"<ServiceDescription id="4294967295"/>"#)
    );
    let missing = xml.replace(r#" id="4294967295""#, "");
    for error in [
        Mpd::parse(&missing).unwrap_err(),
        Mpd::inspect_text(&missing).parsed.unwrap_err(),
    ] {
        assert!(matches!(
            error,
            DashFormatError::MissingAttribute {
                element: "ServiceDescription",
                name: "id"
            }
        ));
    }
    for value in ["ll-dash", "-1", "4294967296"] {
        let bad = xml.replace("4294967295", value);
        let report = Mpd::inspect_text(&bad);
        for error in [report.parsed.unwrap_err(), Mpd::parse(&bad).unwrap_err()] {
            assert!(
                matches!(error, DashFormatError::InvalidNumber { context: "ServiceDescription@id", byte_offset, .. } if byte_offset == bad.find(value))
            );
        }
        let id = report
            .tree
            .find_by_path("service_description[0].id")
            .unwrap();
        assert_eq!(id.status, NodeStatus::Invalid);
        assert_eq!(&bad[id.span.byte_range()], value);
    }
}

#[test]
fn service_names_are_resolved_in_their_xml_namespace() {
    let input = r#"<d:MPD xmlns:d="urn:mpeg:dash:schema:mpd:2011" xmlns:x="urn:test:other" profiles="p" minBufferTime="PT1S">
  <d:ServiceDescription id="7">
    <d:Latency target="800"/>
    <x:Latency referenceId="special"/>
    <Latency xmlns="urn:test:other" target="invalid"/>
    <d:Latency xmlns:d="urn:test:other" target="invalid"/>
  </d:ServiceDescription>
  <d:Period><d:ServiceDescription id="8"><d:Latency target="1800"/></d:ServiceDescription></d:Period>
  <x:ServiceDescription value="x"/>
</d:MPD>"#;
    let report = Mpd::inspect_text(input);
    let parsed = parse_mpd(input).unwrap();
    assert_eq!(report.parsed.unwrap(), parsed);
    assert_eq!(parsed.service_descriptions.len(), 1);
    assert_eq!(parsed.service_descriptions[0].latencies.len(), 1);
    for (path, expected) in [
        ("service_description[0].latency[0].target_ms", "800"),
        (
            "service_description[0].unknown_element[0]",
            r#"<x:Latency referenceId="special"/>"#,
        ),
        (
            "service_description[0].unknown_element[1]",
            r#"<Latency xmlns="urn:test:other" target="invalid"/>"#,
        ),
        (
            "service_description[0].unknown_element[2]",
            r#"<d:Latency xmlns:d="urn:test:other" target="invalid"/>"#,
        ),
        (
            "period[0].service_description[0].latency[0].target_ms",
            "1800",
        ),
        ("unknown_element[0]", r#"<x:ServiceDescription value="x"/>"#),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(&input[node.span.byte_range()], expected);
        assert_eq!(node.status, NodeStatus::Ok);
    }
    let foreign = r#"<MPD xmlns="urn:foreign" profiles="p" minBufferTime="PT1S"/>"#;
    assert!(matches!(
        parse_mpd(foreign),
        Err(DashFormatError::UnexpectedTag { .. })
    ));
}

#[test]
fn period_service_descriptions_keep_scope_and_share_the_document_id_space() {
    let input = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" profiles="p" minBufferTime="PT1S">
  <ServiceDescription id="7"><Scope schemeIdUri="urn:test:player" value="a&amp;b"/><Latency target="800"/></ServiceDescription>
  <Period id="p0"><SegmentTemplate duration="2"/><ServiceDescription id="8"><Scope schemeIdUri="urn:test:player" value="a&amp;b"/><Latency target="1800"/></ServiceDescription><AdaptationSet/></Period>
  <Period id="p1"><ServiceDescription id="9"/></Period>
</MPD>"#;
    let parsed = parse_mpd(input).unwrap();
    let output = parsed.try_to_xml().unwrap();
    assert_eq!(output.matches("<ServiceDescription ").count(), 3);
    assert_eq!(
        output
            .matches(r#"<Scope schemeIdUri="urn:test:player" value="a&amp;b"/>"#)
            .count(),
        2
    );
    assert!(output.find("<SegmentTemplate").unwrap() < output.find(r#"id="8""#).unwrap());
    assert!(output.find(r#"target="1800""#).unwrap() < output.find("<AdaptationSet").unwrap());
    assert_eq!(Mpd::inspect_text(&output).parsed.unwrap(), parsed);

    for (old_id, new_id, period) in [("8", "007", 0), ("9", "008", 1)] {
        let bad = input.replace(&format!("id=\"{old_id}\""), &format!("id=\"{new_id}\""));
        let report = Mpd::inspect_text(&bad);
        for error in [parse_mpd(&bad).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(
                matches!(error, DashFormatError::InvalidAttribute { name:"ServiceDescription@id", byte_offset, .. } if byte_offset==bad.find(new_id))
            );
        }
        let node = report
            .tree
            .find_by_path(&format!("period[{period}].service_description[0].id"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(&bad[node.span.byte_range()], new_id);
    }
    let missing = input.replace(r#"<ServiceDescription id="9"/>"#, "<ServiceDescription/>");
    assert!(matches!(
        parse_mpd(&missing),
        Err(DashFormatError::MissingAttribute {
            element: "ServiceDescription",
            name: "id"
        })
    ));
    let mut duplicate = parsed.clone();
    duplicate.periods[1].service_descriptions[0].id = 8;
    assert!(matches!(
        duplicate.try_to_xml(),
        Err(DashFormatError::InvalidAttribute {
            name: "ServiceDescription@id",
            byte_offset: None,
            ..
        })
    ));
}

#[test]
fn period_service_scope_preserves_raw_and_decoded_descriptor_attributes() {
    let input = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><ServiceDescription id="5"><Scope schemeIdUri="urn:player" value="a&amp;b" id="scope1"/><Scope schemeIdUri="urn:other"/></ServiceDescription></Period></MPD>"#;
    let report = Mpd::inspect_text(input);
    let mut parsed = parse_mpd(input).unwrap();
    assert_eq!(report.parsed.unwrap(), parsed);
    let scopes = &parsed.periods[0].service_descriptions[0].scopes;
    assert_eq!(scopes.len(), 2);
    assert_eq!(scopes[0].value.as_deref(), Some("a&b"));
    assert_eq!(scopes[0].id.as_deref(), Some("scope1"));
    assert_eq!(scopes[1].scheme_id_uri, "urn:other");
    assert_eq!(scopes[1].value, None);
    assert_eq!(parse_mpd(&parsed.try_to_xml().unwrap()).unwrap(), parsed);
    let node = report
        .tree
        .find_by_path("period[0].service_description[0].scope[0].value")
        .unwrap();
    assert_eq!(&input[node.span.byte_range()], "a&amp;b");
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        wire_codec::BitHit::Node(node.id)
    );
    assert_eq!(node.status, NodeStatus::Ok);
    let missing = input.replace(r#" schemeIdUri="urn:player""#, "");
    assert!(matches!(
        parse_mpd(&missing),
        Err(DashFormatError::MissingAttribute {
            element: "Scope",
            name: "schemeIdUri"
        })
    ));
    parsed.periods[0].service_descriptions[0].scopes[0]
        .scheme_id_uri
        .clear();
    assert!(matches!(
        parsed.try_to_xml(),
        Err(DashFormatError::InvalidAttribute {
            name: "Scope@schemeIdUri",
            byte_offset: None,
            ..
        })
    ));
}

#[test]
fn service_scope_whitespace_survives_xml_attribute_normalization() {
    for (reference, ch) in [("&#x9;", '\t'), ("&#xD;", '\r'), ("&#xA;", '\n')] {
        let xml = format!(
            "<MPD profiles='p' minBufferTime='PT1S'>
              <ServiceDescription id='1'><Scope schemeIdUri='urn:test' value='a b'/></ServiceDescription>
              <Period><ServiceDescription id='2'><Scope schemeIdUri='urn:test' value='a{reference}b'/></ServiceDescription></Period>
            </MPD>"
        );
        let mpd = Mpd::parse(&xml).unwrap();
        assert_eq!(
            mpd.service_descriptions[0].scopes[0].value.as_deref(),
            Some("a b")
        );
        assert_eq!(
            mpd.periods[0].service_descriptions[0].scopes[0].value,
            Some(format!("a{ch}b"))
        );
        let rendered = mpd.try_to_xml().unwrap();
        // Check the wire bytes independently of the MPD parser: a literal tab,
        // CR or LF is normalized to a space by an XML 1.0 reader.
        assert_eq!(rendered.matches(r#"value="a b""#).count(), 1);
        assert!(
            rendered.contains(&format!(r#"value="a{reference}b""#)),
            "{rendered}"
        );
        let mut encoded = bytes::BytesMut::new();
        mpd.encode(&mut ByteWriter::new(&mut encoded)).unwrap();
        assert_eq!(encoded.as_ref(), rendered.as_bytes());
        let report = Mpd::inspect_text(&rendered);
        assert_eq!(report.parsed.unwrap(), mpd);
        let node = report
            .tree
            .find_by_path("period[0].service_description[0].scope[0].value")
            .unwrap();
        assert_eq!(&rendered[node.span.byte_range()], format!("a{reference}b"));
    }
}

#[test]
fn service_ids_are_unique_and_all_latency_targets_survive_roundtrip() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><ServiceDescription id="7"><Latency referenceId="5" min="150" target="200"/><Latency referenceId="6" target="800" max="900"/></ServiceDescription><ServiceDescription id="8"/><Period/></MPD>"#;
    let report = Mpd::inspect_text(xml);
    let mut mpd = report.parsed.unwrap();
    assert_eq!(mpd, Mpd::parse(xml).unwrap());
    assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
    let targets = &mpd.service_descriptions[0].latencies;
    assert_eq!(targets.len(), 2);
    assert_eq!(
        (targets[0].reference_id, targets[0].target_ms),
        (Some(5), Some(200))
    );
    assert_eq!(
        (targets[1].reference_id, targets[1].target_ms),
        (Some(6), Some(800))
    );
    for (path, value) in [
        ("latency[0].target_ms", 200),
        ("latency[1].reference_id", 6),
        ("latency[1].target_ms", 800),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("service_description[0].{path}"))
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], value.to_string());
        assert_eq!(node.value, wire_codec::SyntaxValue::UInt(value));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            wire_codec::BitHit::Node(node.id)
        );
    }

    let duplicate = xml.replace(r#"id="8""#, r#"id="007""#);
    let report = Mpd::inspect_text(&duplicate);
    for error in [
        report.parsed.unwrap_err(),
        Mpd::parse(&duplicate).unwrap_err(),
    ] {
        assert!(matches!(error, DashFormatError::InvalidAttribute {
            name: "ServiceDescription@id", byte_offset, ..
        } if byte_offset == duplicate.find("007")));
    }
    let node = report
        .tree
        .find_by_path("service_description[1].id")
        .unwrap();
    assert_eq!(&duplicate[node.span.byte_range()], "007");
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.value, wire_codec::SyntaxValue::UInt(7));
    mpd.service_descriptions[1].id = 7;
    assert!(matches!(
        mpd.try_to_xml(),
        Err(DashFormatError::InvalidAttribute {
            name: "ServiceDescription@id",
            ..
        })
    ));
}

#[test]
fn advanced_timing_is_not_scheduled_as_sequential_constant_duration_segments() {
    use wire_codec::RefRole;
    for (attributes, name, path, value) in [
        (r#"p="7""#, "S@p", "p", "7"),
        (r#"p="7" pE="0""#, "S@p", "pE", "0"),
        (r#"ssp="7""#, "S@ssp", "ssp", "7"),
        (r#"d="50" k="2""#, "S@k", "k", "2"),
        (r#"d="50" n="4294967296""#, "S@n", "n", "4294967296"),
    ] {
        let xml = format!(
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><SegmentTemplate><SegmentTimeline><Pattern id="7"><P d="50"/><P d="51"/></Pattern><S t="0" {attributes}/></SegmentTimeline></SegmentTemplate></Period></MPD>"#
        );
        let report = Mpd::inspect_text(&xml);
        let mpd = report.parsed.unwrap();
        assert_eq!(mpd, Mpd::parse(&xml).unwrap());
        assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
        let template = mpd.periods[0].segment_template.as_ref().unwrap();
        let attr = format!("{}=\"", name.strip_prefix("S@").unwrap());
        let position = xml.rfind(&attr).unwrap() + attr.len();
        assert!(matches!(
            template.validate_sequential_timing(),
            Err(DashFormatError::UnsupportedTimelineAttribute { name: actual, byte_offset })
                if actual == name && byte_offset == Some(position)
        ));
        let node = report
            .tree
            .find_by_path(&format!(
                "period[0].segment_template.timeline_entry[0].{path}"
            ))
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], value);
        assert_eq!(node.status, NodeStatus::Ok);
        assert_eq!(
            node.value,
            wire_codec::SyntaxValue::UInt(value.parse().unwrap())
        );
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            wire_codec::BitHit::Node(node.id)
        );
        assert!(report.tree.diagnostics.is_empty());
        let run = report
            .tree
            .find_by_path("period[0].segment_template.patterns[0].runs[1].d")
            .unwrap();
        assert_eq!(run.value, wire_codec::SyntaxValue::UInt(51));
        assert_eq!(&xml[run.span.byte_range()], "51");
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::DASH_MPD_XSD_6 && r.role == RefRole::Syntax)
        );
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::ISO_23009_1_2026
                    && r.role == RefRole::Semantics
                    && r.clause == Some("5.3.9.6.3"))
        );
    }
}

#[test]
fn end_sub_number_requires_explicit_effective_k_and_no_timeline() {
    let timeline = "<SegmentTimeline><S d='1' k='2'/></SegmentTimeline>";
    let end = "endSubNumber='&#48;'";
    for (period_attrs, period_body, set_attrs, set_body, path) in [
        (end, "", "", "", "segment_template.endSubNumber"),
        (end, "", "k='2'", timeline, "segment_template.endSubNumber"),
        (
            "k='2'",
            "",
            end,
            timeline,
            "adaptation_sets[0].segment_template.endSubNumber",
        ),
        (
            "k='2'",
            timeline,
            end,
            "",
            "adaptation_sets[0].segment_template.endSubNumber",
        ),
    ] {
        let xml = format!(
            "<MPD profiles='p' minBufferTime='PT1S'><Period id='分段'>
            <SegmentTemplate {period_attrs}>{period_body}</SegmentTemplate>
            <AdaptationSet><SegmentTemplate {set_attrs}>{set_body}</SegmentTemplate></AdaptationSet>
            </Period></MPD>"
        );
        assert_invalid_timing(&xml, path, "SegmentTemplate@endSubNumber", "&#48;");
    }
    // A partial default at Period level is completed by each concrete representation.
    let xml = "<MPD profiles='p' minBufferTime='PT1S'><Period><SegmentTemplate duration='2' endSubNumber='0'/>
      <AdaptationSet><Representation id='a' bandwidth='1'><SegmentTemplate k='1'/></Representation>
      <Representation id='b' bandwidth='2'><SegmentTemplate k='2'/></Representation></AdaptationSet>
      </Period></MPD>";
    let mut mpd = Mpd::parse(xml).unwrap();
    assert_eq!(Mpd::inspect_text(xml).parsed.unwrap(), mpd);
    assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
    let missing = xml.replace(" k='2'", "");
    assert_invalid_timing(
        &missing,
        "segment_template.endSubNumber",
        "SegmentTemplate@endSubNumber",
        "0",
    );
    mpd.periods[0].adaptation_sets[0].representations[1]
        .segment_template
        .as_mut()
        .unwrap()
        .k = None;
    assert_invalid_timing_model(&mpd, "SegmentTemplate@endSubNumber");
    let template = mpd.periods[0].segment_template.as_mut().unwrap();
    template.duration = None;
    template.k = Some(2);
    template.timeline.push(SegmentTimelineEntry {
        d: Some(1),
        ..Default::default()
    });
    assert_invalid_timing_model(&mpd, "SegmentTemplate@endSubNumber");
}

fn assert_invalid_timing(xml: &str, path: &str, name: &str, raw: &str) {
    let report = Mpd::inspect_text(xml);
    let node = report
        .tree
        .find_by_path(&format!("period[0].{path}"))
        .unwrap();
    assert_eq!(&xml[node.span.byte_range()], raw);
    for error in [Mpd::parse(xml).unwrap_err(), report.parsed.unwrap_err()] {
        assert!(
            matches!(
                error,
                DashFormatError::InvalidAttribute { name: field, byte_offset, .. }
                    if field == name && byte_offset == Some(node.span.byte_range().start)
            ),
            "{error:?} on {xml}"
        );
    }
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        wire_codec::BitHit::Node(node.id)
    );
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    assert_eq!(report.tree.diagnostics[0].span, node.span);
}

fn assert_invalid_timing_model(mpd: &Mpd, name: &str) {
    let mut out = bytes::BytesMut::from(&b"prefix"[..]);
    for error in [
        mpd.validate().unwrap_err(),
        mpd.try_to_xml().unwrap_err(),
        mpd.encode(&mut ByteWriter::new(&mut out)).unwrap_err(),
    ] {
        assert!(
            matches!(
                error, DashFormatError::InvalidAttribute { name: field, .. } if field == name
            ),
            "{error:?}"
        );
    }
    assert_eq!(out.as_ref(), b"prefix");
}

#[test]
fn pattern_declarations_cannot_retroactively_change_a_reference() {
    let parent = "<SegmentTemplate><SegmentTimeline><Pattern id='7'><P d='1'/></Pattern><S p='7'/></SegmentTimeline></SegmentTemplate>";
    let local = "<SegmentTemplate><SegmentTimeline><S p='7'/></SegmentTimeline></SegmentTemplate>";
    for (prefix, invalid, suffix) in [
        (String::new(), "SegmentTemplate", local.to_owned()),
        (
            "<AdaptationSet><SegmentTemplate><SegmentTimeline><S p='7'/>".into(),
            "Pattern",
            "<Pattern id='7'><P d='2'/></Pattern></SegmentTimeline></SegmentTemplate></AdaptationSet>".into(),
        ),
        (
            format!("<AdaptationSet><Representation id='r' bandwidth='1'>{local}</Representation>"),
            "SegmentTemplate",
            format!("{parent}</AdaptationSet>"),
        ),
    ] {
        let before = format!("<MPD profiles='p' minBufferTime='PT1S'><Period>{parent}{prefix}");
        let xml = format!("{before}{suffix}</Period></MPD>");
        let report = Mpd::inspect_text(&xml);
        for err in [Mpd::parse(&xml).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(matches!(err, DashFormatError::InvalidAttribute { name, byte_offset, .. }
                if name == invalid && byte_offset == Some(before.len() + 1)));
        }
        let diag = &report.tree.diagnostics[0];
        assert_eq!(&xml[diag.span.byte_range()], invalid);
        assert_eq!(report.tree.get(diag.node_id).unwrap().status, NodeStatus::Invalid);
    }
}

#[test]
fn pattern_references_use_only_local_and_ancestor_timelines_without_narrowing_ids() {
    let xml = "<MPD profiles='p' minBufferTime='PT1S'><Period id='一'>
      <SegmentTemplate><SegmentTimeline><Pattern id='0'><P d='2'/></Pattern><S p='0'/></SegmentTimeline></SegmentTemplate>
      <AdaptationSet><SegmentTemplate><SegmentTimeline>
        <Pattern id='4294967295'><P d='3'/></Pattern><Pattern id='4294967296'><P d='4'/></Pattern><S d='1'/>
      </SegmentTimeline></SegmentTemplate>
      <Representation id='a' bandwidth='1'><SegmentTemplate><SegmentTimeline>
        <Pattern id='7'><P d='2'/></Pattern><S p='7'/><S p='0'/><S p='4294967295'/>
      </SegmentTimeline></SegmentTemplate></Representation>
      <Representation id='b' bandwidth='2'><SegmentTemplate><SegmentTimeline>
        <Pattern id='7'><P d='3'/></Pattern><S p='7'/>
      </SegmentTimeline></SegmentTemplate></Representation></AdaptationSet>
      <AdaptationSet><Representation id='plain' bandwidth='4'><SegmentTemplate><SegmentTimeline><S d='3'/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet>
      </Period></MPD>";
    let mut mpd = Mpd::parse(xml).unwrap();
    let report = Mpd::inspect_text(xml);
    assert!(report.tree.diagnostics.is_empty());
    assert_eq!(report.parsed.unwrap(), mpd);
    assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
    let path = "adaptation_sets[0].representations[0].segment_template.timeline_entry[2].p";
    let bad = xml.replace("p='4294967295'", "p='&#56;'");
    assert_invalid_timing(&bad, path, "S@p", "&#56;");
    let ambiguous = xml.replace("id='4294967296'", "id='0'");
    // The ancestor's own S@p cannot see the child declaration. Duplicate
    // identifiers across levels are legal if no reference sees both.
    let unambiguous = ambiguous.replace("<S p='7'/><S p='0'/>", "<S p='7'/>");
    let valid = Mpd::parse(&unambiguous).unwrap();
    assert_eq!(Mpd::parse(&valid.try_to_xml().unwrap()).unwrap(), valid);
    assert_invalid_timing(
        &ambiguous,
        "adaptation_sets[0].representations[0].segment_template.timeline_entry[1].p",
        "S@p",
        "0",
    );
    let sibling = xml.replace("<Pattern id='7'><P d='3'/></Pattern>", "");
    assert_invalid_timing(
        &sibling,
        "adaptation_sets[0].representations[1].segment_template.timeline_entry[0].p",
        "S@p",
        "7",
    );
    let descendant = xml.replacen("<S p='0'/>", "<S p='7'/>", 1);
    assert_invalid_timing(
        &descendant,
        "segment_template.timeline_entry[0].p",
        "S@p",
        "7",
    );
    let duplicate = xml.replace("id='4294967296'", "id='04294967295'");
    assert_invalid_timing(
        &duplicate,
        "adaptation_sets[0].segment_template.patterns[1].id",
        "Pattern@id",
        "04294967295",
    );

    for (id, invalid) in [(0, "S@p"), (u64::from(u32::MAX), "Pattern@id")] {
        let mut duplicate_model = mpd.clone();
        duplicate_model.periods[0].adaptation_sets[0]
            .segment_template
            .as_mut()
            .unwrap()
            .patterns[1]
            .id = id;
        assert_invalid_timing_model(&duplicate_model, invalid);
    }
    mpd.periods[0].adaptation_sets[0].representations[0]
        .segment_template
        .as_mut()
        .unwrap()
        .timeline[2]
        .p = Some(8);
    assert_invalid_timing_model(&mpd, "S@p");
}

#[test]
fn fixed_sequence_attributes_keep_source_tokens_and_inherit_independently() {
    use wire_codec::{BitHit, SyntaxValue};

    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period id="分段">
      <SegmentTemplate duration="2" k="4294967298" endNumber="18446744073709551615"/>
      <AdaptationSet><SegmentTemplate endSubNumber="429496729&#55;"/>
        <Representation id="r" bandwidth="2"><SegmentTemplate media="$Number$-$SubNumber$.m4s"/></Representation>
      </AdaptationSet></Period></MPD>"#;
    let report = Mpd::inspect_text(xml);
    let mpd = report.parsed.unwrap();
    assert_eq!(Mpd::parse(xml).unwrap(), mpd);
    assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
    let period = &mpd.periods[0];
    let set = &period.adaptation_sets[0];
    let template = SegmentTemplate::resolve_hierarchy(
        period.segment_template.as_ref(),
        set.segment_template.as_ref(),
        set.representations[0].segment_template.as_ref(),
    )
    .unwrap();
    assert_eq!(template.k, Some(4_294_967_298));
    assert_eq!(template.end_number, Some(u64::MAX));
    assert_eq!(template.end_sub_number, Some(4_294_967_297));
    assert!(matches!(
        template.validate_sequential_timing(),
        Err(DashFormatError::UnsupportedTimelineAttribute {
            name: "SegmentTemplate@k", byte_offset,
        }) if byte_offset == xml.find("4294967298")
    ));
    for (path, raw, value) in [
        ("segment_template.k", "4294967298", 4_294_967_298),
        (
            "segment_template.endNumber",
            "18446744073709551615",
            u64::MAX,
        ),
        (
            "adaptation_sets[0].segment_template.endSubNumber",
            "429496729&#55;",
            4_294_967_297,
        ),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("period[0].{path}"))
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], raw);
        assert_eq!(node.value, SyntaxValue::UInt(value));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
}

#[test]
fn timeline_extensions_do_not_shadow_standard_entries_or_patterns() {
    let xml = r#"<MPD xmlns:d="urn:mpeg:dash:schema:mpd:2011" xmlns:x="urn:other" profiles="p" minBufferTime="PT1S">
      <Period><SegmentTemplate x:k="2"><x:SegmentTimeline/><d:SegmentTimeline>
        <x:Pattern/><d:Pattern id="7"><x:P/><d:P d="1" r="1" k="2"/></d:Pattern>
        <x:S d="2" k="2"/><d:S p="7" pE="0"/>
      </d:SegmentTimeline></SegmentTemplate></Period></MPD>"#;
    let report = Mpd::inspect_text(xml);
    let mpd = report.parsed.unwrap();
    assert_eq!(Mpd::parse(xml).unwrap(), mpd);
    let template = mpd.periods[0].segment_template.as_ref().unwrap();
    assert_eq!(template.k, None);
    assert_eq!(template.patterns.len(), 1);
    assert_eq!(template.patterns[0].runs.len(), 1);
    assert_eq!(template.patterns[0].runs[0].k, Some(2));
    assert_eq!(template.timeline.len(), 1);
    assert_eq!(template.timeline[0].p, Some(7));
    assert_eq!(template.timeline[0].d, None);
    for (path, raw) in [
        ("unknown_element[0]", "<x:SegmentTimeline/>"),
        ("unknown_element[1]", "<x:Pattern/>"),
        ("patterns[0].unknown_element[0]", "<x:P/>"),
        ("patterns[0].runs[0].k", "2"),
        ("timeline_entry[0].p", "7"),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("period[0].segment_template.{path}"))
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], raw);
    }
}

#[test]
fn malformed_sequence_fields_fail_on_their_own_values() {
    for (element, name, path) in [
        (r#"<S d="2" pE="0"/>"#, "S@pE", "timeline_entry[0].pE"),
        (r#"<S d="2" p="7"/>"#, "S@p", "timeline_entry[0].p"),
        (r#"<S p="4294967296"/>"#, "S@p", "timeline_entry[0].p"),
        (r#"<S d="2" k="0"/>"#, "S@k", "timeline_entry[0].k"),
        (r#"<S d="2" k="4294967296"/>"#, "S@k", "timeline_entry[0].k"),
        (
            r#"<Pattern id="7"><P d="2" k="0"/></Pattern><S p="7"/>"#,
            "P@k",
            "patterns[0].runs[0].k",
        ),
    ] {
        let xml = format!(
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><SegmentTemplate><SegmentTimeline>{element}</SegmentTimeline></SegmentTemplate></Period></MPD>"#
        );
        let report = Mpd::inspect_text(&xml);
        let node = report
            .tree
            .find_by_path(&format!("period[0].segment_template.{path}"))
            .unwrap();
        for err in [Mpd::parse(&xml).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(matches!(
                err,
                DashFormatError::InvalidAttribute { name: field, byte_offset, .. }
                | DashFormatError::InvalidNumber { context: field, byte_offset, .. }
                    if field == name && byte_offset == Some(node.span.byte_range().start)
            ));
        }
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
    }
}

#[test]
fn final_segment_number_is_not_ignored_and_unit_sequences_keep_plain_timing() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><SegmentTemplate endNumber="4294967296"><SegmentTimeline><S t="0" d="2" k="1"/></SegmentTimeline></SegmentTemplate></Period></MPD>"#;
    let report = Mpd::inspect_text(xml);
    let mpd = report.parsed.unwrap();
    assert_eq!(mpd, Mpd::parse(xml).unwrap());
    assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
    let template = mpd.periods[0].segment_template.as_ref().unwrap();
    assert!(matches!(
        template.validate_sequential_timing(),
        Err(DashFormatError::UnsupportedTimelineAttribute {
            name: "SegmentTemplate@endNumber", byte_offset,
        }) if byte_offset == xml.find("4294967296")
    ));
    let node = report
        .tree
        .find_by_path("period[0].segment_template.endNumber")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Ok);
    assert_eq!(&xml[node.span.byte_range()], "4294967296");
    let xml = xml.replace(r#" endNumber="4294967296""#, "");
    let report = Mpd::inspect_text(&xml);
    report.parsed.as_ref().unwrap().periods[0]
        .segment_template
        .as_ref()
        .unwrap()
        .validate_sequential_timing()
        .unwrap();
    assert_eq!(report.parsed.unwrap(), Mpd::parse(&xml).unwrap());
    let node = report
        .tree
        .find_by_path("period[0].segment_template.timeline_entry[0].k")
        .unwrap();
    assert_eq!(node.value, wire_codec::SyntaxValue::UInt(1));
}

#[test]
fn segment_numbers_and_timeline_ticks_keep_their_full_unsigned_long_range() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><SegmentTemplate timescale="4294967295" startNumber="4294967296" presentationTimeOffset="4294967297"><SegmentTimeline><S t="4294967298" d="4294967299"/></SegmentTimeline></SegmentTemplate></Period></MPD>"#;
    let report = Mpd::inspect_text(xml);
    let mpd = report.parsed.unwrap();
    assert_eq!(mpd, Mpd::parse(xml).unwrap());
    assert_eq!(Mpd::parse(&mpd.try_to_xml().unwrap()).unwrap(), mpd);
    for (path, value) in [
        ("timescale", 4_294_967_295u64),
        ("start_number", 4_294_967_296),
        ("presentation_time_offset", 4_294_967_297),
        ("timeline_entry[0].t", 4_294_967_298),
        ("timeline_entry[0].d", 4_294_967_299),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("period[0].segment_template.{path}"))
            .unwrap();
        assert_eq!(node.value, wire_codec::SyntaxValue::UInt(value));
        assert_eq!(&xml[node.span.byte_range()], value.to_string());
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            wire_codec::BitHit::Node(node.id)
        );
    }
}

#[test]
fn representation_ids_reject_embedded_whitespace_after_entity_expansion() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><Representation id="main" bandwidth="1"/></AdaptationSet></Period></MPD>"#;
    let mut mpd = Mpd::parse(xml).unwrap();
    for (raw, value) in [
        ("a b", "a b"),
        ("a&#9;b", "a\tb"),
        ("a&#x2003;b", "a\u{2003}b"),
    ] {
        let bad = xml.replace("main", raw);
        let report = Mpd::inspect_text(&bad);
        for err in [Mpd::parse(&bad).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(matches!(err, DashFormatError::InvalidAttribute {
                name: "Representation@id", byte_offset, ..
            } if byte_offset == bad.find(raw)));
        }
        let field = report
            .tree
            .find_by_path("period[0].adaptation_sets[0].representations[0].id")
            .unwrap();
        assert_eq!(&bad[field.span.byte_range()], raw);
        assert_eq!(field.status, NodeStatus::Invalid);
        mpd.periods[0].adaptation_sets[0].representations[0].id = value.into();
        assert!(matches!(
            mpd.try_to_xml(),
            Err(DashFormatError::InvalidAttribute {
                name: "Representation@id",
                ..
            })
        ));
    }
}

#[test]
fn checked_numbers_keep_the_original_xml_span_and_only_complete_values() {
    use wire_codec::SyntaxValue;
    for (element, path, token, raw) in [
        (
            "AdaptationSet startWithSAP",
            "adaptation_sets[0].start_with_sap",
            "&#55;",
            Some(7),
        ),
        (
            "AdaptationSet startWithSAP",
            "adaptation_sets[0].start_with_sap",
            "256",
            None,
        ),
        (
            "AdaptationSet startWithSAP",
            "adaptation_sets[0].start_with_sap",
            "PRIVATE",
            None,
        ),
        (
            "AdaptationSet startWithSAP",
            "adaptation_sets[0].start_with_sap",
            "",
            None,
        ),
        (
            "AdaptationSet audioSamplingRate",
            "adaptation_sets[0].audio_sampling_rate",
            "00",
            Some(0),
        ),
        (
            "SegmentTemplate timescale",
            "segment_template.timescale",
            " 0 ",
            Some(0),
        ),
        ("SegmentTemplate k", "segment_template.k", "0", Some(0)),
    ] {
        let xml = format!(
            r#"<MPD profiles="p" minBufferTime="PT1S"><Period><{element}="{token}"/></Period></MPD>"#
        );
        let report = Mpd::inspect_text(&xml);
        let error = Mpd::parse(&xml).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        let node = report
            .tree
            .find_by_path(&format!("period[0].{path}"))
            .unwrap();
        assert_eq!(&xml[node.span.byte_range()], token);
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
        assert!(!report.tree.diagnostics[0].message.contains("PRIVATE"));
        match raw {
            Some(n) => assert_eq!(node.value, SyntaxValue::UInt(n)),
            None => assert_eq!(node.value, SyntaxValue::Text(token.into())),
        }
    }
}

#[test]
fn start_with_sap_uses_the_schema_range_on_input_and_output() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet startWithSAP="6"/></Period></MPD>"#;
    for value in 0..=6 {
        let valid = xml.replace('6', &value.to_string());
        let mpd = Mpd::parse(&valid).unwrap();
        assert_eq!(
            mpd.periods[0].adaptation_sets[0].start_with_sap,
            Some(value)
        );
        let report = Mpd::inspect_text(&mpd.try_to_xml().unwrap());
        assert_eq!(report.parsed.unwrap(), mpd);
        let node = report
            .tree
            .find_by_path("period[0].adaptation_sets[0].start_with_sap")
            .unwrap();
        let row = node.value_info().unwrap();
        assert_eq!(row.key, ValueKey::Exact(u64::from(value)));
        assert_eq!(
            row.status,
            if value == 0 {
                ValueStatus::Unspecified
            } else {
                ValueStatus::Assigned
            }
        );
    }
    let bad = xml.replace('6', "7");
    let report = Mpd::inspect_text(&bad);
    for error in [report.parsed.unwrap_err(), Mpd::parse(&bad).unwrap_err()] {
        assert!(matches!(error, DashFormatError::InvalidAttribute {
            name: "startWithSAP", byte_offset, ..
        } if byte_offset == bad.find('7')));
    }
    let node = report
        .tree
        .find_by_path("period[0].adaptation_sets[0].start_with_sap")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(&bad[node.span.byte_range()], "7");
    assert!(node.value_info().is_none());
    assert!(node.desc.semantics.values.unwrap().lookup(7).is_none());
    assert!(
        node.semantics()
            .refs()
            .any(|r| r.spec == &media_standards::DASH_MPD_XSD_6 && r.clause == Some("XSD SAPType"))
    );
    let mut mpd = Mpd::parse(xml).unwrap();
    mpd.periods[0].adaptation_sets[0].start_with_sap = Some(7);
    assert!(matches!(
        mpd.try_to_xml(),
        Err(DashFormatError::InvalidAttribute {
            name: "startWithSAP",
            ..
        })
    ));
}

#[test]
fn unsigned_int_attributes_reject_overflow_at_the_source_and_before_output() {
    let xml = r#"<MPD profiles="p" minBufferTime="PT1S"><ServiceDescription id="0"><Latency target="10"/></ServiceDescription><Period><SegmentTemplate timescale="20" duration="30"/><AdaptationSet><Representation id="a" bandwidth="40"/></AdaptationSet></Period></MPD>"#;
    for (name, original, path) in [
        (
            "target",
            "10",
            "service_description[0].latency[0].target_ms",
        ),
        ("timescale", "20", "period[0].segment_template.timescale"),
        ("duration", "30", "period[0].segment_template.duration"),
        (
            "bandwidth",
            "40",
            "period[0].adaptation_sets[0].representations[0].bandwidth",
        ),
    ] {
        let bad = xml.replace(original, "4294967296");
        let report = Mpd::inspect_text(&bad);
        for error in [report.parsed.unwrap_err(), Mpd::parse(&bad).unwrap_err()] {
            assert!(
                matches!(error, DashFormatError::InvalidNumber { context, byte_offset, .. } if context == name && byte_offset == bad.find("4294967296"))
            );
        }
        let field = report.tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(&bad[field.span.byte_range()], "4294967296");

        let mut mpd = Mpd::parse(xml).unwrap();
        let overflow = 1u64 << 32;
        let period = &mut mpd.periods[0];
        match name {
            "target" => mpd.service_descriptions[0].latencies[0].target_ms = Some(overflow),
            "timescale" => period.segment_template.as_mut().unwrap().timescale = overflow,
            "duration" => period.segment_template.as_mut().unwrap().duration = Some(overflow),
            "bandwidth" => period.adaptation_sets[0].representations[0].bandwidth = overflow,
            _ => unreachable!(),
        }
        let mut prefix = bytes::BytesMut::from(&b"pre"[..]);
        assert!(matches!(
            mpd.encode(&mut ByteWriter::new(&mut prefix)),
            Err(DashFormatError::InvalidNumber { .. })
        ));
        assert_eq!(prefix.as_ref(), b"pre");
    }
}

#[test]
fn inspect_report_separates_verified_iso_semantics_from_schema_syntax_and_terms() {
    use wire_codec::{BitHit, InspectLabel};

    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="dynamic" profiles="urn:mpeg:dash:profile:cmaf:2019" minBufferTime="PT0.5S">
  <ServiceDescription id="0">
    <Latency target="750" min="250" max="2000"/>
  </ServiceDescription>
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="2026-12-24T00:00:00Z"/>
  <Period id="p0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4" frameRate="30000/1001" audioSamplingRate="48000">
      <AudioChannelConfiguration schemeIdUri="urn:mpeg:mpegB:cicp:ChannelConfiguration" value="2"/>
      <Representation id="main" bandwidth="1500000" codecs="avc1.64001f" width="1280" height="720">
        <SegmentTemplate timescale="1000" startNumber="1" presentationTimeOffset="500" initialization="init.mp4" media="seg_$Number$.m4s" availabilityTimeOffset="1.75" availabilityTimeComplete="false">
          <SegmentTimeline>
            <S t="1000" d="2000" r="-1"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>
"#;
    let report = Mpd::inspect_text(xml);
    assert!(report.is_ok(), "tree:\n{}", report.tree);

    use wire_codec::RefRole;
    let root = report.tree.root().unwrap();
    assert!(
        root.semantics()
            .refs()
            .any(|r| r.spec == &media_standards::ISO_23009_1_2026
                && r.role == RefRole::Informative
                && r.clause == Some("3.1.27"))
    );
    for (path, component) in [
        ("mpd_type", "XSD MPDtype"),
        (
            "period[0].adaptation_sets[0].audio_sampling_rate",
            "XSD AudioSamplingRateType",
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.start_number",
            "XSD MultipleSegmentBaseType/@startNumber",
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.timeline_entry[0].d",
            "XSD SegmentTimelineType/S",
        ),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::DASH_MPD_XSD_6
                    && r.role == RefRole::Syntax
                    && r.clause == Some(component)),
            "{path}"
        );
    }

    let mpd_type = report.tree.find_by_path("mpd_type").unwrap();
    assert_eq!(&xml[mpd_type.span.byte_range()], "dynamic");
    assert_eq!(mpd_type.value_info(), MpdType::Dynamic.value_info());
    assert!(
        mpd_type
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::ISO_23009_1_2026 && r.clause == Some("5.3.1.2"))
    );

    let seconds = report.tree.find_by_path("min_buffer_time.seconds").unwrap();
    assert!(
        seconds.semantics().refs().any(|r| {
            r.spec == &media_standards::XSD_DATATYPES_10 && r.clause == Some("3.2.6.1")
        })
    );
    for (path, raw, expected_unit, expected_clause) in [
        (
            "min_buffer_time.seconds",
            "PT0.5S",
            Some("s"),
            Some("5.2.2"),
        ),
        (
            "service_description[0].latency[0].target_ms",
            "750",
            Some("ms"),
            Some("Annex K.4.2.2"),
        ),
        (
            "utc_timing[0].scheme_id_uri",
            "urn:mpeg:dash:utc:direct:2014",
            None,
            Some("5.8.5.7"),
        ),
        (
            "period[0].adaptation_sets[0].frame_rate",
            "30000/1001",
            Some("fps"),
            Some("5.3.7.2"),
        ),
        (
            "period[0].adaptation_sets[0].audio_sampling_rate",
            "48000",
            Some("Hz"),
            Some("5.3.7.2"),
        ),
        (
            "period[0].adaptation_sets[0].audio_channel_configurations[0].scheme_id_uri",
            "urn:mpeg:mpegB:cicp:ChannelConfiguration",
            None,
            Some("5.8.5.4"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].bandwidth",
            "1500000",
            Some("bps"),
            Some("5.3.5.2"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].width",
            "1280",
            Some("px"),
            Some("5.3.7.2"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.timescale",
            "1000",
            Some("ticks/s"),
            Some("5.3.9.2.2"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.presentation_time_offset",
            "500",
            Some("ticks"),
            Some("5.3.9.2.2"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.availability_time_offset",
            "1.75",
            Some("s"),
            Some("5.3.9.2.2"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.availability_time_complete",
            "false",
            None,
            Some("5.3.9.2.2"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.media",
            "seg_$Number$.m4s",
            None,
            Some("5.3.9.4.4"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.timeline_entry[0].t",
            "1000",
            Some("ticks"),
            Some("5.3.9.6.3"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.timeline_entry[0].d",
            "2000",
            Some("ticks"),
            Some("5.3.9.6.3"),
        ),
        (
            "period[0].adaptation_sets[0].representations[0].segment_template.timeline_entry[0].r",
            "-1",
            None,
            Some("5.3.9.6.3"),
        ),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing `{path}`"));
        assert_eq!(&xml[node.span.byte_range()], raw, "{path}");
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id),
            "hit test failed for `{path}`"
        );
        assert_eq!(node.desc.unit, expected_unit, "{path}");
        assert!(
            node.semantics().refs().any(|r| {
                r.spec == &media_standards::ISO_23009_1_2026 && r.clause == expected_clause
            }),
            "{path} must cite ISO/IEC 23009-1:2026 {expected_clause:?}"
        );
    }

    let codecs = report
        .tree
        .find_by_path("period[0].adaptation_sets[0].representations[0].codecs")
        .unwrap();
    assert!(
        codecs
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::RFC6381)
    );
}

#[test]
fn cenc_roles_events_and_segment_base_roundtrip_and_inspect() {
    use dash_formats::types::{
        ContentProtection, DashByteRange, DashEvent, EventStream, InbandEventStream, Role,
        SegmentBase, SegmentInitialization,
    };

    let mpd = Mpd {
        mpd_type: MpdType::Static,
        profiles: "urn:mpeg:dash:profile:isoff-on-demand:2011".to_owned(),
        min_buffer_time: IsoDuration::try_from_secs_f64(2.0).unwrap(),
        media_presentation_duration: Some(IsoDuration::try_from_secs_f64(10.0).unwrap()),
        availability_start_time: None,
        publish_time: None,
        minimum_update_period: None,
        time_shift_buffer_depth: None,
        suggested_presentation_delay: None,
        base_url: None,
        service_descriptions: Vec::new(),
        utc_timings: Vec::new(),
        periods: vec![Period {
            id: Some("p0".to_owned()),
            start: Some(IsoDuration::try_from_secs_f64(0.0).unwrap()),
            duration: None,
            base_url: None,
            service_descriptions: Vec::new(),
            segment_base: Some(SegmentBase {
                timescale: Some(90_000),
                presentation_time_offset: None,
                index_range: None,
                index_range_exact: None,
                initialization: None,
            }),
            segment_template: None,
            event_streams: vec![EventStream {
                scheme_id_uri: "urn:scte:scte35:2013:bin".to_owned(),
                value: Some("1".to_owned()),
                timescale: Some(90_000),
                events: vec![DashEvent {
                    id: Some("ev1".to_owned()),
                    presentation_time: Some(90_000),
                    duration: Some(270_000),
                    content: Some("/DAx".to_owned()),
                }],
            }],
            adaptation_sets: vec![AdaptationSet {
                id: Some(1),
                content_type: Some(ContentType::Video),
                mime_type: Some("video/mp4".to_owned()),
                codecs: Some("avc1.64001f".to_owned()),
                frame_rate: None,
                audio_sampling_rate: None,
                audio_channel_configurations: Vec::new(),
                content_protections: vec![ContentProtection {
                    scheme_id_uri: "urn:mpeg:dash:mp4protection:2011".to_owned(),
                    value: Some("cenc".to_owned()),
                    default_kid: Some("00112233-4455-6677-8899-aabbccddeeff".to_owned()),
                    pssh: Some("AAAA".to_owned()),
                }],
                roles: vec![Role {
                    scheme_id_uri: "urn:mpeg:dash:role:2011".to_owned(),
                    value: Some("main".to_owned()),
                }],
                inband_event_streams: vec![InbandEventStream {
                    scheme_id_uri: "urn:scte:scte35:2013:bin".to_owned(),
                    value: Some("1".to_owned()),
                }],
                segment_alignment: Some(true),
                start_with_sap: Some(1),
                lang: None,
                base_url: Some("video.mp4".to_owned()),
                segment_base: None,
                segment_template: None,
                representations: vec![Representation {
                    id: "v0".to_owned(),
                    bandwidth: 1_500_000,
                    codecs: None,
                    mime_type: None,
                    width: Some(1280),
                    height: Some(720),
                    frame_rate: None,
                    audio_sampling_rate: None,
                    audio_channel_configurations: Vec::new(),
                    content_protections: Vec::new(),
                    inband_event_streams: Vec::new(),
                    base_url: None,
                    segment_base: Some(SegmentBase {
                        timescale: None,
                        presentation_time_offset: Some(0),
                        index_range: Some(DashByteRange::try_new(800, 919).unwrap()),
                        index_range_exact: Some(true),
                        initialization: Some(SegmentInitialization {
                            source_url: None,
                            range: Some(DashByteRange::try_new(0, 799).unwrap()),
                        }),
                    }),
                    segment_template: None,
                }],
            }],
        }],
    };
    let xml = mpd.try_to_xml().unwrap();
    assert!(xml.contains(r#"xmlns:cenc="urn:mpeg:cenc:2013""#));
    assert!(xml.contains(r#"cenc:default_KID="00112233-4455-6677-8899-aabbccddeeff""#));
    assert!(xml.contains("<cenc:pssh>AAAA</cenc:pssh>"));
    let report = Mpd::inspect_text(&xml);
    assert!(report.is_ok(), "tree:\n{}", report.tree);
    assert_eq!(report.parsed.unwrap(), mpd);

    let kid_node = report
        .tree
        .find_by_path("period[0].adaptation_sets[0].content_protections[0].default_kid")
        .unwrap();
    let event = report
        .tree
        .find_by_path("period[0].adaptation_sets[0].inband_event_streams[0].scheme_id_uri")
        .unwrap();
    let row = event.value_info().unwrap();
    assert_eq!(row.key, ValueKey::Text("urn:scte:scte35:2013:bin"));
    assert!(
        row.refs
            .iter()
            .any(|r| { r.spec == &media_standards::SCTE_35_2023 && r.clause == Some("12") })
    );
    assert_eq!(
        &xml[kid_node.span.byte_range()],
        "00112233-4455-6677-8899-aabbccddeeff"
    );
    let idx_end = report
        .tree
        .find_by_path(
            "period[0].adaptation_sets[0].representations[0].segment_base.index_range.end",
        )
        .unwrap();
    assert_eq!(&xml[idx_end.span.byte_range()], "919");

    let resolved = SegmentBase::resolve_hierarchy(
        mpd.periods[0].segment_base.as_ref(),
        mpd.periods[0].adaptation_sets[0].segment_base.as_ref(),
        mpd.periods[0].adaptation_sets[0].representations[0]
            .segment_base
            .as_ref(),
    )
    .unwrap();
    assert_eq!(resolved.timescale, Some(90_000));
    assert_eq!(
        resolved.index_range,
        Some(DashByteRange::try_new(800, 919).unwrap())
    );

    // Validation rejections
    let range = DashByteRange::inspect_text("100-50");
    assert_eq!(
        range.parsed.unwrap_err().to_string(),
        DashByteRange::parse("100-50").unwrap_err().to_string()
    );
    let end = range.tree.find_by_path("end").unwrap();
    assert_eq!(end.status, NodeStatus::Invalid);
    assert_eq!(end.value, wire_codec::SyntaxValue::UInt(50));
    assert_eq!(end.span.byte_range(), 4..6);
    assert!(
        parse_mpd(r#"<MPD profiles="p" minBufferTime="PT1S"><Period><AdaptationSet><Representation id="v" bandwidth="1"><SegmentBase indexRange="99-10"/></Representation></AdaptationSet></Period></MPD>"#).is_err()
    );
    assert!(
        parse_mpd(r#"<MPD profiles="p" minBufferTime="PT1S"><Period><EventStream schemeIdUri="urn:x" timescale="0"/></Period></MPD>"#).is_err()
    );
}
