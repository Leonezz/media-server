use super::{StreamDescription, TrackSnapshot};
use crate::errors::{StreamCenterError, StreamCenterResult};
use stream_types::{
    EffectiveTracks, LayerId, LayerSelection, PlaybackOptions, PlaybackPlan, PublicationKey,
    TrackRevision, TrackState,
};

#[derive(Debug, Clone)]
pub(crate) enum SubscribeCondition {
    Current(stream_types::StreamIdentifier, PlaybackOptions),
    SamePublication(PublicationKey, PlaybackOptions),
    Negotiated(Box<NegotiationSnapshot>, PlaybackPlan),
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
    pub fn publication_key(&self) -> &PublicationKey {
        &self.key
    }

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

    pub(crate) fn bounded(&self) -> bool {
        self.described.layers.len() <= 32
            && self.described.layers.keys().all(|s| s.len() <= 256)
            && self.described_layer.as_ref().is_none_or(|s| s.len() <= 256)
            && !matches!(&self.layer, Layer::Fixed(Some(rid)) if rid.len() > 256)
    }

    pub fn with_preferred_layer(mut self, rid: Option<String>) -> Self {
        self.layer = match rid {
            Some(rid) => Layer::Fixed(Some(rid)),
            None => Layer::Automatic,
        };
        self
    }

    #[must_use]
    fn restrict(mut self, audio: bool, video: bool) -> Self {
        self.audio &= audio;
        self.video &= video;
        self
    }

    pub(super) fn bind(
        self,
        options: PlaybackOptions,
        audio: bool,
        video: bool,
    ) -> StreamCenterResult<SubscribeCondition> {
        let video = video && self.video && options.tracks().video();
        let selected = match &self.layer {
            Layer::Fixed(rid) if video => rid.as_deref(),
            _ => None,
        };
        // RTSP can pin the layer actually described even when no RID was requested.
        let options = match (options.preferred_layer(), selected) {
            (Some(requested), actual) if Some(requested) != actual => {
                return Err(StreamCenterError::NegotiationStale);
            }
            (None, Some(rid)) => {
                let layer = LayerId::new(rid.to_owned())
                    .map_err(|_| StreamCenterError::NegotiationStale)?;
                PlaybackOptions::new(
                    options.tracks(),
                    options.replay(),
                    LayerSelection::Fixed(layer),
                )
                .map_err(|_| StreamCenterError::TrackUnavailable)?
            }
            _ => options,
        };
        let plan = options
            .negotiate(audio && self.audio, video)
            .map_err(|_| StreamCenterError::TrackUnavailable)?;
        let tracks = plan.tracks();
        Ok(SubscribeCondition::Negotiated(
            Box::new(self.restrict(
                tracks != EffectiveTracks::Video,
                tracks != EffectiveTracks::Audio,
            )),
            plan,
        ))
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
                stream_id: stream_types::StreamIdentifier::new("live".into(), "layers".into())
                    .unwrap(),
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
