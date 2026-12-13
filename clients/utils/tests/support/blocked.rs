//! A fixture for real client/server tests. The first accepted frame signals
//! the test and never flushes. No sleeps or socket timing assumptions.
use client_utils::{
    errors::ClientUtilsError,
    sink::{FrameSink, SequencedMediaFrame},
};
use tokio::sync::oneshot;

pub fn blocked_sink() -> (impl FrameSink, oneshot::Receiver<u64>) {
    let (entered, ready) = oneshot::channel();
    let sink = futures::sink::unfold(entered, |entered, item: SequencedMediaFrame| async move {
        let _ = entered.send(item.frame_seq);
        std::future::pending::<Result<oneshot::Sender<u64>, ClientUtilsError>>().await
    });
    (Box::pin(sink), ready)
}
