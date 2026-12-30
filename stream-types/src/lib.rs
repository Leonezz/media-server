//! Stream values shared by protocol boundaries and the registry. No I/O or codec dependencies.
use serde::{Deserialize, Serialize};
use std::{fmt, net::SocketAddr, num::NonZeroUsize};
use thiserror::Error;

pub mod delivery;
mod identity;
pub mod rtp;
pub mod tap_archive;
pub use identity::{PublicationId, PublicationKey, SubscriptionId, TrackRevision, TrackState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InvalidStreamValue {
    #[error("invalid stream path segment")]
    Target,
    #[error("invalid layer")]
    Layer,
    #[error("audio-only playback cannot select a video layer")]
    AudioLayer,
    #[error("no compatible tracks")]
    Tracks,
    #[error("invalid approved label")]
    Label,
}

/// A validated pair of single path segments. Construct it with [Self::new].
///
/// ```compile_fail
/// use stream_types::StreamIdentifier;
/// let id = StreamIdentifier { app: "live".into(), stream_name: "../cam".into() };
/// ```
#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub struct StreamIdentifier {
    stream_name: String,
    app: String,
}

/// Per-segment byte budget for local stream center commands. Syntax-only
/// validation remains independent of the registry's admission budget.
pub const MAX_STREAM_SEGMENT_BYTES: usize = 1024;

pub fn validate_segment(value: &str) -> Result<(), InvalidStreamValue> {
    if matches!(value, "" | "." | "..")
        || value.contains(['/', '\\', '?', '#'])
        || value.contains(char::is_control)
    {
        return Err(InvalidStreamValue::Target);
    }
    Ok(())
}

impl StreamIdentifier {
    pub fn new(app: String, stream_name: String) -> Result<Self, InvalidStreamValue> {
        validate_segment(&app)?;
        validate_segment(&stream_name)?;
        Ok(Self { app, stream_name })
    }

    pub fn app(&self) -> &str {
        &self.app
    }

    pub fn stream_name(&self) -> &str {
        &self.stream_name
    }
}
impl fmt::Display for StreamIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.app, self.stream_name)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<SocketAddr>,
}
impl EndpointInfo {
    pub fn new(session_id: Option<String>, peer_addr: Option<SocketAddr>) -> Self {
        Self {
            session_id,
            peer_addr,
        }
    }
}

/// Only the authorization policy can supply metadata to a protocol adapter.
/// This schema deliberately admits one short, non-secret label, never a query map.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct PublicAttributes(Option<String>);
impl PublicAttributes {
    pub fn new(label: String) -> Result<Self, InvalidStreamValue> {
        if !(1..=64).contains(&label.len())
            || !label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        {
            return Err(InvalidStreamValue::Label);
        }
        Ok(Self(Some(label)))
    }
    pub fn label(&self) -> Option<&str> {
        self.0.as_deref()
    }
}
impl fmt::Debug for PublicAttributes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicAttributes")
            .field("has_label", &self.0.is_some())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TrackSelection {
    #[default]
    Auto,
    AudioOnly,
    VideoOnly,
}
impl TrackSelection {
    pub fn audio(self) -> bool {
        self != Self::VideoOnly
    }
    pub fn video(self) -> bool {
        self != Self::AudioOnly
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayPolicy {
    LiveOnly,
    LatestGops(NonZeroUsize),
}
impl Default for ReplayPolicy {
    fn default() -> Self {
        Self::LatestGops(NonZeroUsize::MIN)
    }
}
impl From<usize> for ReplayPolicy {
    fn from(n: usize) -> Self {
        NonZeroUsize::new(n).map_or(Self::LiveOnly, Self::LatestGops)
    }
}

/// Shared by the layer registry, current track watch and immutable media facts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LayerId(std::sync::Arc<str>);

impl std::borrow::Borrow<str> for LayerId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl std::str::FromStr for LayerId {
    type Err = InvalidStreamValue;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        Self::validate(id)?;
        Ok(Self(id.into()))
    }
}

impl LayerId {
    pub fn new(id: String) -> Result<Self, InvalidStreamValue> {
        id.parse()
    }

