//! Sans-I/O RFC 8656 TURN Allocation State Machine (`TurnAllocationEngine`).
//!
//! Encapsulates per-allocation lifetime/expiry, IP permissions, channel bindings,
//! outbound authorization, and inbound `ChannelData` vs `DATA Indication` routing
//! with zero locks or async dependencies.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use turn_formats::attributes::rfc8656::ChannelNumber;

use crate::{
    channel_binding::{CHANNEL_BINDING_LIFETIME, ChannelBinding},
    errors::{TurnSessionError, TurnSessionResult},
    permission::{PERMISSION_LIFETIME, Permission},
};

pub const DEFAULT_ALLOCATION_LIFETIME: Duration = Duration::from_mins(10);
pub const MAX_ALLOCATION_LIFETIME: Duration = Duration::from_mins(60);

#[derive(Debug, Clone)]
pub struct TurnAllocationEngine {
    relayed_addr: SocketAddr,
    expiry: Instant,
    max_lifetime: Duration,
    permissions: HashMap<IpAddr, Permission>,
    channel_bindings: HashMap<u16, ChannelBinding>,
}

impl TurnAllocationEngine {
    pub fn new(relayed_addr: SocketAddr, expiry: Instant) -> Self {
        Self {
            relayed_addr,
            expiry,
            max_lifetime: MAX_ALLOCATION_LIFETIME,
            permissions: HashMap::new(),
            channel_bindings: HashMap::new(),
        }
    }

    pub fn relayed_addr(&self) -> SocketAddr {
        self.relayed_addr
    }

    pub fn expiry(&self) -> Instant {
        self.expiry
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expiry
    }

    pub fn permissions(&self) -> &HashMap<IpAddr, Permission> {
        &self.permissions
    }

    pub fn channel_bindings(&self) -> &HashMap<u16, ChannelBinding> {
        &self.channel_bindings
    }

    /// Refresh allocation lifetime per RFC 8656 §7.2.
    /// `Some(Duration::ZERO)` immediately expires the allocation and returns `Duration::ZERO`.
    pub fn refresh(&mut self, now: Instant, requested: Option<Duration>) -> Duration {
        match requested {
            Some(d) if d.is_zero() => {
                self.expiry = now;
                Duration::ZERO
            }
            Some(d) => {
                let clamped = d.min(self.max_lifetime);
                self.expiry = now + clamped;
                clamped
            }
            None => {
                let def = DEFAULT_ALLOCATION_LIFETIME.min(self.max_lifetime);
                self.expiry = now + def;
                def
            }
        }
    }

    /// Install or refresh IP permissions per RFC 8656 §9.
    pub fn create_permissions(
        &mut self,
        now: Instant,
        peer_ips: &[IpAddr],
    ) -> TurnSessionResult<()> {
        let relay_family = iana_formats::address_family::for_address(&self.relayed_addr);
        for &ip in peer_ips {
            let peer_family = iana_formats::address_family::for_ip_address(&ip);
            if peer_family != relay_family {
                return Err(TurnSessionError::PeerAddressFamilyNotMatch(peer_family));
            }
        }
        let exp = now + PERMISSION_LIFETIME;
        for &ip in peer_ips {
            self.permissions
                .entry(ip)
                .and_modify(|p| p.refresh_at(now))
                .or_insert_with(|| Permission::new(ip, exp));
        }
        Ok(())
    }

    /// Bind or refresh a channel number `0x4000..=0x4FFF` to `peer_addr` per RFC 8656 §12.
    /// Also installs/refreshes the corresponding IP permission.
    pub fn bind_channel(
        &mut self,
        now: Instant,
        channel_number: u16,
        peer_addr: SocketAddr,
    ) -> TurnSessionResult<()> {
        if ChannelNumber::new(channel_number).is_none() {
            return Err(TurnSessionError::ChannelNotMatch {
                channel_number,
                peer: peer_addr,
            });
        }
        let relay_family = iana_formats::address_family::for_address(&self.relayed_addr);
        let peer_family = iana_formats::address_family::for_address(&peer_addr);
        if peer_family != relay_family {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(peer_family));
        }

        // Purge expired bindings before checking uniqueness
        self.prune_expired(now);

        if let Some(existing) = self.channel_bindings.get(&channel_number)
            && existing.peer() != peer_addr
        {
            return Err(TurnSessionError::ChannelNotMatch {
                channel_number,
                peer: peer_addr,
            });
        }
        for (&ch, binding) in &self.channel_bindings {
            if binding.peer() == peer_addr && ch != channel_number {
                return Err(TurnSessionError::ChannelNotMatch {
                    channel_number,
                    peer: peer_addr,
                });
            }
        }

