//! One checked protocol choice determines the transport, the tap and the
//! type of the byte stream. The supervisor owns stop, cancellation and EOF.
use super::*;
use analyzer_inputs::protocols;
use moq_client::{client::MoqCertVerification, url::MoqTargetUrl};
use rtsp_client::url::RtspTargetUrl;
use std::pin::Pin;

type CaptureTask = Pin<Box<dyn Future<Output = Result<(), CaptureFailure>> + Send>>;

// Bind the validated endpoint to its driver before a feed or task exists.
// The supervisor supplies only the resources owned by this capture.
type PreparedPull = Box<dyn FnOnce(Pull) -> CaptureTask>;

fn bind<T: 'static, F>(target: T, run: fn(T, Pull) -> F) -> PreparedPull
where
    F: Future<Output = Result<(), CaptureFailure>> + Send + 'static,
{
    Box::new(move |pull| Box::pin(run(target, pull)))
}

#[derive(Clone, Copy)]
pub(super) struct Driver {
    pub protocol: LiveProtocol,
    pub prepare: fn(String, Url) -> LiveCaptureResult<PreparedPull>,
}
pub(super) struct Pull {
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
        prepare: |_, url| Ok(bind(url, http_flv)),
    },
    Driver {
        protocol: protocols::HTTP_FMP4,
        prepare: |_, url| Ok(bind(url, http_fmp4)),
    },
    Driver {
        protocol: protocols::HTTP_TS,
        prepare: |_, url| Ok(bind(url, http_ts)),
    },
    Driver {
        protocol: protocols::HLS,
        prepare: |_, url| Ok(bind(url, hls)),
    },
    Driver {
        protocol: protocols::DASH,
        prepare: |_, url| Ok(bind(url, dash)),
    },
    Driver {
        protocol: protocols::RTMP,
        prepare: |raw, _| Ok(bind(raw, rtmp)),
    },
    Driver {
        protocol: protocols::RTSP,
        prepare: |raw, _| {
            let target = RtspTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, rtsp))
        },
    },
    Driver {
        protocol: protocols::MOQ,
        prepare: |raw, _| {
            let target = MoqTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, moq))
        },
    },
    Driver {
        protocol: protocols::SRT,
        prepare: |raw, _| {
            let target = srt_proto::SrtTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, srt))
        },
    },
    Driver {
        protocol: protocols::RIST,
        prepare: |raw, _| {
            let target = rist_proto::RistTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, rist))
        },
    },
];

async fn http_flv(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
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

async fn http_fmp4(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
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

async fn http_ts(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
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
        mpegts_client::HttpTsClient::<NativeHttp1Backend>::new(mpegts_client::HttpTsClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::HttpTs,
        strip,
    )
}

async fn hls(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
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

async fn dash(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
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

async fn rtmp(url: String, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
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

async fn rtsp(target: RtspTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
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
        .pull_target(target, &mut sink, control)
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

async fn moq(target: MoqTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        control_rx,
        moq_verification,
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
        .pull_target(target, sink, Some(control_rx))
        .await,
        CaptureFailure::Moq,
        strip,
    )
}

async fn srt(target: srt_proto::SrtTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = MpegTsOnlyTap {
        inner: CaptureWriter(feed),
        strip,
    };
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        srt_client::SrtClient::new(srt_client::SrtClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull_target(target, &mut sink, control)
        .await,
        CaptureFailure::Srt,
        strip,
    )
}

async fn rist(target: rist_proto::RistTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = MpegTsOnlyTap {
        inner: CaptureWriter(feed),
        strip,
    };
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        rist_client::RistClient::new(rist_client::RistClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull_target(target, &mut sink, control)
        .await,
        CaptureFailure::Rist,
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
