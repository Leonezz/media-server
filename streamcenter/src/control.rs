use std::{any::Any, fmt, sync::Arc};

/// Protocol-domain-specific opaque control payload.
///
/// `stream-center` routes this message between subscribers and publishers without
/// knowing or depending on any concrete protocol control types.
#[derive(Clone)]
pub struct OpaqueControl {
    pub domain: &'static str,
    pub payload: Arc<dyn Any + Send + Sync>,
}

impl OpaqueControl {
    pub fn new<T: Any + Send + Sync + 'static>(domain: &'static str, payload: T) -> Self {
        Self {
            domain,
            payload: Arc::new(payload),
        }
    }

    pub fn downcast_ref<T: Any + Send + Sync + 'static>(&self) -> Option<&T> {
        self.payload.downcast_ref::<T>()
    }
}

impl fmt::Debug for OpaqueControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpaqueControl")
            .field("domain", &self.domain)
            .finish_non_exhaustive()
    }
}

/// Abstract reverse control message sent from subscribers toward a stream publisher.
#[derive(Debug, Clone)]
pub enum StreamControl {
    /// Cross-protocol minimum common semantics (e.g., WHEP requesting an IDR frame from WHIP/RTSP).
    RequestKeyFrame,
    /// Targeted keyframe request for a specific Simulcast `rid` layer.
    RequestLayerKeyFrame { layer_id: String },
    /// Protocol-domain-specific control payload understood only by the originating/receiving domain.
    Opaque(OpaqueControl),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct MockWebRtcFeedback {
        ssrc: u32,
        is_pli: bool,
    }

    #[test]
    fn test_opaque_control_downcast() {
        let ctrl = OpaqueControl::new(
            "webrtc",
            MockWebRtcFeedback {
                ssrc: 0x1234_5678,
                is_pli: true,
            },
        );
        assert_eq!(ctrl.domain, "webrtc");
        assert_eq!(
            ctrl.downcast_ref::<MockWebRtcFeedback>(),
            Some(&MockWebRtcFeedback {
                ssrc: 0x1234_5678,
                is_pli: true,
            })
        );
        assert_eq!(ctrl.downcast_ref::<u32>(), None);
    }
}
