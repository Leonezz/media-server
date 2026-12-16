use super::*;

#[test]
fn static_retry_rejects_candidate_without_media_and_preserves_pending_segment() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="on-demand" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
      <Period id="p0" duration="PT3S">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate duration="1" media="low-$Number$.m4s"/>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate duration="1" startNumber="1"/>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    for ordered in [true, false] {
        let mut e = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        e.schedule_manifest_at(&url, mpd, 0).unwrap();
        take_segment(&mut e, "/low-1.m4s");
        // The ordinary switch and a switch during backoff share the same preflight.
        assert!(matches!(
            e.set_preferred_layer(Some("high".into())),
            Err(DashClientError::InvalidManifest(_))
        ));
        assert_eq!(e.preferred_layer.as_deref(), Some("low"));
        assert!(matches!(
            e.next_action().unwrap(),
            DashAction::FetchSegment { number: 2, .. }
        ));
        e.schedule_missing_segment(DashTrackRole::Primary, 2)
            .unwrap();
        let retry = e.queue.clone();
        assert!(matches!(
            e.set_preferred_layer(Some("high".into())),
            Err(DashClientError::InvalidManifest(_))
        ));
        assert_eq!(e.preferred_layer.as_deref(), Some("low"));
        assert_eq!(e.queue, retry);
        assert!(matches!(
            e.next_action().unwrap(),
            DashAction::WaitThenReload { .. }
        ));
        e.schedule_manifest_at(&url, mpd, 0).unwrap();
        take_segment(&mut e, "/low-2.m4s");
        take_segment(&mut e, "/low-3.m4s");
        assert_eq!(e.next_action().unwrap(), DashAction::Finished);
    }
}
