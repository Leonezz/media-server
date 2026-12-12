pub mod errors;

use errors::{ServiceBusError, ServiceBusResult};
use std::{
    any::{Any, TypeId, type_name},
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{mpsc, oneshot};

/// Marker trait for strongly-typed cross-server request/response pairs.
pub trait ServiceRequest: Send + 'static {
    type Response: Send + 'static;
}

/// Incoming call delivered to a registered service handler.
pub struct ServiceCall<R: ServiceRequest> {
    pub request: R,
    responder: oneshot::Sender<R::Response>,
}

impl<R: ServiceRequest> ServiceCall<R> {
    /// Complete the call by sending a response back to the caller.
    pub fn respond(self, response: R::Response) -> Result<(), R::Response> {
        self.responder.send(response)
    }

    /// Split the call into its request payload and raw oneshot responder.
    pub fn into_parts(self) -> (R, oneshot::Sender<R::Response>) {
        (self.request, self.responder)
    }
}

impl<R: ServiceRequest + fmt::Debug> fmt::Debug for ServiceCall<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceCall")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

type Registry = Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>;

/// A handler owns its registration, including during partial startup and cancellation.
/// The registry lock protects only short map operations and is never held across an await.
pub struct ServiceReceiver<R: ServiceRequest> {
    rx: mpsc::UnboundedReceiver<ServiceCall<R>>,
    owner: mpsc::WeakUnboundedSender<ServiceCall<R>>,
    registry: Weak<Registry>,
}

impl<R: ServiceRequest> ServiceReceiver<R> {
    pub async fn recv(&mut self) -> Option<ServiceCall<R>> {
        self.rx.recv().await
    }
}

impl<R: ServiceRequest> Drop for ServiceReceiver<R> {
    fn drop(&mut self) {
        let (Some(registry), Some(owner)) = (self.registry.upgrade(), self.owner.upgrade()) else {
            return;
        };
        let mut guard = registry.lock().expect("service registry poisoned");
        let key = TypeId::of::<R>();
        if guard
            .get(&key)
            .and_then(|tx| tx.downcast_ref::<mpsc::UnboundedSender<ServiceCall<R>>>())
            .is_some_and(|current| current.same_channel(&owner))
        {
            guard.remove(&key);
        }
    }
}

/// Lightweight, protocol-agnostic in-process service bus for cross-server communication
/// (e.g., `http-server` WHIP/WHEP routes invoking `webrtc-server`, or REST admin APIs).
///
/// Cloning `ServiceBus` is cheap and shares the same underlying service registry.
#[derive(Clone, Default)]
pub struct ServiceBus {
    services: Arc<Registry>,
}

impl fmt::Debug for ServiceBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceBus").finish_non_exhaustive()
    }
}

impl ServiceBus {
    pub fn new() -> Self {
        Self {
            services: Arc::default(),
        }
    }

    /// Register a handler channel for request type `R`.
    pub async fn register<R: ServiceRequest>(&self) -> ServiceBusResult<ServiceReceiver<R>> {
        let mut guard = self.services.lock().expect("service registry poisoned");
        let type_id = TypeId::of::<R>();
        if guard.contains_key(&type_id) {
            return Err(ServiceBusError::DuplicateService(type_name::<R>()));
        }
        let (tx, rx) = mpsc::unbounded_channel::<ServiceCall<R>>();
        let owner = tx.downgrade();
        guard.insert(type_id, Box::new(tx));
        Ok(ServiceReceiver {
            rx,
            owner,
            registry: Arc::downgrade(&self.services),
        })
    }

    /// Unregister the handler for request type `R`. Returns `true` if a handler was removed.
    pub async fn unregister<R: ServiceRequest>(&self) -> bool {
        self.services
            .lock()
            .expect("service registry poisoned")
            .remove(&TypeId::of::<R>())
            .is_some()
    }

    /// Check whether a handler is currently registered for request type `R`.
    pub async fn has_service<R: ServiceRequest>(&self) -> bool {
        self.services
            .lock()
            .expect("service registry poisoned")
            .contains_key(&TypeId::of::<R>())
    }

    /// Send a request of type `R` to the registered server and await its response.
    pub async fn request<R: ServiceRequest>(&self, request: R) -> ServiceBusResult<R::Response> {
        let sender = {
            let guard = self.services.lock().expect("service registry poisoned");
            let erased = guard
                .get(&TypeId::of::<R>())
                .ok_or_else(|| ServiceBusError::ServiceNotFound(type_name::<R>()))?;
            erased
                .downcast_ref::<mpsc::UnboundedSender<ServiceCall<R>>>()
                .expect("ServiceBus type map invariant violated")
                .clone()
        };

        let (resp_tx, resp_rx) = oneshot::channel();
        sender
            .send(ServiceCall {
                request,
                responder: resp_tx,
            })
            .map_err(|_| ServiceBusError::ChannelClosed(type_name::<R>()))?;

        resp_rx
            .await
            .map_err(|_| ServiceBusError::ResponseDropped(type_name::<R>()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockWhipOffer {
        sdp: String,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct MockWhipAnswer {
        session_id: String,
        sdp: String,
    }

    impl ServiceRequest for MockWhipOffer {
        type Response = MockWhipAnswer;
    }

    #[tokio::test]
    async fn test_service_bus_request_response() {
        let bus = ServiceBus::new();
        assert!(!bus.has_service::<MockWhipOffer>().await);

        let mut rx = bus.register::<MockWhipOffer>().await.unwrap();
        assert!(bus.has_service::<MockWhipOffer>().await);
        assert!(matches!(
            bus.register::<MockWhipOffer>().await,
            Err(ServiceBusError::DuplicateService(_))
        ));

        let server_task = tokio::spawn(async move {
            if let Some(call) = rx.recv().await {
                let answer = MockWhipAnswer {
                    session_id: "sess-1".to_string(),
                    sdp: format!("answer-for:{}", call.request.sdp),
                };
                call.respond(answer).unwrap();
            }
        });

        let caller_bus = bus.clone();
        let resp = caller_bus
            .request(MockWhipOffer {
                sdp: "v=0".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(
            resp,
            MockWhipAnswer {
                session_id: "sess-1".to_string(),
                sdp: "answer-for:v=0".to_string(),
            }
        );

        server_task.await.unwrap();
        assert!(!bus.has_service::<MockWhipOffer>().await);
        assert!(matches!(
            bus.request(MockWhipOffer {
                sdp: "v=0".to_string(),
            })
            .await,
            Err(ServiceBusError::ServiceNotFound(_))
        ));
    }

    #[tokio::test]
    async fn test_service_bus_closed_handler_and_response_dropped() {
        let bus = ServiceBus::new();
        let rx = bus.register::<MockWhipOffer>().await.unwrap();
        drop(rx);

        assert!(matches!(
            bus.request(MockWhipOffer {
                sdp: "v=0".to_string(),
            })
            .await,
            Err(ServiceBusError::ServiceNotFound(_))
        ));

        let old = bus.register::<MockWhipOffer>().await.unwrap();
        assert!(bus.unregister::<MockWhipOffer>().await);
        let mut rx = bus.register::<MockWhipOffer>().await.unwrap();
        drop(old);
        assert!(bus.has_service::<MockWhipOffer>().await);
        let handler = tokio::spawn(async move {
            let call = rx.recv().await.unwrap();
            drop(call);
        });

        assert!(matches!(
            bus.request(MockWhipOffer {
                sdp: "v=0".to_string(),
            })
            .await,
            Err(ServiceBusError::ResponseDropped(_))
        ));
        handler.await.unwrap();
    }
}
