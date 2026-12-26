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
/// Maximum number of distinct peer IP permissions tracked per TURN allocation.
pub const MAX_PERMISSIONS_PER_ALLOCATION: usize = 64;

/// SSRF guard controlling which peer addresses a TURN relay may permit, bind,
/// connect to, send to, or accept connections/datagrams from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RelayPeerPolicy {
    /// Production default: permit only globally routable unicast peer addresses.
    #[default]
    PublicOnly,
    /// Explicit override (for tests or strictly local loopback deployments) that
    /// allows loopback peers while still rejecting port 0, unspecified, broadcast,
    /// multicast, private, link-local, CGNAT, ULA, documentation, benchmark, and reserved ranges.
    AllowLoopback,
}

impl RelayPeerPolicy {
    /// Check whether `ip` is permitted as a relay peer IP (e.g., `CREATE-PERMISSION`,
    /// where RFC 8656 allows port 0 in `XOR-PEER-ADDRESS`).
    pub fn check_ip(self, ip: IpAddr) -> bool {
        match ip.to_canonical() {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                // Unconditionally reject unspecified / "this network" (0.0.0.0/8),
                // multicast (224.0.0.0/4), reserved/broadcast (240.0.0.0/4),
                // IETF protocol assignments (192.0.0.0/24), documentation (TEST-NET-1/2/3),
                // and benchmarking (198.18.0.0/15).
                if o[0] == 0
                    || v4.is_broadcast()
                    || v4.is_multicast()
                    || o[0] >= 240
                    || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                    || (o[0] == 192 && o[1] == 0 && o[2] == 2)
                    || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                    || (o[0] == 203 && o[1] == 0 && o[2] == 113)
                    || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                {
                    return false;
                }
                if v4.is_loopback() {
                    return self == Self::AllowLoopback;
                }
                // Reject link-local (169.254.0.0/16), RFC 1918 private, and RFC 6598 CGNAT (100.64.0.0/10).
                if v4.is_link_local()
                    || v4.is_private()
                    || (o[0] == 100 && (64..=127).contains(&o[1]))
                {
                    return false;
                }
                true
            }
            IpAddr::V6(v6) => {
                let s = v6.segments();
                // Unconditionally reject unspecified (::), multicast (ff00::/8),
                // documentation (2001:db8::/32), benchmarking (2001:2::/48),
                // discard-only (100::/64), deprecated site-local (fec0::/10),
                // NAT64 well-known (64:ff9b::/96) and local-use (64:ff9b:1::/48),
                // 6to4 (2002::/16), and Teredo (2001::/32).
                if v6.is_unspecified()
                    || v6.is_multicast()
                    || (s[0] == 0x2001 && s[1] == 0x0db8)
                    || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0)
                    || (s[0] == 0x2001 && s[1] == 0x0000)
                    || s[0] == 0x2002
                    || (s[0] == 0x0064
                        && s[1] == 0xff9b
                        && s[2] == 0
                        && s[3] == 0
                        && s[4] == 0
                        && s[5] == 0)
                    || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
                    || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
                    || (s[0] & 0xffc0) == 0xfec0
                {
                    return false;
                }
                if v6.is_loopback() {
                    return self == Self::AllowLoopback;
                }
                // Reject deprecated IPv4-compatible IPv6 (::/96).
                if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
                    return false;
                }
                // Reject link-local (fe80::/10) and RFC 4193 ULA (fc00::/7).
                if v6.is_unicast_link_local() || v6.is_unique_local() {
                    return false;
                }
                true
            }
        }
    }

    /// Check whether `addr` is permitted as a relay peer endpoint (rejects `port == 0`).
    pub fn check_addr(self, addr: SocketAddr) -> bool {
        addr.port() != 0 && self.check_ip(addr.ip())
    }
}

#[derive(Debug, Clone)]
pub struct TurnAllocationEngine {
    relayed_addr: SocketAddr,
    expiry: Instant,
    max_lifetime: Duration,
    peer_policy: RelayPeerPolicy,
    permissions: HashMap<IpAddr, Permission>,
    channel_bindings: HashMap<u16, ChannelBinding>,
}

impl TurnAllocationEngine {
    pub fn new(relayed_addr: SocketAddr, expiry: Instant) -> Self {
        Self {
            relayed_addr,
            expiry,
            max_lifetime: MAX_ALLOCATION_LIFETIME,
            peer_policy: RelayPeerPolicy::PublicOnly,
            permissions: HashMap::new(),
            channel_bindings: HashMap::new(),
        }
    }

    pub fn with_peer_policy(mut self, policy: RelayPeerPolicy) -> Self {
        self.peer_policy = policy;
        self
    }

