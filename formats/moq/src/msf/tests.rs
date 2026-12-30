use super::*;
use wire_codec::{BitHit, NodeStatus};

fn snapshot(raw: &str) -> MsfCatalog {
    MsfCatalog::parse_text(raw).unwrap()
}
fn delta(raw: &str) -> MsfCatalogDelta {
    MsfCatalogDelta::parse_text(raw).unwrap()
}

fn assert_member(
    tree: &wire_codec::SyntaxTree,
    raw: &str,
    path: &str,
    field: wire_codec::FieldSpec,
    token: &str,
) {
    let node = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
    let declared = field.descriptor();
    assert_eq!(tree.node_path(node.id), path);
    assert_eq!(node.desc.key, declared.key, "{path}");
    assert_eq!(
        node.desc.owner.unwrap().key,
        declared.owner.unwrap().key,
        "{path}"
    );
    assert_eq!(node.status, NodeStatus::Ok);
    assert_eq!(&raw[node.span.byte_range()], token);
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
    if token.starts_with('"') {
        assert_eq!(
            node.value,
            wire_codec::SyntaxValue::Text("[redacted]".into())
        );
        assert!(node.meaning.is_none() && node.value_info().is_none());
    }
}

#[test]
fn track_and_patch_share_the_same_value_domains_and_registries() {
    use wire_codec::ValueDomain;

    let snapshot = MsfTrack::SCHEMA.items;
    let patch = MsfTrackPatch::SCHEMA.items;
    assert_eq!((snapshot.len(), patch.len()), (42, 44));
    let shared = MsfTrackPatch::TRACK_FIELDS;
    assert_eq!(shared.len(), snapshot.len());
    for &field in snapshot {
        let &other = patch.iter().find(|p| p.name == field.name).unwrap();
        assert!(
            shared.iter().any(
                |(source, selected)| std::ptr::eq(source.descriptor(), field)
                    && std::ptr::eq(selected.descriptor(), other)
            ),
            "missing declaration mapping for {}",
            field.name
        );
        assert!(field.semantics.domain.is_some(), "{}", field.name);
        assert_eq!(
            field.semantics.domain, other.semantics.domain,
            "{}",
            field.name
        );
        assert_eq!(
            field.semantics.values, other.semantics.values,
            "{}",
            field.name
        );
    }
    for field in [
        MsfTrackPatch::F.parent_name,
        MsfTrackPatch::F.parent_namespace,
    ] {
        assert_eq!(
            field.descriptor().semantics.domain,
            Some(ValueDomain::Identifier)
        );
    }
    for (field, raw, count) in [
        (MsfTrack::F.packaging, "loc", 6),
        (MsfTrackPatch::F.role, "signlanguage", 11),
        (MsfTrack::F.encryption_scheme, "moq-secure-objects", 1),
        (
            MsfTrackPatch::F.cipher_suite,
            "aes-128-ctr-hmac-sha256-80",
            3,
        ),
        (
            MsfAccessibility::F.scheme,
            "urn:scte:dash:cc:cea-708:2015",
            2,
        ),
        (MsfInitSource::F.kind, "object-property", 3),
        (MsfOperation::F.op, "clone", 4),
    ] {
        let table = field.descriptor().semantics.values.unwrap();
        assert_eq!(table.entries().len(), count);
        assert!(table.lookup_text(raw).is_some(), "{raw}");
        assert!(table.lookup_text("org.example.custom").is_none());
    }
    let raw = r#"{"generatedAt":1,"version":"draft-02",
        "tracks":[{"name":"s","packaging":"org.example.custom","isLive":false,"mimeType":"audio/opus"}],
        "publishTracks":[{"name":"p","packaging":"loc","isLive":true}]}"#;
    let report = MsfCatalogDocument::inspect_text(raw);
    let MsfCatalogDocument::Snapshot(catalog) = report.parsed.unwrap() else {
        panic!()
    };
    assert_eq!(
        catalog.tracks[0].packaging,
        MsfPackaging::Custom("org.example.custom".into())
    );
    let track = MsfTrack::F;
    for (path, field, token) in [
        ("generatedAt", MsfCatalog::F.generated_at, "1"),
        (
            "tracks.item[0].mimeType",
            track.mime_type,
            r#""audio/opus""#,
        ),
        (
            "publishTracks.item[0].packaging",
            track.packaging,
            r#""loc""#,
        ),
    ] {
        assert_member(&report.tree, raw, path, field, token);
    }
    let mime = report.tree.find_by_path("tracks.item[0].mimeType").unwrap();
    assert!(
        mime.desc
            .semantics
            .values
            .unwrap()
            .lookup_text("audio/opus")
            .is_some()
    );
    // The original private JSON token stays redacted even with a static table.
    assert!(mime.value_info().is_none());
    assert!(!format!("{:?}", report.tree).contains("org.example.custom"));
}

