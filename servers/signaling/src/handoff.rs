//! The dispatcher keeps the SDP and session until the recipient commits.
//! A parked or abandoned receiver cannot pin either beyond the deadline.
use std::sync::{Arc, Mutex, Weak};

use bytes::Bytes;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    time::Instant,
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

enum Decision<T> {
    Offered(Option<(T, ReplyBytes)>),
    Claimed,
    Revoked,
}

struct Offer<T> {
    decision: Mutex<Decision<T>>,
    valid: Box<dyn Fn() -> bool + Send + Sync>,
    deadline: Instant,
}

pub struct OpenHandoff<T> {
    offer: Weak<Offer<T>>,
    commit: oneshot::Sender<()>,
}

impl<T> OpenHandoff<T> {
    pub fn take_reply(&mut self) -> Result<(T, ReplyBytes), Error> {
        let offer = self.offer.upgrade().ok_or(Error::Unavailable)?;
        let mut decision = offer.decision.lock().unwrap();
        match &mut *decision {
            Decision::Offered(reply) if (offer.valid)() && Instant::now() < offer.deadline => {
                reply.take().ok_or(Error::Unavailable)
            }
            _ => Err(Error::Unavailable),
        }
    }

    pub fn claim(self) -> Result<(), Error> {
        let offer = self.offer.upgrade().ok_or(Error::Unavailable)?;
        let mut decision = offer.decision.lock().unwrap();
        if !matches!(*decision, Decision::Offered(None))
            || !(offer.valid)()
            || Instant::now() >= offer.deadline
            || self.commit.send(()).is_err()
        {
            return Err(Error::Unavailable);
        }
        *decision = Decision::Claimed;
        Ok(())
    }
}

pub(crate) async fn deliver<T: Send>(
    reply: T,
    size: usize,
    sender: oneshot::Sender<Result<OpenHandoff<T>, Error>>,
    bytes: Arc<Semaphore>,
    deadline: Instant,
    valid: impl Fn() -> bool + Send + Sync + 'static,
    revoked: impl Future<Output = ()> + Send,
) -> bool {
    let Some(permit) = u32::try_from(size)
        .ok()
        .and_then(|n| bytes.try_acquire_many_owned(n).ok())
    else {
        let _ = sender.send(Err(Error::Unavailable));
        return false;
    };
    let offer = Arc::new(Offer {
        decision: Mutex::new(Decision::Offered(Some((
            reply,
            ReplyBytes { _permit: permit },
        )))),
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
    // The wake-up is only a notification. Claim and revocation compete
    // for the same decision even when both futures are ready.
    tokio::select! {
        _ = ack => {}
        _ = tokio::time::sleep_until(deadline) => {}
        _ = revoked => {}
    }
    let mut decision = offer.decision.lock().unwrap();
    if matches!(*decision, Decision::Claimed) {
        true
    } else {
        *decision = Decision::Revoked;
        false
    }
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
            std::future::pending(),
        ));
        tokio::task::yield_now().await;
        assert_eq!(bytes.available_permits(), 0);
        assert!(!task.await.unwrap());
        assert_eq!(bytes.available_permits(), 4);
        assert!(rx.await.unwrap().unwrap().take_reply().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn revocation_ends_an_unclaimed_offer_immediately() {
        let (tx, rx) = oneshot::channel();
        let (revoke, cancelled) = oneshot::channel();
        let deadline = Instant::now() + Duration::from_secs(10);
        let task = tokio::spawn(deliver(
            "test",
            4,
            tx,
            Arc::new(Semaphore::new(4)),
            deadline,
            || true,
            async { cancelled.await.unwrap() },
        ));
        let mut handoff = rx.await.unwrap().unwrap();
        let _reply = handoff.take_reply().unwrap();
        revoke.send(()).unwrap();
        assert!(!task.await.unwrap());
        assert!(Instant::now() < deadline);
        assert!(handoff.claim().is_err());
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
                std::future::pending(),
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
