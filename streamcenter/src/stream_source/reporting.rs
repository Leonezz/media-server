//! Only approved, bounded classifications enter the media event schema.
//! An arbitrary protocol label can contain private transport information.
use std::sync::Arc;

use media_event_dispatch::Commit;
use media_events::{Consumer, Publisher, SubscriptionInfo, Versioned};

use crate::{
    errors::StreamCenterResult,
    stream_center::{Charged, charge_rows},
};

use super::{PlayProtocol, PublishProtocol, StreamSource};

impl StreamSource {
    /// Called only after a committed timeline change, never per packet.
    pub(super) fn commit_tracks(&self) {
        self.state.update(
            |state| {
                let tracks = self.timeline.primary_tracks();
                let layers = &self.timeline.snapshot.layers;
                if state.layers.as_ref() != layers {
                    state.layers = Arc::new(layers.clone());
                } else if state.tracks == tracks {
                    // The unlayered fallback can change while a RID is selected.
                    return None;
                }
                state.tracks = tracks.clone();
                Some((tracks, state.layers.clone()))
            },
            |commit, (tracks, layers)| {
                self.timeline.notify_primary();
                commit.tracks_changed(&self.key, tracks, layers);
            },
        );
    }

    pub(super) fn commit_subscriptions(&self, report: impl FnOnce(Commit<'_>, usize)) {
        self.state.commit(
            |state| {
                state.subscriptions = self.subscribers.len();
                state.subscriptions
            },
            report,
        );
    }

    /// Executed in the source FIFO, after previously accepted cleanups. No
    /// subscriber index is duplicated or copied on the media/registration path.
    pub(super) fn subscription_list(
        &self,
    ) -> StreamCenterResult<Charged<Versioned<Vec<SubscriptionInfo>>>> {
        let permit = charge_rows(
            &self.reply_bytes,
            self.subscribers.len(),
            size_of::<SubscriptionInfo>(),
        )?;
        let value = self
            .subscribers
            .values()
            .map(|handler| SubscriptionInfo {
                id: handler.id,
                consumer: (&handler.play_protocol).into(),
            })
            .collect();
        Ok((
            Versioned {
                revision: self.state.revision(),
                value,
            },
            permit,
        ))
    }
}

impl From<&PublishProtocol> for Publisher {
    fn from(protocol: &PublishProtocol) -> Self {
        match protocol {
            PublishProtocol::RTMP => Self::Rtmp,
            PublishProtocol::RTSP => Self::Rtsp,
            PublishProtocol::WebRTC => Self::WebRtc,
            PublishProtocol::MoQ => Self::Moq,
            PublishProtocol::CmafIngest => Self::CmafIngest,
            PublishProtocol::SRT => Self::Srt,
            PublishProtocol::RIST => Self::Rist,
            PublishProtocol::Gb28181 => Self::Gb28181,
            PublishProtocol::Relay(session) => Self::RelayPull(*session),
            PublishProtocol::Custom(_) => Self::Other,
        }
    }
}

impl From<&PlayProtocol> for Consumer {
    fn from(protocol: &PlayProtocol) -> Self {
        match protocol {
            PlayProtocol::RTMP => Self::Rtmp,
            PlayProtocol::HTTPFLV => Self::HttpFlv,
            PlayProtocol::HTTPFMP4 => Self::HttpFmp4,
            PlayProtocol::CmafPackager => Self::CmafPackager,
            PlayProtocol::RTSP => Self::Rtsp,
            PlayProtocol::WebRTC => Self::WebRtc,
            PlayProtocol::MoQ => Self::Moq,
            PlayProtocol::SRT => Self::Srt,
            PlayProtocol::RIST => Self::Rist,
            PlayProtocol::Relay(session) => Self::RelayPush(*session),
            PlayProtocol::Custom(_) => Self::Other,
        }
    }
}