    /// A layer can be referenced as a relative path component. Both
    /// literal and percent-encoded dot segments disappear on URL resolution.
    pub fn validate(id: &str) -> Result<(), InvalidStreamValue> {
        if matches!(id, "" | "." | "..")
            || id.len() > 256
            || id.contains(char::is_whitespace)
            || id.contains(char::is_control)
        {
            return Err(InvalidStreamValue::Layer);
        }
        Ok(())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LayerSelection {
    #[default]
    Auto,
    Fixed(LayerId),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackOptions {
    tracks: TrackSelection,
    replay: ReplayPolicy,
    layer: LayerSelection,
}

impl PlaybackOptions {
    pub fn new(
        tracks: TrackSelection,
        replay: ReplayPolicy,
        layer: LayerSelection,
    ) -> Result<Self, InvalidStreamValue> {
        if !tracks.video() && matches!(layer, LayerSelection::Fixed(_)) {
            return Err(InvalidStreamValue::AudioLayer);
        }
        Ok(Self {
            tracks,
            replay,
            layer,
        })
    }
    pub fn tracks(&self) -> TrackSelection {
        self.tracks
    }
    pub fn replay(&self) -> ReplayPolicy {
        self.replay
    }
    pub fn layer(&self) -> &LayerSelection {
        &self.layer
    }
    pub fn preferred_layer(&self) -> Option<&str> {
        match &self.layer {
            LayerSelection::Auto => None,
            LayerSelection::Fixed(rid) => Some(rid.as_str()),
        }
    }
    pub fn negotiate(&self, audio: bool, video: bool) -> Result<PlaybackPlan, InvalidStreamValue> {
        let audio = audio && self.tracks.audio();
        let video = video && self.tracks.video();
        let tracks = match (audio, video) {
            (true, true) => EffectiveTracks::AudioVideo,
            (true, false) if self.preferred_layer().is_none() => EffectiveTracks::Audio,
            (false, true) => EffectiveTracks::Video,
            _ => return Err(InvalidStreamValue::Tracks),
        };
        Ok(PlaybackPlan {
            tracks,
            replay: self.replay,
            layer: self.layer.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffectiveTracks {
    Audio,
    Video,
    AudioVideo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackPlan {
    tracks: EffectiveTracks,
    replay: ReplayPolicy,
    layer: LayerSelection,
}
impl PlaybackPlan {
    pub fn tracks(&self) -> EffectiveTracks {
        self.tracks
    }
    pub fn options(&self) -> PlaybackOptions {
        PlaybackOptions {
            tracks: match self.tracks {
                EffectiveTracks::Audio => TrackSelection::AudioOnly,
                EffectiveTracks::Video => TrackSelection::VideoOnly,
                EffectiveTracks::AudioVideo => TrackSelection::Auto,
            },
            replay: self.replay,
            layer: self.layer.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layer_names_cannot_be_relative_path_components() {
        for name in [".", ".."] {
            assert_eq!(LayerId::new(name.into()), Err(InvalidStreamValue::Layer));
            assert_eq!(name.parse::<LayerId>(), Err(InvalidStreamValue::Layer));
        }
        for name in ["a.b", "h/l", "high+low", "%2E", "..."] {
            let id = LayerId::new(name.into()).unwrap();
            assert_eq!(name.parse::<LayerId>().unwrap(), id);
            assert_eq!(id.as_str(), name);
            assert!(std::collections::HashSet::from([id]).contains(name));
        }
    }
    #[test]
    fn invalid_combinations_do_not_make_it_to_negotiation() {
        let fixed = LayerSelection::Fixed(LayerId::new("HD".into()).unwrap());
        assert!(
            PlaybackOptions::new(
                TrackSelection::AudioOnly,
                ReplayPolicy::LiveOnly,
                fixed.clone()
            )
            .is_err()
        );
        let requested =
            PlaybackOptions::new(TrackSelection::Auto, ReplayPolicy::LiveOnly, fixed).unwrap();
        assert!(requested.negotiate(true, false).is_err());
        assert!(requested.negotiate(false, false).is_err());
        let selected = requested.negotiate(false, true).unwrap();
        assert_eq!(selected.tracks(), EffectiveTracks::Video);
        assert_eq!(selected.options().preferred_layer(), Some("HD"));
        assert_eq!(selected.options().replay(), ReplayPolicy::LiveOnly);
    }
    #[test]
    fn stream_identifiers_validate_both_segments_and_preserve_their_values() {
        let id = StreamIdentifier::new("live".into(), "cam%2B".into()).unwrap();
        assert_eq!(id.app(), "live");
        assert_eq!(id.stream_name(), "cam%2B");
        assert_eq!(id.to_string(), "live/cam%2B");
        for segment in ["", ".", "..", "a/b", "a\\b", "cam?x", "cam#x", "a\nb"] {
            assert!(StreamIdentifier::new(segment.into(), "cam".into()).is_err());
            assert!(StreamIdentifier::new("live".into(), segment.into()).is_err());
        }
    }

    #[test]
    fn approved_metadata_is_bounded() {
        assert!(PublicAttributes::new("x".repeat(65)).is_err());
        assert!(PublicAttributes::new("token=secret".into()).is_err());
    }
}
