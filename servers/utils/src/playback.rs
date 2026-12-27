//! Authorized playback entry points can ask the host for a live source.
//! No protocol server receives a routing table, URL or client credential.
use std::{
    fmt,
    ops::{Deref, DerefMut},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{PublicationTracks, StreamDescription, SubscribeRequest, Subscription},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::{
    EndpointInfo, PlaybackOptions, PublicAttributes, PublicationKey, StreamIdentifier,
    TrackSelection,
};
use tokio::sync::SemaphorePermit;

use crate::auth::PlayIntent;

/// FLV and RTMP can open before either codec is known. Once video proves
/// unusable, Auto needs a real companion track within the same discovery
/// window used before committing the FLV header.
pub const FLV_COMPANION_WAIT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFallback<C> {
    Unknown,
    Waiting { until: Instant, video: C },
    Confirmed,
}

impl<C: Copy> AudioFallback<C> {
    pub fn new(known_audio: bool) -> Self {
        if known_audio {
            Self::Confirmed
        } else {
            Self::Unknown
        }
    }

    /// Inspect decoder headers and samples in delivery order. Metadata is
    /// descriptive only. Repeated unsupported video never extends the wait.
    pub fn accepts(
        &mut self,
        options: &PlaybackOptions,
        frame: &MediaFrame,
        unsupported_video: Option<C>,
        now: Instant,
    ) -> Result<bool, C> {
        let tracks = options.tracks();
        if (frame.is_video() && !tracks.video()) || (frame.is_audio() && !tracks.audio()) {
            return Ok(false);
        }
        if let Some(video) = unsupported_video {
            if !tracks.audio() || options.preferred_layer().is_some() {
                return Err(video);
            }
            if matches!(self, Self::Unknown) {
                *self = Self::Waiting {
                    until: now + FLV_COMPANION_WAIT,
                    video,
                };
            }
            return Ok(false);
        }
        if frame.is_audio() {
            *self = Self::Confirmed;
        } else if frame.is_video() && matches!(self, Self::Waiting { .. }) {
            *self = Self::Unknown;
        }
        Ok(true)
    }

    pub fn pending(self) -> Option<(Instant, C)> {
        match self {
            Self::Waiting { until, video } => Some((until, video)),
            _ => None,
        }
    }
}

pub type SourceReply<'a> =
    Pin<Box<dyn Future<Output = StreamCenterResult<Option<SourceLease>>> + Send + 'a>>;
pub type Registration<'a> =
    Pin<Box<dyn Future<Output = StreamCenterResult<SemaphorePermit<'a>>> + Send + 'a>>;

pub trait SourceProvider: Send + Sync {
    /// Only for center commands. Waiting for a source or delivering media
    /// must not occupy a registration slot.
    fn registration(&self, _stream: &StreamIdentifier) -> Option<Registration<'_>> {
        None
    }

    /// Read-only routing check for admission before a possible cold start.
    /// Providers with a limited set of names must report unmapped streams.
    fn is_mapped(&self, _stream: &StreamIdentifier) -> bool {
        true
    }

    /// Hold this exact existing generation. Never start a new source.
    fn retain(&self, key: &PublicationKey) -> StreamCenterResult<Option<SourceLease>>;

    fn acquire<'a>(
        &'a self,
        stream: &'a StreamIdentifier,
        tracks: TrackSelection,
    ) -> SourceReply<'a>;
}

#[must_use = "retain the source until the live consumer releases its subscription"]
pub struct SourceLease {
    key: PublicationKey,
    tracks: Option<PublicationTracks>,
    owner: Box<dyn Send + Sync>,
}

impl SourceLease {
    pub fn new(key: PublicationKey, owner: impl Send + Sync + 'static) -> Self {
        Self {
            key,
            tracks: None,
            owner: Box::new(owner),
        }
    }

    /// A provider may expose sample readiness for multiple consumers sharing
    /// its reservation. The observer must belong to this exact publication.
    pub fn with_tracks(mut self, tracks: PublicationTracks) -> Self {
        self.tracks = Some(tracks);
        self
    }

    pub fn tracks(&self) -> Option<&PublicationTracks> {
        self.tracks.as_ref()
    }

    pub fn key(&self) -> &PublicationKey {
        &self.key
    }
}

impl fmt::Debug for SourceLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceLease")
            .field("publication", &self.key.id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default)]
pub struct Playback(Option<Arc<dyn SourceProvider>>);

impl fmt::Debug for Playback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Playback")
            .field("configured", &self.0.is_some())
            .finish()
    }
}

impl Playback {
    pub fn new(provider: impl SourceProvider + 'static) -> Self {
        Self(Some(Arc::new(provider)))
    }