#[test]
fn msf_member_names_and_extensions_roundtrip_by_object_ordinal() {
    let raw = r#"{"version":"draft-02", "PRIVATE\u0020一":"重复", "tr\u0061cks":[{"name":"一","vendor":42,"packaging":"loc","isLive":true, "extra":42,
        "authInfo":{"PRIVATE-Z":{"token":"PRIVATE-1"},"PRIVATE-A":{}}}], "vendor":"重复"}"#;
    let report = MsfCatalogDocument::inspect_text(raw);
    let parsed = report.parsed.unwrap();
    assert_eq!(
        parsed,
        MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap()
    );
    let mut last_end = 0;
    for (path, expected) in [
        ("member_name[0]", r#""version""#),
        ("member_name[1]", r#""PRIVATE\u0020一""#),
        ("extension[1]", r#""重复""#),
        ("member_name[2]", r#""tr\u0061cks""#),
        ("tracks.item[0].member_name[0]", r#""name""#),
        ("tracks.item[0].member_name[1]", r#""vendor""#),
        ("tracks.item[0].extension[1]", "42"),
        ("tracks.item[0].member_name[4]", r#""extra""#),
        ("tracks.item[0].extension[4]", "42"),
        ("tracks.item[0].authInfo.member_name[0]", r#""PRIVATE-Z""#),
        (
            "tracks.item[0].authInfo.extension[0]",
            r#"{"token":"PRIVATE-1"}"#,
        ),
        ("tracks.item[0].authInfo.member_name[1]", r#""PRIVATE-A""#),
        ("tracks.item[0].authInfo.extension[1]", "{}"),
        ("member_name[3]", r#""vendor""#),
        ("extension[3]", r#""重复""#),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert!(last_end <= node.span.byte_range().start);
        last_end = node.span.byte_range().end;
        assert_eq!(&raw[node.span.byte_range()], expected);
        assert_eq!(report.tree.node_path(node.id), path);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    for node in &report.tree.nodes {
        let path = report.tree.node_path(node.id);
        assert_eq!(
            report.tree.find_by_path(&path).unwrap().id,
            node.id,
            "{path}"
        );
    }
    assert!(!format!("{parsed:?}{:?}", report.tree).contains("PRIVATE"));

    let duplicate = r#"{"version":"draft-02","tracks":[],"ver\u0073ion":"draft-02"}"#;
    let report = MsfCatalogDocument::inspect_text(duplicate);
    assert!(report.parsed.is_err());
    assert!(MsfCatalogDocument::from_json_slice(duplicate.as_bytes()).is_err());
    let key = report.tree.find_by_path("member_name[2]").unwrap();
    assert_eq!(key.status, NodeStatus::Invalid);
    assert_eq!(&duplicate[key.span.byte_range()], r#""ver\u0073ion""#);
    assert_eq!(report.tree.diagnostics[0].node_id, key.id);
}

#[test]
fn independent_catalog_inspects_actual_spelling_and_keeps_sensitive_fields_private() {
    let raw = r#" {
        "tracks": [
          {"name":"PRIVATE\u0020一","packaging":"loc","isLive":true,
           "namespace":"PRIVATE\u002fcam","initRef":"avcc","buffers":{"min":20,"target":200},
           "frame\u0072ate":29.97,"width":1920,"authInfo":{"token":"PRIVATE"}},
          {"name":"二","packaging":"loc","isLive":false,"width":1920,"depends":["PRIVATE\u0020一"]}
        ],
        "vendor":{"token":"PRIVATE_KEY"},"version":"draft-02",
        "initDataList":[{"data":"AQID","id":"avcc","type":"inline"}]
    } "#;
    let r = MsfCatalogDocument::inspect_text(raw);
    let parsed = r.parsed.unwrap();
    assert_eq!(
        parsed,
        MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap()
    );
    let MsfCatalogDocument::Snapshot(snap) = &parsed else {
        panic!()
    };
    assert_eq!(snap.tracks[0].name, "PRIVATE 一");
    assert_eq!(
        snap.tracks[0].namespace.as_deref().unwrap(),
        ["PRIVATE", "cam"]
    );
    assert!(matches!(
        snap.tracks[1].depends.as_slice(),
        [MsfDependency::Track(name)] if name == &snap.tracks[0].name
    ));
    assert_eq!(snap.tracks[0].framerate, Some(29.97));
    assert_eq!(
        snap.decoded_init_data(&snap.tracks[0])
            .unwrap()
            .unwrap()
            .as_ref(),
        [1, 2, 3]
    );
    assert_eq!(snap, &serde_json::from_str::<MsfCatalog>(raw).unwrap());
    assert!(!format!("{parsed:?}{:?}", r.tree).contains("PRIVATE"));
    let mut end = 0;
    for (path, expected) in [
        ("tracks.item[0].name", r#""PRIVATE\u0020一""#),
        ("tracks.item[0].namespace", r#""PRIVATE\u002fcam""#),
        ("tracks.item[0].buffers.target", "200"),
        ("tracks.item[0].framerate", "29.97"),
        ("tracks.item[0].width", "1920"),
        ("tracks.item[1].width", "1920"),
        ("version", "\"draft-02\""),
        ("initDataList.item[0].data", "\"AQID\""),
    ] {
        let node = r
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        let range = node.span.byte_range();
        assert!(end <= range.start);
        end = range.end;
        assert_eq!(&raw[range], expected);
        assert_eq!(
            r.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id),
            "{path}"
        );
    }
    assert_eq!(
        MsfCatalogDocument::from_json_slice(&parsed.to_json_vec().unwrap()).unwrap(),
        parsed
    );
}

#[test]
fn ordered_updates_reuse_prior_edits_and_reject_all_or_none() {
    let mut catalog = snapshot(r#"{"version":"draft-02","tracks":[]}"#);
    let raw = r#"{"deltaUpdate":[
      {"tracks":[{"namespace":"live/room","name":"main","packaging":"loc","isLive":true,"width":1920}],"op":"add"},
      {"op":"clone","tracks":[{"parentName":"main","parentNamespace":"live/room","name":"low","width":320}]},
      {"tracks":[{"parentName":"low","parentNamespace":"live/room","height":240,
        "packaging":"loc","role":"video","codec":"vp8","mimeType":"video/VP8","framerate":30,"bitrate":700000,
        "encryptionScheme":"moq-secure-objects","cipherSuite":"aes-128-gcm-sha256","keyId":"PRIVATE","trackBaseKey":"AQIDBA==",
        "accessibility":[{"scheme":"urn:scte:dash:cc:cea-608:2015","value":"PRIVATE"}]}],"op":"update"},
      {"op":"remove","tracks":[{"name":"main","namespace":"live/room"}]}
    ],"generatedAt":3}"#;
    let report = MsfCatalogDocument::inspect_text(raw);
    let MsfCatalogDocument::Delta(update) = report.parsed.unwrap() else {
        panic!()
    };
    let check = |path: &str, field, token| assert_member(&report.tree, raw, path, field, token);
    check("generatedAt", MsfCatalogDelta::F.generated_at, "3");
    check("deltaUpdate.item[0].op", MsfOperation::F.op, r#""add""#);
    let patch = MsfTrackPatch::F;
    let remove = MsfTrackRemoveRef::F;
    for (op, field, token) in [
        (0, MsfTrack::F.is_live, "true"),
        (0, MsfTrack::F.packaging, r#""loc""#),
        (1, patch.parent_name, r#""main""#),
        (1, patch.name, r#""low""#),
        (1, patch.width, "320"),
        (2, patch.height, "240"),
        (2, patch.packaging, r#""loc""#),
        (2, patch.role, r#""video""#),
        (2, patch.codec, r#""vp8""#),
        (2, patch.mime_type, r#""video/VP8""#),
        (2, patch.encryption_scheme, r#""moq-secure-objects""#),
        (2, patch.cipher_suite, r#""aes-128-gcm-sha256""#),
        (2, patch.track_base_key, r#""AQIDBA==""#),
        (3, remove.name, r#""main""#),
        (3, remove.namespace, r#""live/room""#),
    ] {
        let name = field.descriptor().name;
        check(
            &format!("deltaUpdate.item[{op}].tracks.item[0].{name}"),
            field,
            token,
        );
    }
    check(
        "deltaUpdate.item[2].tracks.item[0].accessibility.item[0].scheme",
        MsfAccessibility::F.scheme,
        r#""urn:scte:dash:cc:cea-608:2015""#,
    );
    let debug = format!("{update:?}{:?}", report.tree);
    assert!(!debug.contains("PRIVATE") && !debug.contains("AQIDBA=="));
    assert_eq!(delta(raw), update);
    assert_eq!(
        serde_json::from_str::<MsfCatalogDelta>(raw).unwrap(),
        update
    );
    assert_eq!(
        MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap(),
        MsfCatalogDocument::Delta(update.clone())
    );
    for end in 0..raw.len() {
        assert!(
            MsfCatalogDocument::from_json_slice(&raw.as_bytes()[..end]).is_err(),
            "{end}"
        );
        assert!(
            MsfCatalogDocument::inspect_text(&raw[..end])
                .parsed
                .is_err(),
            "{end}"
        );
    }
    catalog.apply_delta(&update).unwrap();
    assert_eq!(catalog.tracks.len(), 1);
    assert_eq!(
        catalog.tracks[0].namespace.as_deref().unwrap(),
        ["live", "room"]
    );
    assert_eq!(catalog.tracks[0].width, Some(320));
    assert_eq!(catalog.tracks[0].height, Some(240));
    let original = catalog.clone();
    let raw = r#"{"generatedAt":4,"deltaUpdate":[
        {"op":"update","tracks":[{"parentName":"low","parentNamespace":"live/room","width":800}]},
        {"op":"remove","tracks":[{"name":"unknown"}]}]}"#;
    let report = MsfCatalogDelta::inspect_text(raw);
    assert_member(
        &report.tree,
        raw,
        "generatedAt",
        MsfCatalogDelta::F.generated_at,
        "4",
    );
    let update = report.parsed.unwrap();
    assert_eq!(delta(raw), update);
    assert!(catalog.apply_delta(&update).is_err());
    assert_eq!(catalog, original);
}

#[test]
fn only_the_declared_namespace_or_an_inherited_namespace_can_bind() {
    let catalog = snapshot(
        r#"{"version":"draft-02","tracks":[
        {"name":"camera","isLive":true,"packaging":"loc"},
        {"name":"camera","namespace":"room","isLive":true,"packaging":"loc"}
    ]}"#,
    );
    assert!(
        catalog
            .validate_in(&TrackNamespace(vec![Bytes::from_static(b"room")]))
            .is_err()
    );
    assert!(
        catalog
            .validate_in(&TrackNamespace(vec![Bytes::from_static(b"outside")]))
            .is_ok()
    );
}

#[test]
fn scope_and_mapping_are_explicit_and_round_trip() {
    let raw = r#"{"version":"draft-02","tracks":[
       {"name":"v","packaging":"loc","isLive":true,"codec":"vp8","bitrate":600000,"initRef":"vc",
        "accessibility":[{"scheme":"urn:scte:dash:cc:cea-608:2015","value":"CC1=eng"}],
        "packagingMetadata":"vendor=option;streamMapping=object;streamMapping=group"},
       {"name":"a","packaging":"loc","isLive":true,"role":"audio","codec":"opus","samplerate":48000,"channelConfig":"2","bitrate":64000,"initRef":"ac"}],
       "initDataList":[{"id":"vc","type":"object-property","data":"0x0D"},{"id":"ac","type":"track-property","data":"0x0F"}]
    }"#;
    let report = MsfCatalog::inspect_text(raw);
    let catalog = report.parsed.unwrap();
    assert_eq!(catalog, snapshot(raw));
    let caption = &catalog.tracks[0].accessibility.as_ref().unwrap()[0];
    assert_eq!(caption.scheme, "urn:scte:dash:cc:cea-608:2015");
    assert_eq!(caption.value, "CC1=eng");
    assert_eq!(catalog.tracks[1].role, Some(MsfTrackRole::Audio));
    let redacted = |path: &str, token: &str| {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Ok);
        assert_eq!(&raw[node.span.byte_range()], token);
        assert_eq!(
            node.value,
            wire_codec::SyntaxValue::Text("[redacted]".into())
        );
        assert!(node.meaning.is_none() && node.value_info().is_none());
        node
    };
    let scheme = redacted(
        "tracks.item[0].accessibility.item[0].scheme",
        r#""urn:scte:dash:cc:cea-608:2015""#,
    );
    assert_eq!(scheme.desc.key, MsfAccessibility::F.scheme.descriptor().key);
    redacted("tracks.item[0].accessibility.item[0].value", r#""CC1=eng""#);
    assert!(!format!("{:?}", report.tree).contains("CC1=eng"));
    let role = redacted("tracks.item[1].role", r#""audio""#);
    let roles = role.desc.semantics.values.unwrap();
    assert_eq!(roles.lookup_text("audio").unwrap().label, "audio");
    assert_eq!(
        catalog.tracks[0].stream_mapping().unwrap(),
        MsfStreamMapping::Object
    );
    assert_eq!(
        catalog.tracks[1].stream_mapping().unwrap(),
        MsfStreamMapping::Group
    );
    assert!(matches!(
        catalog.init_source(&catalog.tracks[0]).unwrap(),
        Some(MsfInitSource::ObjectProperty(LocProperty::ID_VIDEO_CONFIG))
    ));
    assert!(matches!(
        catalog.init_source(&catalog.tracks[1]).unwrap(),
        Some(MsfInitSource::TrackProperty(LocProperty::ID_AUDIO_CONFIG))
    ));
    let encoded = MsfCatalogDocument::Snapshot(catalog.clone())
        .to_json_vec()
        .unwrap();
    assert_eq!(snapshot(std::str::from_utf8(&encoded).unwrap()), catalog);
    assert!(MsfCatalog::parse_text(&raw.replace("0x0D", "0x0F")).is_err());
}

#[test]
fn msf_bad_members_preserve_prefix_and_fail_in_both_entry_points() {
    for raw in [
        r#"{"version":"draft-02","ver\u0073ion":"draft-02","tracks":[]}"#,
        r#"{"version":"draft-02","tracks":[{"name":"a","name":"b","packaging":"loc","isLive":true}]}"#,
        r#"{"version":"draft-02","tracks":[],"deltaUpdate":"true"}"#,
        r#"{"version":"draft-02","tracks":[]} {}"#,
        r#"{"version":"draft-02","tracks":["#,
    ] {
        let r = MsfCatalogDocument::inspect_text(raw);
        assert!(r.parsed.is_err(), "{raw}");
        assert!(MsfCatalogDocument::from_json_slice(raw.as_bytes()).is_err());
        assert!(serde_json::from_str::<MsfCatalog>(raw).is_err());
        assert!(r.tree.find_by_path("version").is_some(), "{raw}");
    }
    for (raw, path) in [
        (r#"{"tracks":[],"version":"PRIVATE"}"#, "version"),
        (
            r#"{"version":"draft-02","tracks":[{"name":"a","packaging":"loc","isLive":true,"width":"PRIVATE"}]}"#,
            "tracks.item[0].width",
        ),
        (
            r#"{"generatedAt":1,"deltaUpdate":[{"tracks":[],"op":"PRIVATE"}]}"#,
            "deltaUpdate.item[0].op",
        ),
    ] {
        let r = MsfCatalogDocument::inspect_text(raw);
        let err = r.parsed.unwrap_err();
        let ordinary = MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap_err();
        assert_eq!(
            std::mem::discriminant(&ordinary),
            std::mem::discriminant(&err)
        );
        let n = r
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(&raw[n.span.byte_range()], r#""PRIVATE""#);
        assert!(!format!("{err:?}{err}{:?}", r.tree).contains("PRIVATE"));
    }
    assert!(MsfCatalogDocument::from_json_slice(&[0xff]).is_err());
}

#[test]
fn msf_770_render_and_alternate_ids_keep_their_signed_wire_ranges_and_distinct_scopes() {
    let raw = r#"{"version":"draft-02","tracks":[
      {"name":"a","packaging":"loc","isLive":true,"renderGroup":-7,"targetLatency":80},
      {"name":"b","packaging":"loc","isLive":false,"renderGroup":-7},
      {"name":"c","packaging":"loc","isLive":true,"altGroup":-7,"targetLatency":90}
    ]}"#;
    let report = MsfCatalogDocument::inspect_text(raw);
    assert_eq!(
        report.parsed.unwrap(),
        MsfCatalogDocument::parse_text(raw).unwrap()
    );
    for path in ["tracks.item[0].renderGroup", "tracks.item[2].altGroup"] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.value, wire_codec::SyntaxValue::Int(-7));
        assert_eq!(&raw[node.span.byte_range()], "-7");
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    // A non-live middle entry must not hide the conflict with the first one.
    let conflict = raw.replace("altGroup", "renderGroup");
    assert!(MsfCatalogDocument::parse_text(&conflict).is_err());
    assert!(MsfCatalogDocument::inspect_text(&conflict).parsed.is_err());
    // A dependency names render groups only.
    let alt_only = raw.replace(r#""renderGroup":-7"#, r#""depends":[-7]"#);
    assert!(MsfCatalogDocument::parse_text(&alt_only).is_err());
}

#[test]
fn msf_770_playout_settings_are_compared_within_each_group_after_all_edits() {
    let pair = |left: &str, right: &str| {
        format!(
            r#"{{"version":"draft-02","tracks":[
               {{"name":"left","packaging":"loc","codec":"vp8","bitrate":64000,"framerate":30,{left}}},
               {{"name":"right","packaging":"loc","codec":"vp8","bitrate":64000,"framerate":30,{right}}}
            ]}}"#
        )
    };
    for field in ["renderGroup", "altGroup"] {
        let live = |attr: &str| format!(r#""isLive":true,"{field}":1{attr}"#);
        for (left, right) in [
            (r#","targetLatency":100"#, r#","targetLatency":200"#),
            (r#","targetLatency":100"#, ""),
            (r#","buffers":{"min":2}"#, r#","buffers":{"min":3}"#),
            (r#","buffers":{"target":2}"#, r#","buffers":{"max":2}"#),
            (r#","buffers":{}"#, ""),
        ] {
            let raw = pair(&live(left), &live(right));
            assert!(MsfCatalogDocument::parse_text(&raw).is_err(), "{raw}");
            assert!(
                MsfCatalogDocument::inspect_text(&raw).parsed.is_err(),
                "{raw}"
            );
        }
        snapshot(&pair(
            &live(r#","targetLatency":100"#),
            &format!(r#""isLive":false,"{field}":1,"buffers":{{"min":9}}"#),
        ));
        snapshot(&pair(
            &live(r#","buffers":{"min":2,"target":4,"future":1}"#),
            &live(r#","buffers":{"target":4,"min":2,"other":true}"#),
        ));
    }
    snapshot(&pair(
        r#""isLive":true,"renderGroup":0,"targetLatency":100"#,
        r#""isLive":true,"altGroup":0,"targetLatency":200"#,
    ));
    snapshot(&pair(
        r#""isLive":true,"renderGroup":1,"accessibleWindowTime":10"#,
        r#""isLive":true,"renderGroup":1,"accessibleWindowTime":20"#,
    ));
    for live in [true, false] {
        let raw = pair(
            r#""isLive":true,"altGroup":1,"accessibleWindowTime":10"#,
            &format!(r#""isLive":{live},"altGroup":1,"accessibleWindowTime":20"#),
        );
        assert!(MsfCatalogDocument::parse_text(&raw).is_err(), "{raw}");
    }
    let base = r#""isLive":true,"renderGroup":1,"targetLatency":100"#;
    let mut catalog = snapshot(&pair(base, base));
    let original = catalog.clone();
    let update = |suffix: &str| {
        delta(&format!(
            r#"{{"generatedAt":4,"deltaUpdate":[
          {{"op":"update","tracks":[{{"parentName":"left","targetLatency":200}}]}}{suffix}
        ]}}"#
        ))
    };
    assert!(catalog.apply_delta(&update("")).is_err());
    assert_eq!(catalog, original);
    catalog
        .apply_delta(&update(
            r#",{"op":"update","tracks":[{"parentName":"right","targetLatency":200}]}"#,
        ))
        .unwrap();
    assert!(catalog.tracks.iter().all(|t| t.target_latency == Some(200)));
}

#[test]
fn malformed_documents_have_the_same_failure_in_parse_and_inspection() {
    for raw in [
        r#"{"version":1,"tracks":[]}"#,
        r#"{"version":"draft-01","tracks":[]}"#,
        r#"{"version":"draft-02","version":"draft-02","tracks":[]}"#,
        r#"{"version":"draft-02","isComplete":false,"tracks":[]}"#,
        r#"{"version":"draft-02","isComplete":true,"tracks":[{"name":"x","packaging":"loc","isLive":true}]}"#,
        r#"{"version":"draft-02","tracks":[{"name":"x","packaging":"loc","isLive":true,"initRef":"missing"}]}"#,
        r#"{"version":"draft-02","tracks":[{"name":"x","namespace":["bad"],"packaging":"loc","isLive":true}]}"#,
        r#"{"version":"draft-02","tracks":[{"name":"x","packaging":"loc","isLive":true,"role":"video","codec":"vp8","bitrate":1}]}"#,
        r#"{"version":"draft-02","tracks":[{"name":"x","packaging":"loc","isLive":true,"role":"audio","codec":"opus","bitrate":1}]}"#,
        r#"{"version":"draft-02","tracks":[{"name":"x","packaging":"loc","isLive":true,"targetLatency":30,"buffers":{"min":4}}]}"#,
        r#"{"generatedAt":1,"deltaUpdate":true}"#,
        r#"{"generatedAt":1,"deltaUpdate":[]}"#,
        r#"{"deltaUpdate":[{"op":"remove","tracks":[]}]}"#,
        r#"{"generatedAt":1,"tracks":[],"deltaUpdate":[{"op":"remove","tracks":[]}]}"#,
        r#"{"generatedAt":1,"deltaUpdate":[{"op":"update","tracks":[{"name":"x"}]}]}"#,
        r#"{"generatedAt":1,"deltaUpdate":[{"op":"remove","tracks":[{"name":"x","isLive":false}]}]}"#,
        r#"{"generatedAt":1,"deltaUpdate":[{"op":"unknown","tracks":[]}]}"#,
        r#"{"version":"draft-02","tracks":[]}e"#,
    ] {
        assert!(MsfCatalogDocument::parse_text(raw).is_err(), "{raw}");
        assert!(
            MsfCatalogDocument::inspect_text(raw).parsed.is_err(),
            "{raw}"
        );
    }
    let raw = r#"{"version":"draft-02","tracks":[]}"#;
    for length in 0..raw.len() {
        let prefix = &raw[..length];
        assert!(MsfCatalogDocument::parse_text(prefix).is_err());
        assert!(MsfCatalogDocument::inspect_text(prefix).parsed.is_err());
    }
}

#[test]
fn timeline_template_retains_physical_coordinates_and_rejects_malformed_pairs() {
    use crate::primitives::{GroupId, Location, ObjectId};

    let input = r#"{"version":"draft-02","tracks":[
        {"name":"stream","packaging":"loc","isLive":false,
         "template":[0, 2002, [13, 5], [1, 0], 1759924158381, 2002]}
    ]}"#;
    let inspected = MsfCatalogDocument::inspect_text(input);
    let doc = inspected.parsed.unwrap();
    assert_eq!(
        MsfCatalogDocument::from_json_slice(input.as_bytes()).unwrap(),
        doc
    );
    let MsfCatalogDocument::Snapshot(ref snap) = doc else {
        panic!()
    };
    let template = snap.tracks[0].template.unwrap();
    assert_eq!(
        template.start_location,
        Location {
            group: GroupId(13),
            object: ObjectId(5)
        }
    );
    assert_eq!(template.delta_location.group, GroupId(1));
    assert_eq!(template.delta_wallclock, 2002.);
    for (path, value) in [
        ("deltaMediaTime", "2002"),
        ("startLocation.group", "13"),
        ("startLocation.object", "5"),
        ("deltaLocation.group", "1"),
        ("startWallclock", "1759924158381"),
    ] {
        let node = inspected
            .tree
            .find_by_path(&format!("tracks.item[0].template.{path}"))
            .unwrap();
        assert_eq!(&input[node.span.byte_range()], value);
        assert_eq!(
            inspected.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    assert_eq!(
        MsfCatalogDocument::from_json_slice(&doc.to_json_vec().unwrap()).unwrap(),
        doc
    );
    for invalid in ["[13]", "[13,5,7]", "[13,-1]"] {
        assert!(MsfCatalogDocument::parse_text(&input.replace("[13, 5]", invalid)).is_err());
    }
    let mut next = snap.clone();
    assert!(
        next.apply_delta(&delta(
            r#"{"generatedAt":2,"deltaUpdate":[
        {"op":"update","tracks":[{"parentName":"stream","template":[0,1,[0,0],[1,0],0,0]}]}
    ]}"#
        ))
        .is_err()
    );
    assert_eq!(next, *snap);
}

#[test]
fn secure_tracks_are_validated_but_never_included_in_the_inspection_payload() {
    let input = r#"{"version":"draft-02","tracks":[
        {"name":"PRIVATE","packaging":"loc","isLive":true,
         "codec":"vp8","bitrate":700000,"encryptionScheme":"moq-secure-objects",
         "cipherSuite":"aes-128-gcm-sha256","keyId":"PRIVATE","trackBaseKey":"AQIDBA==",
         "authInfo":{"cat":{"signature":"PRIVATE"}}}
    ]}"#;
    let inspected = MsfCatalogDocument::inspect_text(input);
    assert!(!format!("{:?}", inspected.tree).contains("PRIVATE"));
    let MsfCatalogDocument::Snapshot(source) = inspected.parsed.unwrap() else {
        panic!()
    };
    assert!(!format!("{source:?}").contains("AQIDBA=="));
    assert!(source.tracks[0].media_role().is_none());
    assert_eq!(
        source.encode_for_inspection().unwrap(),
        r#"{"version":"draft-02","tracks":[]}"#
    );
    for malformed in [
        input.replace("AQIDBA==", "bad-base64"),
        input.replace(r#","trackBaseKey":"AQIDBA==""#, ""),
        input.replace("aes-128-gcm-sha256", "unknown"),
        input.replace(r#""cat":"#, r#""cat":{},"ca\u0074":"#),
    ] {
        assert!(MsfCatalogDocument::parse_text(&malformed).is_err());
    }
}