        self.channel_bindings
            .entry(channel_number)
            .and_modify(|b| b.refresh_at(now))
            .or_insert_with(|| {
                ChannelBinding::new(channel_number, peer_addr, now + CHANNEL_BINDING_LIFETIME)
            });

        self.permissions
            .entry(peer_addr.ip())
            .and_modify(|p| p.refresh_at(now))
            .or_insert_with(|| Permission::new(peer_addr.ip(), now + PERMISSION_LIFETIME));

        Ok(())
    }

    /// Check if client `SEND Indication` to `peer_addr` is permitted.
    pub fn is_peer_permitted(&self, now: Instant, peer_ip: IpAddr) -> bool {
        self.permissions
            .get(&peer_ip)
            .is_some_and(|p| !p.expired_at(now))
    }

    /// Resolve an outbound `ChannelData` packet's target `SocketAddr` if bound and unexpired.
    pub fn resolve_outbound_channel(
        &self,
        now: Instant,
        channel_number: u16,
    ) -> Option<SocketAddr> {
        let binding = self.channel_bindings.get(&channel_number)?;
        if binding.expired_at(now) {
            return None;
        }
        Some(binding.peer())
    }

    /// Classify an inbound UDP datagram arriving on the relayed address from `peer_addr`.
    /// Returns:
    /// - `None` if no active permission exists for `peer_addr.ip()` (must drop!);
    /// - `Some(Some(channel))` if a bound channel exists (forward as `ChannelData`);
    /// - `Some(None)` if permitted without a channel (forward as `DATA Indication`).
    pub fn classify_inbound_peer(
        &self,
        now: Instant,
        peer_addr: SocketAddr,
    ) -> Option<Option<u16>> {
        if !self.is_peer_permitted(now, peer_addr.ip()) {
            return None;
        }
        let chan = self
            .channel_bindings
            .values()
            .find(|b| !b.expired_at(now) && b.peer() == peer_addr)
            .map(|b| b.channel_number());
        Some(chan)
    }

    /// Prune expired permissions and channel bindings; returns `true` if anything was removed.
    pub fn prune_expired(&mut self, now: Instant) -> bool {
        let prev_p = self.permissions.len();
        let prev_c = self.channel_bindings.len();
        self.permissions.retain(|_, p| !p.expired_at(now));
        self.channel_bindings.retain(|_, b| !b.expired_at(now));
        self.permissions.len() != prev_p || self.channel_bindings.len() != prev_c
    }

    /// Earliest deadline among allocation expiry, permission expiries, and channel expiries.
    pub fn next_timeout(&self) -> Instant {
        let mut earliest = self.expiry;
        for p in self.permissions.values() {
            if p.expiry() < earliest {
                earliest = p.expiry();
            }
        }
        for b in self.channel_bindings.values() {
            if b.expiry() < earliest {
                earliest = b.expiry();
            }
        }
        earliest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_allocation_engine_permissions_channels_and_pruning() {
        let t0 = Instant::now();
        let relay: SocketAddr = "203.0.113.10:50000".parse().unwrap();
        let peer: SocketAddr = "198.51.100.20:60000".parse().unwrap();
        let mut eng = TurnAllocationEngine::new(relay, t0 + DEFAULT_ALLOCATION_LIFETIME);

        // Unauthorized peer dropped initially
        assert_eq!(eng.classify_inbound_peer(t0, peer), None);

        // Create permission -> allowed via DATA Indication (None channel)
        eng.create_permissions(t0, &[peer.ip()]).unwrap();
        assert_eq!(eng.classify_inbound_peer(t0, peer), Some(None));

        // Bind channel 0x4000 -> allowed via ChannelData (Some(0x4000))
        eng.bind_channel(t0, 0x4000, peer).unwrap();
        assert_eq!(eng.classify_inbound_peer(t0, peer), Some(Some(0x4000)));
        assert_eq!(eng.resolve_outbound_channel(t0, 0x4000), Some(peer));

        // Conflicting channel for same peer rejected
        assert!(eng.bind_channel(t0, 0x4001, peer).is_err());

        // Permission expires after 5 mins + 1s
        let t_after_perm = t0 + PERMISSION_LIFETIME + Duration::from_secs(1);
        assert_eq!(eng.classify_inbound_peer(t_after_perm, peer), None);
        assert!(eng.prune_expired(t_after_perm));

        // Refresh(0) immediately expires allocation
        assert_eq!(
            eng.refresh(t_after_perm, Some(Duration::ZERO)),
            Duration::ZERO
        );
        assert!(eng.is_expired(t_after_perm));
    }
}