    async fn registration(
        &self,
        stream: &StreamIdentifier,
    ) -> StreamCenterResult<Option<SemaphorePermit<'_>>> {
        match self
            .0
            .as_ref()
            .and_then(|provider| provider.registration(stream))
        {
            Some(slot) => slot.await.map(Some),
            None => Ok(None),
        }
    }

    /// Inspect the current generation without acquiring a live source.
    pub async fn inspect(
        &self,
        center: &StreamCenterHandle,
        stream: &StreamIdentifier,
        layer: Option<&str>,
    ) -> StreamCenterResult<StreamDescription> {
        let _slot = self.registration(stream).await?;
        center.describe_layer(stream, layer).await
    }

    /// Submit a single prepared request, without changing its generation,
    /// retrying a side effect, or holding the permit during delivery.
    pub async fn register(
        &self,
        center: &StreamCenterHandle,
        request: SubscribeRequest,
    ) -> StreamCenterResult<Subscription> {
        let _slot = self.registration(request.stream_id()).await?;
        center.subscribe(request).await
    }

    pub fn is_mapped(&self, stream: &StreamIdentifier) -> bool {
        self.0
            .as_ref()
            .is_some_and(|provider| provider.is_mapped(stream))
    }

    /// Keep a known live generation for a newly committed consumer.
    pub fn retain(&self, key: &PublicationKey) -> StreamCenterResult<Option<SourceLease>> {
        let Some(provider) = &self.0 else {
            return Ok(None);
        };
        let lease = provider.retain(key)?;
        if lease.as_ref().is_some_and(|source| source.key() != key) {
            return Err(StreamCenterError::PublicationChanged);
        }
        Ok(lease)
    }

    /// Invoke only on initial, authorized live access. Generation-specific
    /// requests, feedback, management and historical retrieval bypass this.
    pub async fn acquire(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
    ) -> StreamCenterResult<Option<SourceLease>> {
        let Some(provider) = &self.0 else {
            return Ok(None);
        };
        let lease = provider.acquire(stream, tracks).await?;
        if lease
            .as_ref()
            .is_some_and(|source| &source.key.stream_id != stream)
        {
            return Err(StreamCenterError::PublicationChanged);
        }
        Ok(lease)
    }

    /// Keep the reservation across SDP construction and subsequent SETUP.
    /// A replacement between acquisition and describe must negotiate anew.
    pub async fn describe(
        &self,
        center: &StreamCenterHandle,
        stream: &StreamIdentifier,
        options: &PlaybackOptions,
    ) -> StreamCenterResult<(StreamDescription, Option<SourceLease>)> {
        // A named layer cannot be negotiated from audio alone. Keep the
        // optional audio track in the actual description and subscription.
        let required = if options.preferred_layer().is_some() {
            TrackSelection::VideoOnly
        } else {
            options.tracks()
        };
        let lease = self.acquire(stream, required).await?;
        let desc = self
            .inspect(center, stream, options.preferred_layer())
            .await?;
        if lease
            .as_ref()
            .is_some_and(|source| source.key().id != desc.snapshot.publication_id)
        {
            return Err(StreamCenterError::PublicationChanged);
        }
        Ok((desc, lease))
    }

    /// The caller applies the request and grant deadline to this entire
    /// operation. A late response can only drop the two owned resources.
    pub async fn subscribe(
        &self,
        center: &StreamCenterHandle,
        protocol: PlayProtocol,
        intent: PlayIntent,
        endpoint: EndpointInfo,
        attributes: PublicAttributes,
    ) -> StreamCenterResult<LiveSubscription> {
        let lease = self
            .acquire(&intent.stream, intent.options.tracks())
            .await?;
        let mut request = match &lease {
            Some(source) => {
                SubscribeRequest::same_publication(protocol, source.key.clone(), intent.options)
            }
            None => SubscribeRequest::current(protocol, intent.stream, intent.options),
        };
        request.endpoint = endpoint;
        request.attributes = attributes;
        let subscription = self.register(center, request).await?;
        LiveSubscription::try_new(subscription, lease)
    }
}

/// Field order releases the registration before its source on early drop.
pub struct LiveSubscription {
    subscription: Subscription,
    _owner: Option<Box<dyn Send + Sync>>,
}

impl fmt::Debug for LiveSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveSubscription")
            .field("id", &self.subscription.id())
            .finish_non_exhaustive()
    }
}

impl LiveSubscription {
    /// Negotiated protocols may have acquired the source before describing
    /// the tracks. Once bound, the subscription owns the definitive key.
    pub fn try_new(
        subscription: Subscription,
        lease: Option<SourceLease>,
    ) -> StreamCenterResult<Self> {
        if lease
            .as_ref()
            .is_some_and(|source| source.key() != subscription.publication())
        {
            return Err(StreamCenterError::PublicationChanged);
        }
        Ok(Self {
            subscription,
            _owner: lease.map(|source| source.owner),
        })
    }

    pub async fn close(self) -> StreamCenterResult<()> {
        self.subscription.close().await
    }
}

impl Deref for LiveSubscription {
    type Target = Subscription;
    fn deref(&self) -> &Self::Target {
        &self.subscription
    }
}

impl DerefMut for LiveSubscription {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.subscription
    }
}
