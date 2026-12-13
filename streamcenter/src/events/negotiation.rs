use super::{PublicationKey, StreamDescription, TrackRevision, TrackSnapshot, TrackState};
use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    stream_source::ParsedContext,
};

#[derive(Debug, Clone)]
pub enum SubscribeCondition {
    Current,
    SamePublication(PublicationKey),
    Negotiated(NegotiationSnapshot),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionPolicy {
    Exact,
    ConfirmAnnouncedCodec,
}

#[derive(Debug, Clone)]
enum Layer {
    Fixed(Option<String>),
    Automatic,
}

/// The selected tracks may narrow after an SDP answer. A revision is only
/// meaningful for one publication, media kind and RID.
#[derive(Debug, Clone)]
pub struct NegotiationSnapshot {
    pub(crate) key: PublicationKey,
    described: TrackSnapshot,
    described_layer: Option<String>,
    layer: Layer,
    policy: RevisionPolicy,
    audio: bool,
    video: bool,
}

impl NegotiationSnapshot {
    pub fn from_description(desc: &StreamDescription, policy: RevisionPolicy) -> Self {
        Self {
            key: desc.key(),
            described: desc.snapshot.clone(),
            described_layer: desc.selected_layer.clone(),
            layer: Layer::Fixed(desc.selected_layer.clone()),
            policy,
            audio: true,
            video: true,
        }
    }

    pub fn with_preferred_layer(mut self, rid: Option<String>) -> Self {
        self.layer = match rid {
            Some(rid) => Layer::Fixed(Some(rid)),
            None => Layer::Automatic,
        };
        self
    }

    #[must_use]
    pub fn restrict(mut self, audio: bool, video: bool) -> Self {
        self.audio &= audio;
        self.video &= video;
        self
    }

    pub(crate) fn configure(&self, options: &mut ParsedContext) -> StreamCenterResult<()> {
        if !(self.audio || self.video) {
            return Err(StreamCenterError::TrackUnavailable);
        }
        options.audio_only = !self.video;
        options.video_only = !self.audio;
        options.preferred_layer = match &self.layer {
            Layer::Fixed(layer) if self.video => layer.clone(),
            _ => None,
        };
        Ok(())
    }

    pub(crate) fn validate(
        &self,
        current: &TrackSnapshot,
        selected: Option<&str>,
    ) -> StreamCenterResult<()> {
        if self.key.id != current.publication_id {
            return Err(StreamCenterError::PublicationChanged);
        }
        if self.audio {
            self.check_track(self.described.audio, current.audio)?;
        }
        if self.video {
            let offered = match &self.layer {
                Layer::Fixed(expected) => {
                    if selected != expected.as_deref() {
                        return Err(StreamCenterError::NegotiationStale);
                    }
                    self.described.for_layer(selected)
                }
                Layer::Automatic => {
                    if selected.is_none() && self.described_layer.is_some() {
                        return Err(StreamCenterError::NegotiationStale);
                    }
                    self.described.video
                }
            };
            // For automatic selection, compare the new RID against its own
            // prior revision, then compare its codec against the advertised one.
            let previous = self.described.for_layer(selected);
            if offered.codec() != previous.codec() {
                return Err(StreamCenterError::NegotiationStale);
            }
            self.check_track(previous, current.for_layer(selected))?;
        }
        Ok(())
    }

    pub(crate) fn validate_subset(
        &self,
        audio: bool,
        video: bool,
        current: &TrackSnapshot,
        active: Option<&str>,
        pending: Option<&str>,
    ) -> StreamCenterResult<()> {
        if !(audio || video) || (audio && !self.audio) || (video && !self.video) {
            return Err(StreamCenterError::TrackUnavailable);
        }
        let plan = self.clone().restrict(audio, video);
        plan.validate(current, active.or(pending))?;
        // An automatic switch keeps forwarding the old RID until a keyframe
        // activates the replacement. Both can carry the negotiated video.
        if video
            && matches!(self.layer, Layer::Automatic)
            && active.is_some()
            && pending.is_some()
            && active != pending
        {
            plan.validate(current, pending)?;
        }
        Ok(())
    }

    fn check_track<C: PartialEq>(
        &self,
        previous: TrackState<C>,
        current: TrackState<C>,
    ) -> StreamCenterResult<()> {
        match (previous, current) {
            (
                TrackState::Present { codec, revision },
                TrackState::Present {
                    codec: now,
                    revision: latest,
                },
            ) => {
                if now == codec
                    && (revision == latest
                        || (self.policy == RevisionPolicy::ConfirmAnnouncedCodec
                            && revision == TrackRevision(0)
                            && latest == TrackRevision(1)))
                {
                    Ok(())
                } else {
                    Err(StreamCenterError::NegotiationStale)
                }
            }
            _ => Err(StreamCenterError::TrackUnavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_common::video::VideoCodecCommon;

    #[test]
    fn automatic_answer_checks_both_layers_before_the_switch_keyframe() {
        let track = TrackState::Present {
            codec: VideoCodecCommon::VP8,
            revision: TrackRevision(1),
        };
        let described = TrackSnapshot {
            video: track,
            layers: [("old".into(), track), ("next".into(), track)].into(),
            ..Default::default()
        };
        let plan = NegotiationSnapshot {
            key: PublicationKey {
                stream_id: crate::stream_source::StreamIdentifier {
                    app: "live".into(),
                    stream_name: "layers".into(),
                },
                id: described.publication_id,
            },
            described: described.clone(),
            described_layer: Some("old".into()),
            layer: Layer::Automatic,
            policy: RevisionPolicy::Exact,
            audio: false,
            video: true,
        };
        let validate = |current: &TrackSnapshot| {
            plan.validate_subset(false, true, current, Some("old"), Some("next"))
        };
        validate(&described).unwrap();
        for rid in ["old", "next"] {
            let mut current = described.clone();
            current
                .layers
                .get_mut(rid)
                .unwrap()
                .observe(VideoCodecCommon::VP8, true);
            assert!(matches!(
                validate(&current),
                Err(StreamCenterError::NegotiationStale)
            ));
        }
    }
}
