//! Private relay resources. No task, observation, or allocation is exposed before signing.

use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use iana_formats::address_family::{AddressFamily, AddressFamilyStatic, IPv4, IPv6};
use socket2::{Domain, Socket, Type};
use stun_formats::{
    attributes::rfc8489::XorMappedAddress,
    builder::{MessageBuilder, Signing},
    message::Message,
};
use tokio::net::UdpSocket;
use turn_formats::{
    attributes::rfc8656::{AddressErrorCode, ReservationToken, XorRelayedAddress},
    error_codes,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{
    allocation::Allocation,
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    session_engine::{AllocationTarget, PortPolicy, TurnAllocatePlan, lifetime_attribute},
};

const RESERVATION_LIFETIME: Duration = Duration::from_secs(60);

/// Shared by all five-tuples served by one listener. Holding a lease leaves
/// an empty slot, preventing both a second claim and a token collision.
#[derive(Clone, Default)]
pub(crate) struct Reservations(Arc<Mutex<HashMap<ReservationToken, Slot>>>);

struct Slot {
    relay: Option<Relay>,
    expires: Instant,
}

impl Reservations {
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    pub(crate) fn expire(&self, now: Instant) {
        self.0
            .lock()
            .unwrap()
            .retain(|_, slot| slot.relay.is_none() || now < slot.expires);
    }

    fn issue(&self, token: ReservationToken, relay: Relay) -> TurnSessionResult<()> {
        let mut entries = self.0.lock().unwrap();
        let Entry::Vacant(slot) = entries.entry(token) else {
            return Err(TurnSessionError::InsufficientCapacity);
        };
        slot.insert(Slot {
            relay: Some(relay),
            expires: Instant::now() + RESERVATION_LIFETIME,
        });
        Ok(())
    }

    fn claim(&self, token: ReservationToken) -> TurnSessionResult<Lease> {
        let mut entries = self.0.lock().unwrap();
        let relay = entries
            .get_mut(&token)
            .filter(|slot| Instant::now() < slot.expires)
            .and_then(|slot| slot.relay.take())
            .ok_or(TurnSessionError::InsufficientCapacity)?;
        Ok(Lease {
            pool: self.clone(),
            token,
            relay: Some(relay),
        })
    }
}

struct Lease {
    pool: Reservations,
    token: ReservationToken,
    relay: Option<Relay>,
}

impl Lease {
    fn redeem(mut self) -> Relay {
        self.pool.0.lock().unwrap().remove(&self.token);
        self.relay.take().expect("lease owns the claimed port")
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(relay) = self.relay.take() else {
            return;
        };
        let mut entries = self.pool.0.lock().unwrap();
        if let Entry::Occupied(mut entry) = entries.entry(self.token) {
            if Instant::now() < entry.get().expires {
                entry.get_mut().relay = Some(relay);
            } else {
                entry.remove();
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RelayAddresses {
    pub ipv4: SocketAddrV4,
    pub ipv6: SocketAddrV6,
}

impl RelayAddresses {
    fn for_family(self, family: AddressFamily) -> SocketAddr {
        let mut addr = if family == IPv4::ADDRESS_FAMILY {
            SocketAddr::V4(self.ipv4)
        } else {
            SocketAddr::V6(self.ipv6)
        };
        addr.set_port(0);
        addr
    }
}

pub(crate) struct Relay {
    addr: SocketAddr,
    udp: UdpSocket,
    icmp: Option<Socket>,
}

impl Relay {
    pub(crate) fn bind(addr: SocketAddr) -> io::Result<Self> {
        // A TURN reservation must exclusively own this port until redemption.
        let udp = Socket::new(
            Domain::for_address(addr),
            Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        if addr.is_ipv6() {
            udp.set_only_v6(true)?;
        }
        udp.set_nonblocking(true)?;
        udp.bind(&addr.into())?;
        let udp = UdpSocket::from_std(udp.into())?;
        let addr = udp.local_addr()?;
        let icmp = match Self::bind_icmp(addr) {
            Ok(socket) => Some(socket),
            // Raw sockets often require privileges the server deliberately lacks.
            Err(error) => {
                log_failure!(
                    DEBUG,
                    "turn.icmp_bind",
                    &error,
                    error.diagnostic_or("turn.icmp"),
                    "TURN relay will run without ICMP feedback",
                    ipv6 = addr.is_ipv6()
                );
                None
            }
        };
        Ok(Self { addr, udp, icmp })
    }

    fn bind_icmp(addr: SocketAddr) -> io::Result<Socket> {
        let protocol = match addr {
            SocketAddr::V4(_) => socket2::Protocol::ICMPV4,
            SocketAddr::V6(_) => socket2::Protocol::ICMPV6,
        };
        let socket = Socket::new(Domain::for_address(addr), Type::RAW, Some(protocol))?;
        socket.set_nonblocking(true)?;
        socket.bind(&addr.into())?;
        Ok(socket)
    }
}

enum Relays {
    Single(Relay),
    Reserved(Lease),
    WithNext(Relay, ReservationToken, Relay),
    Dual(Relay, Result<Relay, AddressErrorCode>),
}

#[must_use = "dropping a prepared allocation releases its ports or returns its reservation"]
pub(crate) struct PendingAllocations {
    relays: Relays,
    lifetime: Duration,
}

impl PendingAllocations {
    pub(crate) fn prepare(
        plan: TurnAllocatePlan,
        addresses: RelayAddresses,
        reservations: &Reservations,
        mut bind: impl FnMut(SocketAddr) -> io::Result<Relay>,
    ) -> TurnSessionResult<Self> {
        // Retry only ephemeral port selection. The reserved port is N+1 on
        // the very same address; a failed pair drops both candidate sockets.
        let mut fresh = |family, policy| {
            let addr = addresses.for_family(family);
            let mut collision = None;
            for attempt in 1u8..=64 {
                let first = bind(addr).ctx(TurnSessionError::BindRelay, |error| {
                    frame!("turn.bind_relay", ipv6 = addr.is_ipv6(), attempt)
                        .with_reason(error.diagnostic())
                })?;
                if policy == PortPolicy::Any {
                    return Ok((first, None));
                }
                let port = first.addr.port();
                if !port.is_multiple_of(2) {
                    continue;
                }
                if policy == PortPolicy::Even {
                    return Ok((first, None));
                }
                let mut next = first.addr;
                next.set_port(
                    port.checked_add(1)
                        .ok_or(TurnSessionError::InsufficientCapacity)?,
                );
                match bind(next) {
                    Ok(second) => return Ok((first, Some(second))),
                    Err(error) if utils::net::random_udp_port_unavailable(&error) => {
                        collision = Some(error);
                    }
                    Err(error) => {
                        return Err(error).ctx(TurnSessionError::BindRelay, |e| {
                            frame!("turn.reserve_next", ipv6 = addr.is_ipv6(), attempt)
                                .with_reason(e.diagnostic())
                        });
                    }
                }
            }
            match collision {
                Some(error) => Err(error).ctx(TurnSessionError::BindRelay, |e| {
                    frame!("turn.reserve_next", ipv6 = addr.is_ipv6(), attempts = 64u8)
                        .with_reason(e.diagnostic())
                }),
                None => Err(TurnSessionError::InsufficientCapacity),
            }
        };

        let relays = match plan.target {
            AllocationTarget::Reserved(token) => Relays::Reserved(reservations.claim(token)?),
            AllocationTarget::Single(family, policy) => match fresh(family, policy)? {
                (relay, None) => Relays::Single(relay),
                (relay, Some(next)) => Relays::WithNext(relay, ReservationToken::generate(), next),
            },
            AllocationTarget::Dual { even } => {
                let ports = if even {
                    PortPolicy::Even
                } else {
                    PortPolicy::Any
                };
                let v4 = fresh(IPv4::ADDRESS_FAMILY, ports);
                let v6 = fresh(IPv6::ADDRESS_FAMILY, ports);
                let failed = |family: AddressFamily, error: TurnSessionError| {
                    log_failure!(
                        WARN,
                        "turn.bind_relay",
                        &error,
                        error.diagnostic_or("turn.capacity"),
                        "One TURN relay family is unavailable",
                        family = family.inner()
                    );
                    AddressErrorCode::new(
                        family,
                        error_codes::INSUFFICIENT_CAPACITY,
                        error_codes::default_reason_phrase(error_codes::INSUFFICIENT_CAPACITY),
                    )
                };
                match (v4, v6) {
                    (Ok((a, _)), Ok((b, _))) => Relays::Dual(a, Ok(b)),
                    (Ok((a, _)), Err(e)) => Relays::Dual(a, Err(failed(IPv6::ADDRESS_FAMILY, e))),
                    (Err(e), Ok((b, _))) => Relays::Dual(b, Err(failed(IPv4::ADDRESS_FAMILY, e))),
                    (Err(first), Err(second)) => {
                        log_failure!(
                            WARN,
                            "turn.bind_relay",
                            &second,
                            second.diagnostic_or("turn.capacity"),
                            "Secondary TURN relay bind also failed",
                            family = IPv6::ADDRESS_FAMILY.inner()
                        );
                        return Err(first);
                    }
                }
            }
        };
        Ok(Self {
            relays,
            lifetime: plan.lifetime,
        })
    }

    /// Finalize the immutable message before making the new reservation visible
    /// or redeeming a claimed socket. All steps after this transition are infallible.
    pub(crate) fn finish(
        self,
        mut response: MessageBuilder,
        signing: Signing<'_>,
        tuple: &FiveTuple,
        reservations: &Reservations,
    ) -> TurnSessionResult<(Message, Vec<Allocation>)> {
        let primary = match &self.relays {
            Relays::Single(a) | Relays::WithNext(a, ..) | Relays::Dual(a, _) => a,
            Relays::Reserved(lease) => lease.relay.as_ref().expect("lease owns the claimed port"),
        };
        response = response
            .attr(&lifetime_attribute(self.lifetime)?)?
            .attr(&XorRelayedAddress::new(primary.addr))?;
        response = match &self.relays {
            Relays::WithNext(_, token, _) => response.attr(token)?,
            Relays::Dual(_, Ok(second)) => response.attr(&XorRelayedAddress::new(second.addr))?,
            Relays::Dual(_, Err(failure)) => response.attr(failure)?,
            _ => response,
        };
        let response = response
            .attr(&XorMappedAddress(tuple.remote_addr()))?
            .finish(signing)?;

        let expires = Instant::now() + self.lifetime;
        let allocate = |relay: Relay| {
            Allocation::new(tuple.clone(), relay.addr, relay.udp, relay.icmp, expires)
        };
        let allocations = match self.relays {
            Relays::Single(a) | Relays::Dual(a, Err(_)) => vec![allocate(a)],
            Relays::Dual(a, Ok(b)) => vec![allocate(a), allocate(b)],
            Relays::WithNext(a, token, next) => {
                reservations.issue(token, next)?;
                vec![allocate(a)]
            }
            Relays::Reserved(lease) => vec![allocate(lease.redeem())],
        };
        Ok((response, allocations))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use iana_formats::protocol_numbers::ProtocolNumberStatic;

    // When the OS hands out sequential ephemeral ports, an explicit N+1
    // can be the next :0 candidate of a parallel test. Select a random pair
    // up front. Only initial allocation can retry, never the rebind check.
    pub(crate) async fn prepare_for_rebind(
        plan: TurnAllocatePlan,
        addresses: RelayAddresses,
        pool: &Reservations,
    ) -> PendingAllocations {
        let any = addresses.for_family(IPv4::ADDRESS_FAMILY);
        let (even, next) = utils::net::bind_udp_pair(0, |port| async move {
            Relay::bind(SocketAddr::new(any.ip(), port))
        })
        .await
        .unwrap();
        let mut bound = [(any, even), (next.addr, next)].into_iter();
        let pending = PendingAllocations::prepare(plan, addresses, pool, |addr| {
            let (expected, socket) = bound.next().expect("unexpected third relay");
            assert_eq!(addr, expected);
            Ok(socket)
        })
        .unwrap();
        assert_eq!(bound.len(), 0);
        pending
    }

    #[tokio::test]
    async fn abort_before_commit_releases_both_ports_and_publishes_no_token() {
        let pool = Reservations::default();
        let pending = prepare_for_rebind(
            TurnAllocatePlan {
                transport: iana_formats::protocol_numbers::UDP::PROTOCOL,
                target: AllocationTarget::Single(IPv4::ADDRESS_FAMILY, PortPolicy::EvenAndNext),
                lifetime: Duration::from_secs(600),
            },
            RelayAddresses {
                ipv4: "127.0.0.1:0".parse().unwrap(),
                ipv6: "[::1]:0".parse().unwrap(),
            },
            &pool,
        )
        .await;
        let Relays::WithNext(relay, _, next) = &pending.relays else {
            panic!("an adjacent relay was not prepared");
        };
        let addresses = [
            relay.udp.local_addr().unwrap(),
            next.udp.local_addr().unwrap(),
        ];
        assert_eq!(addresses, [relay.addr, next.addr]);
        assert!(relay.addr.port().is_multiple_of(2));
        assert_eq!(
            next.addr,
            SocketAddr::new(relay.addr.ip(), relay.addr.port() + 1)
        );
        assert!(pool.0.lock().unwrap().is_empty());
        let task = tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(pending);
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(pool.0.lock().unwrap().is_empty());
        // The completed cancellation must allow both ports to be owned again
        // at the same time, without waiting for another turn of the reactor.
        let _rebound = addresses.map(|addr| std::net::UdpSocket::bind(addr).unwrap());
    }

    #[tokio::test]
    async fn next_port_selection_retries_collisions_but_preserves_permission_errors() {
        // Model a fixed even port and inject the error on N+1. No test
        // traffic or real ephemeral port is needed for the synthetic relay.
        let socket: std::net::UdpSocket =
            Socket::new(Domain::IPV4, Type::DGRAM, Some(socket2::Protocol::UDP))
                .unwrap()
                .into();
        socket.set_nonblocking(true).unwrap();
        const EVEN_PORT: u16 = 20_000;
        const WSAEACCES: i32 = 10013;
        for (error, expected) in [
            (io::Error::from(io::ErrorKind::AddrInUse), 64),
            (io::Error::from(io::ErrorKind::PermissionDenied), 1),
            (
                io::Error::from_raw_os_error(WSAEACCES),
                if cfg!(windows) { 64 } else { 1 },
            ),
        ] {
            let mut attempts = 0;
            let pool = Reservations::default();
            let result = PendingAllocations::prepare(
                TurnAllocatePlan {
                    transport: iana_formats::protocol_numbers::UDP::PROTOCOL,
                    target: AllocationTarget::Single(IPv4::ADDRESS_FAMILY, PortPolicy::EvenAndNext),
                    lifetime: Duration::from_secs(600),
                },
                RelayAddresses {
                    ipv4: "127.0.0.1:0".parse().unwrap(),
                    ipv6: "[::1]:0".parse().unwrap(),
                },
                &pool,
                |addr| {
                    if addr.port() == 0 {
                        return Ok(Relay {
                            addr: SocketAddr::new(addr.ip(), EVEN_PORT),
                            udp: UdpSocket::from_std(socket.try_clone()?)?,
                            icmp: None,
                        });
                    }
                    assert_eq!(addr.port(), EVEN_PORT + 1);
                    attempts += 1;
                    Err(error.raw_os_error().map_or_else(
                        || io::Error::from(error.kind()),
                        io::Error::from_raw_os_error,
                    ))
                },
            );
            assert!(matches!(result, Err(TurnSessionError::BindRelay(_))));
            assert_eq!(attempts, expected);
            assert!(pool.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn cancelled_lease_cannot_revive_a_token_that_expired_during_checkout() {
        let pool = Reservations::default();
        let token = ReservationToken::generate();
        let relay = utils::net::bind_random_even_udp(|port| async move {
            Relay::bind((std::net::Ipv4Addr::LOCALHOST, port).into())
        })
        .await
        .unwrap();
        let addr = relay.addr;
        pool.issue(token, relay).unwrap();
        let lease = pool.claim(token).unwrap();
        pool.0.lock().unwrap().get_mut(&token).unwrap().expires = Instant::now();
        drop(lease);
        assert!(pool.0.lock().unwrap().is_empty());
        assert!(pool.claim(token).is_err());
        std::net::UdpSocket::bind(addr).unwrap();
    }
}
