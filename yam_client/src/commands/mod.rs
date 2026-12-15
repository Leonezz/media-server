pub mod matrix;
pub mod pipe;
pub mod pull;
pub mod push;
pub mod turn;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(crate) fn spawn_ctrl_c_cancel(cancel: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel.cancel();
        }
    })
}

fn reject_tap_out(
    global: &crate::cli::GlobalOpts,
    command: &str,
) -> crate::errors::ClientResult<()> {
    if global.tap_out.is_some() {
        return Err(crate::errors::ClientError::InvalidArgument(format!(
            "--tap-out is not supported by {command}"
        )));
    }
    Ok(())
}
