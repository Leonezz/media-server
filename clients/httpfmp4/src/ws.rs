//! WebSocket pull transport for `ws://` and `wss://` fMP4 streams built on `client_utils::ws`.

use std::time::{Duration, Instant};

use client_utils::{
    errors::ClientUtilsError,
    http::HttpClientConfig,
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions, settle_delivery,
    },
    tap::WireTap,
    ws::WsClientConnection,
};
use mp4_adapter::live::Fmp4StreamDemuxConfig;
use tokio::sync::mpsc;
use url::Url;

use crate::{
    client::HttpFmp4PullReport,
    engine::HttpFmp4DemuxEngine,
    errors::{HttpFmp4ClientError, HttpFmp4ClientResult},
    segmented::{
        DEMUX_CHUNK_STEP_BYTES, SegmentedControlState, drain_delivery_interruptible,
        offer_decoded_prefix, recv_control,
    },
};

#[allow(clippy::too_many_arguments)]
pub(crate) async fn pull_ws<S: FrameSink, T: WireTap>(
    url: &Url,
    http_cfg: &HttpClientConfig,
    session: &SessionOptions,
    demux_cfg: Fmp4StreamDemuxConfig,
    read_idle_timeout: Duration,
    extra_headers: &[(String, String)],
    mut tap: T,
    sink: &mut S,
    mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
) -> HttpFmp4ClientResult<HttpFmp4PullReport> {
    let mut ws = match WsClientConnection::connect(
        url,
        http_cfg,
        session,
        read_idle_timeout,
        extra_headers,
        &mut tap,
        &mut control_rx,
    )
    .await
    {
        Ok(conn) => conn,
        Err(ClientUtilsError::HttpStatus { status, .. }) => {
            return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status });
        }
        Err(ClientUtilsError::Io(io)) if io.kind() == std::io::ErrorKind::TimedOut => {
            return Err(HttpFmp4ClientError::ReadIdleTimeout(read_idle_timeout));
        }
        Err(e) => return Err(e.into()),
    };
    let response_head = ws.response_head().clone();
    let mut demux = HttpFmp4DemuxEngine::new(demux_cfg);
    demux.sequencer_mut().bind(&tap);
    let mut batch = Vec::with_capacity(16);
    let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
    let mut ctrl_state = SegmentedControlState::default();

    let result: HttpFmp4ClientResult<()> = async {
        'body: loop {
            if session.cancellation.is_cancelled() {
                return Err(ClientUtilsError::Cancelled.into());
            }
            while let Some(chunk) = ws.poll_buffered_binary(&mut tap, demux.sequencer_mut()).await? {
                for piece in chunk.chunks(DEMUX_CHUNK_STEP_BYTES) {
                    batch.clear();
                    let had_info = demux.file_info().is_some();
                    let push_res = demux.push_bytes(piece, Instant::now(), &mut tap, &mut batch);
                    if !had_info
                        && let Some(info) = demux.file_info()
                        && info.video_codec.is_some()
                    {
                        delivery.set_video_track(true);
                    }
                    if !offer_decoded_prefix(
                        push_res,
                        &mut delivery,
                        &mut batch,
                        session,
                        &mut control_rx,
                        &mut ctrl_state,
                    )
                    .await?
                    {
                        break 'body;
                    }
                }
            }
            if ws.is_eof() {
                demux.finish_eof()?;
                break 'body;
            }
            let read_ok = {
                let read = ws.read_more();
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        _ = session.cancellation.cancelled() => {
                            return Err(ClientUtilsError::Cancelled.into());
                        }
                        command = recv_control(&mut control_rx) => {
                            if let Some(cmd) = command {
                                ctrl_state.record_control(cmd);
                                if ctrl_state.is_stopped() {
                                    break 'body;
                                }
                            }
                        }
                        result = delivery.progress() => {
                            if result? == DeliveryProgress::ConsumerClosed {
                                break 'body;
                            }
                        }
                        result = &mut read => break result.map_err(|e| match e {
                            ClientUtilsError::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => {
                                HttpFmp4ClientError::ReadIdleTimeout(read_idle_timeout)
                            }
                            other => other.into(),
                        })?,
                    }
                }
            };
            if !read_ok {
                demux.finish_eof()?;
                break 'body;
            }
        }
        Ok(())
    }
    .await;

    let drained =
        drain_delivery_interruptible(&mut delivery, session, &mut control_rx, &mut ctrl_state)
            .await;
    settle_delivery("wsfmp4.drain", result, drained)?;

    Ok(HttpFmp4PullReport {
        final_url: url.clone(),
        response_head,
        file_info: demux.file_info().cloned(),
        boxes_received: demux.boxes_received(),
        frames_emitted: demux.frames_emitted(),
        bytes_received: demux.bytes_received(),
    })
}