    pub fn peer_policy(&self) -> RelayPeerPolicy {
        self.peer_policy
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
        self.prune_expired(now);
        let mut new_ips = std::collections::HashSet::new();
        for &ip in peer_ips {
            let peer_family = iana_formats::address_family::for_ip_address(&ip);
            if peer_family != relay_family {
                return Err(TurnSessionError::PeerAddressFamilyNotMatch(peer_family));
            }
            if !self.peer_policy.check_ip(ip) {
                return Err(TurnSessionError::Forbidden);
            }
            if !self.permissions.contains_key(&ip) {
                new_ips.insert(ip);
            }
        }
        if self.permissions.len().saturating_add(new_ips.len()) > MAX_PERMISSIONS_PER_ALLOCATION {
            return Err(TurnSessionError::InsufficientCapacity);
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
        if !self.peer_policy.check_addr(peer_addr) {
            return Err(TurnSessionError::Forbidden);
        }

        // Purge expired bindings before checking uniqueness
        self.prune_expired(now);

        if !self.permissions.contains_key(&peer_addr.ip())
            && self.permissions.len() >= MAX_PERMISSIONS_PER_ALLOCATION
        {
            return Err(TurnSessionError::InsufficientCapacity);
        }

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
        self.peer_policy.check_ip(peer_ip)
            && self
                .permissions
                .get(&peer_ip)
                .is_some_and(|p| !p.expired_at(now))
    }

    /// Check if a concrete peer `SocketAddr` is permitted by both policy and active IP permission.
    pub fn is_peer_addr_permitted(&self, now: Instant, peer_addr: SocketAddr) -> bool {
        self.peer_policy.check_addr(peer_addr) && self.is_peer_permitted(now, peer_addr.ip())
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
        let peer = binding.peer();
        self.peer_policy.check_addr(peer).then_some(peer)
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
        if !self.is_peer_addr_permitted(now, peer_addr) {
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
        let relay: SocketAddr = "93.184.216.10:50000".parse().unwrap();
        let peer: SocketAddr = "93.184.216.20:60000".parse().unwrap();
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

    #[test]
    fn relay_peer_policy_blocks_ssrf_ranges_and_mapped_ipv6() {
        let public = RelayPeerPolicy::PublicOnly;
        let allow_lo = RelayPeerPolicy::AllowLoopback;

        for blocked in [
            "0.0.0.0:443",
            "0.1.2.3:443",
            "93.184.216.34:0",
            "255.255.255.255:443",
            "224.0.0.1:443",
            "240.0.0.1:443",
            "192.0.0.1:443",
            "192.0.2.1:443",
            "198.51.100.1:443",
            "203.0.113.1:443",
            "198.18.0.1:443",
            "169.254.169.254:80",
            "10.0.0.1:80",
            "172.16.0.1:80",
            "192.168.1.1:80",
            "100.64.0.1:80",
            "[::]:443",
            "[::ffff:169.254.169.254]:80",
            "[::ffff:10.0.0.1]:80",
            "[fe80::1]:443",
            "[fc00::1]:443",
            "[fd12::1]:443",
            "[2001:db8::1]:443",
            "[ff02::1]:443",
            "[64:ff9b::127.0.0.1]:80",
            "[64:ff9b::169.254.169.254]:80",
            "[64:ff9b::93.184.216.34]:443",
            "[64:ff9b:1::10.0.0.1]:80",
            "[64:ff9b:1:abcd::1]:443",
            "[2002:7f00:1::1]:80",
            "[2002:a9fe:a9fe::1]:80",
            "[2001:0:4136:e378:8000:63bf:3fff:fdd2]:443",
            "[2001::1]:443",
        ] {
            let addr: SocketAddr = blocked.parse().unwrap();
            assert!(!public.check_addr(addr), "PublicOnly allowed {addr}");
            assert!(!allow_lo.check_addr(addr), "AllowLoopback allowed {addr}");
        }

        for loopback in ["127.0.0.1:8080", "[::1]:8080", "[::ffff:127.0.0.1]:8080"] {
            let addr: SocketAddr = loopback.parse().unwrap();
            assert!(!public.check_addr(addr), "PublicOnly allowed {addr}");
            assert!(allow_lo.check_addr(addr), "AllowLoopback rejected {addr}");
        }

        assert!(public.check_addr("93.184.216.34:443".parse().unwrap()));
        assert!(public.check_addr("[2606:2800:220:1:248:1893:25c8:1946]:443".parse().unwrap()));
        // Boundary addresses just outside blocked IPv6 transition prefixes remain permitted.
        for allowed in [
            "[64:ff9c::1]:443",
            "[64:ff9b:2::1]:443",
            "[64:ff9b:0:1::1]:443",
            "[2001:1::1]:443",
            "[2003::1]:443",
        ] {
            let addr: SocketAddr = allowed.parse().unwrap();
            assert!(public.check_addr(addr), "PublicOnly rejected {addr}");
        }
        // Port 0 allowed for IP-only checks (CREATE-PERMISSION).
        assert!(public.check_ip("93.184.216.34".parse().unwrap()));
        assert!(!public.check_ip("::ffff:127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn permissions_table_is_bounded_atomically() {
        let t0 = Instant::now();
        let relay: SocketAddr = "93.184.216.10:50000".parse().unwrap();
        let mut eng = TurnAllocationEngine::new(relay, t0 + DEFAULT_ALLOCATION_LIFETIME);
        for i in 1..=(MAX_PERMISSIONS_PER_ALLOCATION as u8) {
            let ip = IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 200, i));
            eng.create_permissions(t0, &[ip]).unwrap();
        }
        assert_eq!(eng.permissions().len(), MAX_PERMISSIONS_PER_ALLOCATION);
        let overflow_ip = IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 201, 1));
        assert!(matches!(
            eng.create_permissions(t0, &[overflow_ip]),
            Err(TurnSessionError::InsufficientCapacity)
        ));
        assert_eq!(eng.permissions().len(), MAX_PERMISSIONS_PER_ALLOCATION);
        assert!(!eng.is_peer_permitted(t0, overflow_ip));
    }
}
