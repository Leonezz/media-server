pub mod protocol;

/// Failure binding a locally chosen UDP port or a consecutive even/odd pair.
#[derive(Debug)]
pub struct RandomUdpBindError {
    pub attempt: u8,
    pub even: u16,
    pub source: std::io::Error,
}

impl std::fmt::Display for RandomUdpBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "random UDP bind failed on attempt {}", self.attempt)
    }
}

impl std::error::Error for RandomUdpBindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Only for a fresh, random local allocation. The closure must drop any
/// partially bound pair on error. Explicit ports and connect errors are
/// outside this retry policy. No socket implementation or runtime is assumed.
pub async fn bind_random_even_udp<T, F>(
    mut bind: impl FnMut(u16) -> F,
) -> Result<T, RandomUdpBindError>
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    let mut choice = UdpBindAttempt::start(0);
    loop {
        match bind(choice.port).await {
            Ok(bound) => return Ok(bound),
            Err(error) if choice.retry(&error) => {}
            Err(source) => {
                return Err(RandomUdpBindError {
                    attempt: choice.number,
                    even: choice.port,
                    source,
                });
            }
        }
    }
}

struct UdpBindAttempt {
    number: u8,
    port: u16,
    random: bool,
}

impl UdpBindAttempt {
    fn random_even() -> u16 {
        rand::random_range(10_000u16..65_000) & !1
    }

    fn start(port: u16) -> Self {
        Self {
            number: 1,
            port: if port == 0 { Self::random_even() } else { port },
            random: port == 0,
        }
    }

    fn retry(&mut self, source: &std::io::Error) -> bool {
        const MAX_ATTEMPTS: u8 = 48;
        if !self.random || self.number >= MAX_ATTEMPTS || !random_udp_port_unavailable(source) {
            return false;
        }
        self.number += 1;
        self.port = Self::random_even();
        true
    }
}

/// Alignment of a nonzero, consecutive pair. Zero is only meaningful when
/// requesting a fresh local allocation, never as a wire destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpPairAlignment {
    Any,
    Even,
}

impl UdpPairAlignment {
    pub fn second_port(self, first: u16) -> Option<u16> {
        if first == 0 || (self == Self::Even && !first.is_multiple_of(2)) {
            return None;
        }
        first.checked_add(1)
    }
}

#[derive(Debug)]
pub struct UdpPairBindError {
    pub attempt: u8,
    pub first: u16,
    pub failed_port: u16,
    pub source: std::io::Error,
}

impl std::fmt::Display for UdpPairBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "UDP pair bind failed on port {} in attempt {}",
            self.failed_port, self.attempt
        )
    }
}

impl std::error::Error for UdpPairBindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Reserve both sockets or release the first before retrying. A nonzero
/// first port is exact and may be odd if the caller's protocol permits it.
pub async fn bind_udp_pair<T, F>(
    first: u16,
    mut bind: impl FnMut(u16) -> F,
) -> Result<(T, T), UdpPairBindError>
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    let mut choice = UdpBindAttempt::start(first);
    loop {
        let first = choice.port;
        let mut failed_port = first;
        let result = async {
            let next = UdpPairAlignment::Any
                .second_port(first)
                .ok_or(std::io::ErrorKind::InvalidInput)?;
            let left = bind(first).await?;
            failed_port = next;
            let right = bind(next).await?;
            Ok((left, right))
        }
        .await;
        match result {
            Ok(pair) => return Ok(pair),
            Err(error) if choice.retry(&error) => {}
            Err(source) => {
                return Err(UdpPairBindError {
                    attempt: choice.number,
                    first,
                    failed_port,
                    source,
                });
            }
        }
    }
}

/// Whether a failed bind may be retried with a different, randomly assigned
/// UDP port. Never apply this to explicitly configured ports or to connect.
pub fn random_udp_port_unavailable(error: &std::io::Error) -> bool {
    // Winsock bind can also return WSAEACCES for OS-excluded UDP ports.
    // Never classify a generic PermissionDenied or a Unix EACCES this way.
    const WSAEACCES: i32 = 10013;
    error.kind() == std::io::ErrorKind::AddrInUse
        || (cfg!(windows) && error.raw_os_error() == Some(WSAEACCES))
}

/// Serialized browser origins shared by HTTP and HTTP/3 Extended CONNECT.
#[derive(Clone, Debug)]
pub enum BrowserOrigins {
    Any,
    Only(std::sync::Arc<[String]>),
}

