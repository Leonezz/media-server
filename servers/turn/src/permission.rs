use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub struct Permission {
    peer_ip: IpAddr,
    time_to_expiry: Instant,
}

pub const PERMISSION_LIFETIME: Duration = Duration::from_mins(5);

impl Permission {
    pub fn new(ip: IpAddr, time_to_expiry: Instant) -> Self {
        Self {
            peer_ip: ip,
            time_to_expiry,
        }
    }

    pub fn expired(&self) -> bool {
        self.expired_at(Instant::now())
    }

    pub fn expired_at(&self, now: Instant) -> bool {
        now > self.time_to_expiry
    }

    pub fn expiry(&self) -> Instant {
        self.time_to_expiry
    }

    pub fn refresh(&mut self) {
        self.refresh_at(Instant::now());
    }

    pub fn refresh_at(&mut self, now: Instant) {
        self.time_to_expiry = now + PERMISSION_LIFETIME;
    }

    pub fn peer_ip(&self) -> IpAddr {
        self.peer_ip
    }
}
