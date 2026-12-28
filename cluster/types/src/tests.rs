use serde_json::{from_value, json, to_value};

use super::*;

#[test]
fn complete_report_keeps_the_generation_and_canonical_protocol_names() {
    let body = json!({
        "state":"ready",
        "protocols":{"rtmp":{"enabled":true,"port":1935},"http":{"enabled":true,"port":8000}},
        "http_media":{"playback":["httpflv"]},
        "streams":[{"app":"live","stream":"北门 %1","publication_id":Uuid::from_u128(1),"ready":false}]
    });
    let report: NodeReport = from_value(body.clone()).unwrap();
    assert_eq!(to_value(&report).unwrap(), body);
    let NodeReport::Ready {
        streams, protocols, ..
    } = report
    else {
        panic!()
    };
    assert_eq!(streams[0].key.stream_name(), "北门 %1");
    assert_eq!(protocols.rtmp.port(), Some(1935));
    let withdrawal = json!({"state":"unavailable"});
    assert_eq!(
        from_value::<NodeReport>(withdrawal).unwrap(),
        NodeReport::Unavailable {}
    );
}

#[test]
fn reports_and_resolution_requests_apply_the_same_stream_budget() {
    let valid =
        json!({"app":"live","stream":"x".repeat(MAX_STREAM_SEGMENT_BYTES),"protocol":"rtmp"});
    let request: ResolveRequest = from_value(valid.clone()).unwrap();
    assert_eq!(to_value(request).unwrap(), valid);
    for name in [
        "",
        ".",
        "..",
        "a/b",
        "a?b",
        &"é".repeat(MAX_STREAM_SEGMENT_BYTES / 2 + 1),
    ] {
        let request = json!({"app":"live","stream":name,"protocol":"rtmp"});
        let stream =
            json!({"app":"live","stream":name,"publication_id":Uuid::from_u128(5),"ready":true});
        assert!(from_value::<ResolveRequest>(request).is_err());
        assert!(from_value::<Stream>(stream).is_err());
    }
}

#[test]
fn closed_inputs_reject_unknown_or_ambiguous_fields_and_disabled_ports_are_never_dialed() {
    let port: Endpoint = from_value(json!({"enabled":false,"port":1935})).unwrap();
    assert_eq!(port.port(), None);
    assert!(from_value::<Endpoint>(json!({"enabled":true,"port":0})).is_err());
    assert!(from_value::<Endpoint>(json!({"enabled":true,"port":1935,"ip":"127.0.0.2"})).is_err());
    assert!(from_value::<NodeReport>(json!({"state":"unavailable","streams":[]})).is_err());
    assert!(
        serde_json::from_str::<ResolveRequest>(
            r#"{"app":"live","stream":"a","stream":"b","protocol":"httpflv"}"#
        )
        .is_err()
    );
}
