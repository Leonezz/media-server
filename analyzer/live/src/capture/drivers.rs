//! One checked protocol choice determines the transport, the tap and the
//! type of the byte stream. The supervisor owns stop, cancellation and EOF.
use super::*;
use analyzer_inputs::protocols;
use moq_client::client::MoqCertVerification;
use std::pin::Pin;

type CaptureTask = Pin<Box<dyn Future<Output = Result<(), CaptureFailure>> + Send>>;

#[derive(Clone, Copy)]
pub(super) struct Driver {
    pub protocol: LiveProtocol,
    pub run: fn(Pull) -> CaptureTask,
}
pub(super) struct Pull {
    pub url: String,
    pub parsed_url: Url,
    pub strip: bool,
    pub moq_verification: MoqCertVerification,
    pub feed: Arc<Feed>,
    pub control_rx: mpsc::Receiver<ClientControl>,
}
/// A protocol identity must select exactly one implementation, even when
/// two different schemes happen to reach the same client.
fn checked(drivers: &[Driver]) -> Result<&[Driver], analyzer_core::Key> {
    for (i, driver) in drivers.iter().enumerate() {
        if drivers[..i]
            .iter()
            .any(|d| d.protocol.id == driver.protocol.id)
        {
            return Err(driver.protocol.id);
        }
    }
    Ok(drivers)
}

pub(super) fn installed() -> &'static [Driver] {
    checked(DRIVERS).expect("built-in capture protocol IDs must be unique")
}

const DRIVERS: &[Driver] = &[
    Driver {
        protocol: protocols::HTTP_FLV,
        run: |pull| Box::pin(http_flv(pull)),
    },
    Driver {
        protocol: protocols::HTTP_FMP4,
        run: |pull| Box::pin(http_fmp4(pull)),
    },
    Driver {
        protocol: protocols::HLS,
        run: |pull| Box::pin(hls(pull)),
    },
    Driver {
        protocol: protocols::DASH,
        run: |pull| Box::pin(dash(pull)),
    },
    Driver {
        protocol: protocols::RTMP,
        run: |pull| Box::pin(rtmp(pull)),
    },
    Driver {
        protocol: protocols::RTSP,
        run: |pull| Box::pin(rtsp(pull)),
    },
    Driver {
        protocol: protocols::MOQ,
        run: |pull| Box::pin(moq(pull)),
    },
];

async fn http_flv(pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        parsed_url,
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);

    let client = HttpFlvClient::<NativeHttp1Backend>::new(HttpFlvClientConfig {
        session,
        ..Default::default()
    });
    let result = if strip {
        client
            .with_tap(FlvTagsOnly(tap))
            .pull(&parsed_url, &mut sink, control)
            .await
    } else {
        client
            .with_tap(tap)
            .pull(&parsed_url, &mut sink, control)
            .await
    };
    capture_result(result, CaptureFailure::HttpFlv, strip)
}

async fn http_fmp4(pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        parsed_url,
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        HttpFmp4Client::<NativeHttp1Backend>::new(HttpFmp4ClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::HttpFmp4,
        strip,
    )
}

async fn hls(pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        parsed_url,
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::Hls,
        strip,
    )
}

async fn dash(pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        parsed_url,
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        DashClient::<NativeHttp1Backend>::new(DashClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::Dash,
        strip,
    )
}

async fn rtmp(pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        url,
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        RtmpClient::new(RtmpClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull(&url, &mut sink, control)
        .await,
        CaptureFailure::Rtmp,
        strip,
    )
}

async fn rtsp(pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        url,
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        RtspClient::new(RtspClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull(&url, &mut sink, control)
        .await,
        CaptureFailure::Rtsp,
        strip,
    )
}

/// Check the complete list before allocating the capture or opening a socket.
/// A malformed rotation pin must never be silently dropped.
pub(super) fn moq_verification(
    protocol: LiveProtocol,
    hashes: Vec<String>,
) -> LiveCaptureResult<MoqCertVerification> {
    if hashes.is_empty() {
        return Ok(MoqCertVerification::SystemRoots);
    }
    if !supports_certificate_pins(protocol) {
        return Err(LiveCaptureError::CertificatePinsUnsupported);
    }
    for (i, hash) in hashes.iter().enumerate() {
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(LiveCaptureError::InvalidCertificatePin { index: i + 1 });
        }
    }
    Ok(MoqCertVerification::PinnedSha256Hex(hashes))
}

async fn moq(pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        url,
        strip,
        feed,
        control_rx,
        moq_verification,
        ..
    } = pull;
    let sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    capture_result(
        MoqClient::new(MoqClientConfig {
            session,
            cert_verification: moq_verification,
            ..Default::default()
        })
        .with_tap(tap)
        .pull_into_sink(&url, sink, Some(control_rx))
        .await,
        CaptureFailure::Moq,
        strip,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn moq_verification_requires_each_pin_and_defaults_to_system_roots() {
        assert!(matches!(
            moq_verification(protocols::MOQ, vec![]).unwrap(),
            MoqCertVerification::SystemRoots
        ));
        let hashes = vec!["aB".repeat(32), "F4".repeat(32)];
        assert!(matches!(
            moq_verification(protocols::MOQ, hashes.clone()).unwrap(),
            MoqCertVerification::PinnedSha256Hex(h) if h == hashes
        ));
        assert!(matches!(
            moq_verification(protocols::HLS, hashes.clone()),
            Err(LiveCaptureError::CertificatePinsUnsupported)
        ));
        for invalid in [
            String::new(),
            "0".repeat(63),
            "0".repeat(65),
            "g".repeat(64),
        ] {
            assert!(matches!(
                moq_verification(protocols::MOQ, vec![hashes[0].clone(), invalid]),
                Err(LiveCaptureError::InvalidCertificatePin { index: 2 })
            ));
        }
    }

    #[test]
    fn installation_rejects_duplicate_ids_but_allows_shared_schemes() {
        assert!(checked(&[]).unwrap().is_empty());
        assert_eq!(checked(&DRIVERS[..2]).unwrap().len(), 2);
        let one = DRIVERS[0];
        let alias = Driver {
            protocol: LiveProtocol {
                schemes: &["variant"],
                ..one.protocol
            },
            ..one
        };
        assert_eq!(checked(&[one, alias]).err(), Some(one.protocol.id));
    }
}
