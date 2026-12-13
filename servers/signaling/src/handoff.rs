//! The dispatcher keeps the SDP and session until the recipient commits.
//! A parked or abandoned receiver cannot pin either beyond the deadline.
use std::sync::{Arc, Mutex, Weak};

use bytes::Bytes;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    time::{Instant, timeout_at},
};

use crate::WebRtcSignalingError as Error;

pub struct ReplyBytes {
    _permit: OwnedSemaphorePermit,
}

struct Sdp {
    text: String,
    _lease: ReplyBytes,
}

impl AsRef<[u8]> for Sdp {
    fn as_ref(&self) -> &[u8] {
        self.text.as_bytes()
    }
}

impl ReplyBytes {
    /// The final Bytes clone, including a buffered HTTP frame, releases the budget.
    pub fn body(self, text: String) -> Bytes {
        Bytes::from_owner(Sdp { text, _lease: self })
    }
}

struct Offer<T> {
    reply: Mutex<Option<(T, ReplyBytes)>>,
    valid: Box<dyn Fn() -> bool + Send + Sync>,
    deadline: Instant,
}

pub struct OpenHandoff<T> {
    offer: Weak<Offer<T>>,
    commit: oneshot::Sender<()>,
}

impl<T> OpenHandoff<T> {
    fn live(&self) -> Result<Arc<Offer<T>>, Error> {
        self.offer
            .upgrade()
            .filter(|offer| Instant::now() < offer.deadline && (offer.valid)())
            .ok_or(Error::Unavailable)
    }

    pub fn take_reply(&mut self) -> Result<(T, ReplyBytes), Error> {
        self.live()?
            .reply
            .lock()
            .unwrap()
            .take()
            .ok_or(Error::Unavailable)
    }

    pub fn claim(self) -> Result<(), Error> {
        let offer = self.live()?;
        if offer.reply.lock().unwrap().is_some() {
            return Err(Error::Unavailable);
        }
        self.commit.send(()).map_err(|_| Error::Unavailable)
    }
}

pub(crate) async fn deliver<T: Send>(
    reply: T,
    size: usize,
    sender: oneshot::Sender<Result<OpenHandoff<T>, Error>>,
    bytes: Arc<Semaphore>,
    deadline: Instant,
    valid: impl Fn() -> bool + Send + Sync + 'static,
) -> bool {
    let Some(permit) = u32::try_from(size)
        .ok()
        .and_then(|n| bytes.try_acquire_many_owned(n).ok())
    else {
        let _ = sender.send(Err(Error::Unavailable));
        return false;
    };
    let offer = Arc::new(Offer {
        reply: Mutex::new(Some((reply, ReplyBytes { _permit: permit }))),
        valid: Box::new(valid),
        deadline,
    });
    let (commit, ack) = oneshot::channel();
    let handoff = OpenHandoff {
        offer: Arc::downgrade(&offer),
        commit,
    };
    if sender.send(Ok(handoff)).is_err() {
        return false;
    }
    let claimed = matches!(timeout_at(deadline, ack).await, Ok(Ok(())));
    drop(offer);
    claimed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn parked_receiver_loses_its_reply_and_releases_budget() {
        let bytes = Arc::new(Semaphore::new(4));
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(deliver(
            "test",
            4,
            tx,
            bytes.clone(),
            Instant::now() + Duration::from_secs(1),
            || true,
        ));
        tokio::task::yield_now().await;
        assert_eq!(bytes.available_permits(), 0);
        assert!(!task.await.unwrap());
        assert_eq!(bytes.available_permits(), 4);
        assert!(rx.await.unwrap().unwrap().take_reply().is_err());
    }

    #[tokio::test]
    async fn unclaimed_drop_revokes_and_a_taken_body_holds_its_own_permit() {
        let bytes = Arc::new(Semaphore::new(4));
        for claim in [false, true] {
            let (tx, rx) = oneshot::channel();
            let task = tokio::spawn(deliver(
                "test",
                4,
                tx,
                bytes.clone(),
                Instant::now() + Duration::from_secs(5),
                || true,
            ));
            let mut handoff = rx.await.unwrap().unwrap();
            let (text, permit) = handoff.take_reply().unwrap();
            assert!(handoff.take_reply().is_err());
            let body = permit.body(text.to_owned());
            if claim {
                handoff.claim().unwrap();
            } else {
                drop(handoff);
            }
            assert_eq!(task.await.unwrap(), claim);
            assert_eq!(bytes.available_permits(), 0);
            drop(body);
            assert_eq!(bytes.available_permits(), 4);
        }
    }
}