impl BrowserOrigins {
    /// A native client may omit Origin. Never treat a malformed field as
    /// missing, or let two conflicting fields select different policies.
    pub fn allows_request<'a>(&self, mut values: impl Iterator<Item = &'a [u8]>) -> bool {
        let Some(origin) = values.next() else {
            return true;
        };
        values.next().is_none()
            && !origin.is_empty()
            && origin.iter().all(u8::is_ascii_graphic)
            && std::str::from_utf8(origin).is_ok_and(|s| self.allows(s))
    }

    pub fn allows(&self, origin: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Only(allowed) => allowed.iter().any(|entry| entry == origin),
        }
    }
}

#[cfg(test)]
mod udp_pair_tests {
    use std::{
        cell::Cell,
        io,
        task::{Context, Poll, Waker},
    };

    use super::{UdpPairAlignment, bind_udp_pair};

    // These injected binders are synchronous. An unexpected wait is a failure.
    fn immediate<T>(future: impl Future<Output = T>) -> T {
        let Poll::Ready(value) =
            std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("injected UDP bind unexpectedly suspended");
        };
        value
    }

    #[test]
    fn collision_releases_partial_pair_before_reselecting() {
        #[derive(Debug)]
        struct Socket<'a>(&'a Cell<usize>);
        impl Drop for Socket<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() - 1);
            }
        }

        let live = Cell::new(0);
        let mut ports = Vec::new();
        let pair = immediate(bind_udp_pair(0, |port| {
            assert_eq!(live.get(), ports.len() % 2);
            ports.push(port);
            std::future::ready(if ports.len() == 2 {
                Err(io::ErrorKind::AddrInUse.into())
            } else {
                live.set(live.get() + 1);
                Ok(Socket(&live))
            })
        }))
        .unwrap();
        assert_eq!(ports.len(), 4);
        for attempt in ports.as_chunks::<2>().0 {
            assert!(attempt[0].is_multiple_of(2));
            assert_eq!(attempt[1], attempt[0] + 1);
        }
        assert_eq!(live.get(), 2);
        drop(pair);
        assert_eq!(live.get(), 0);
    }

    #[test]
    fn resource_errors_are_terminal_on_either_socket() {
        const WSAENOBUFS: i32 = 10055;
        for fail_at in [1, 2] {
            let mut calls = 0;
            let error = immediate(bind_udp_pair(0, |_| {
                calls += 1;
                std::future::ready(if calls == fail_at {
                    Err(io::Error::from_raw_os_error(WSAENOBUFS))
                } else {
                    Ok(())
                })
            }))
            .unwrap_err();
            assert_eq!(calls, fail_at);
            assert_eq!(error.attempt, 1);
            assert_eq!(error.failed_port, error.first + fail_at - 1);
            assert_eq!(error.source.raw_os_error(), Some(WSAENOBUFS));
        }
    }

    #[test]
    fn exact_pair_has_no_retry_or_port_wrap() {
        assert_eq!(UdpPairAlignment::Even.second_port(0), None);
        assert_eq!(UdpPairAlignment::Even.second_port(1), None);
        assert_eq!(UdpPairAlignment::Even.second_port(2), Some(3));
        assert_eq!(UdpPairAlignment::Any.second_port(1), Some(2));
        let mut calls = Vec::new();
        let error = immediate(bind_udp_pair(5001, |port| {
            calls.push(port);
            std::future::ready(if port == 5002 {
                Err(io::ErrorKind::AddrInUse.into())
            } else {
                Ok(())
            })
        }))
        .unwrap_err();
        assert_eq!(calls, [5001, 5002]);
        assert_eq!(error.failed_port, 5002);
        assert_eq!(error.attempt, 1);
        calls.clear();
        let error = immediate(bind_udp_pair(u16::MAX, |port| {
            calls.push(port);
            std::future::ready(Ok(()))
        }))
        .unwrap_err();
        assert!(calls.is_empty());
        assert_eq!(error.source.kind(), io::ErrorKind::InvalidInput);
        let pair = immediate(bind_udp_pair(u16::MAX - 1, |port| {
            std::future::ready(Ok(port))
        }))
        .unwrap();
        assert_eq!(pair, (u16::MAX - 1, u16::MAX));
    }
}
