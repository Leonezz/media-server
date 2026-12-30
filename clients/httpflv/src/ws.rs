//! WebSocket pull transport for `ws://` and `wss://` FLV streams built on `client_utils::ws`.

use std::time::Instant;

use client_utils::{
    errors::ClientUtilsError,
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, settle_delivery},
    tap::WireTap,
    ws::WsClientConnection,
};
use tokio::sync::mpsc;
use url::Url;

use crate::{
    client::{HttpFlvClientConfig, HttpFlvPullReport},
    engine::FlvStreamDemuxEngine,
    errors::{HttpFlvClientError, HttpFlvClientResult},
};

pub(crate) async fn pull_ws<S: FrameSink, T: WireTap>(
    url: &Url,
    config: &HttpFlvClientConfig,
    mut tap: T,
    sink: &mut S,
    mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
) -> HttpFlvClientResult<HttpFlvPullReport> {
    let mut ws = match WsClientConnection::connect(
        url,
        &config.http,
        &config.session,
        config.read_idle_timeout,
        config.extra_headers.as_slice(),
        &mut tap,
        &mut control_rx,
    )
    .await
    {
        Ok(conn) => conn,
        Err(ClientUtilsError::HttpStatus { status, .. }) => {
            return Err(HttpFlvClientError::UnexpectedHttpStatus { status });
        }
        Err(ClientUtilsError::Io(io)) if io.kind() == std::io::ErrorKind::TimedOut => {
            return Err(HttpFlvClientError::ReadIdleTimeout(
                config.read_idle_timeout,
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let response_head = ws.response_head().clone();
    let mut demux = FlvStreamDemuxEngine::new(config.demux);
    demux.sequencer_mut().bind(&tap);
    let mut batch = Vec::with_capacity(8);
    let mut delivery = DeliveryDriver::new(sink, config.session.delivery, true)?;

    let read_body = async {
        loop {
            while let Some(chunk) = ws
                .poll_buffered_binary(&mut tap, demux.sequencer_mut())
                .await?
            {
                let awaiting_header = demux.flv_header().is_none();
                let decoded = demux.push_bytes(&chunk, Instant::now(), &mut tap, &mut batch);
                if awaiting_header && demux.flv_header().is_some_and(|h| h.has_video()) {
                    delivery.set_video_track(true);
                }
                let offered = async {
                    for item in batch.drain(..) {
                        while !delivery.can_accept(&item) {
                            if delivery.progress().await? == DeliveryProgress::ConsumerClosed {
                                return Ok(false);
                            }
                        }
                        delivery.offer(item)?;
                    }
                    Ok(true)
                }
                .await;
                if !settle_delivery("wsflv.prefix", decoded, offered)? {
                    return Ok(());
                }
            }
            if ws.is_eof() {
                return demux.finish_eof();
            }
            let read_ok = {
                let read = ws.read_more();
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        result = delivery.progress() => {
                            if result? == DeliveryProgress::ConsumerClosed {
                                return Ok(());
                            }
                        }
                        result = &mut read => break result.map_err(|e| match e {
                            ClientUtilsError::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => {
                                HttpFlvClientError::ReadIdleTimeout(config.read_idle_timeout)
                            }
                            other => other.into(),
                        })?,
                    }
                }
            };
            if !read_ok {
                return demux.finish_eof();
            }
        }
    };

    let upstream = config
        .session
        .until_stopped(&mut control_rx, read_body)
        .await;
    if !matches!(upstream, Ok(None)) {
        let drained = config
            .session
            .until_stopped(&mut control_rx, delivery.drain(false))
            .await;
        match settle_delivery("wsflv.drain", upstream.map(drop), drained.map(drop)) {
            Err(HttpFlvClientError::ClientUtils(ClientUtilsError::Cancelled))
                if config.session.cancellation.is_cancelled() => {}
            result => result?,
        }
    }
    Ok(HttpFlvPullReport {
        final_url: url.clone(),
        response_head,
        flv_header: demux.flv_header(),
        tags_received: demux.tags_received(),
        frames_emitted: demux.frames_emitted(),
        bytes_received: demux.bytes_received(),
    })
}
