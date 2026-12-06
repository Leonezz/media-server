//! TURN Server Allocation (`KIND = "turn_allocation"`) and TURN Client (`KIND = "turn_client"`)
//! runtime introspection, structured events, and low-cardinality Prometheus metrics.

mod models;
mod node;
mod probe;

pub use models::{
    TurnAllocationSnapshot, TurnChannelBindingSnapshot, TurnClientSnapshot, TurnSubTablesSnapshot,
};
pub use node::{TurnAllocationNode, TurnClientNode};
pub use probe::{TurnAllocationGuard, TurnAllocationObs, TurnClientObs};

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        net::IpAddr,
        time::{Duration, Instant},
    };

    use observability::Introspectable;

    use crate::{channel_binding::ChannelBinding, permission::Permission};

    use super::*;

    #[test]
    fn turn_allocation_node_snapshot_projects_lifetime_and_sub_tables() {
        let now = Instant::now();
        let expiry = now + Duration::from_secs(600);
        let node = TurnAllocationNode::new(
            "local(127.0.0.1:3478) <--UDP--> remote(127.0.0.1:50000)".to_owned(),
            "127.0.0.1:49152".to_owned(),
            "alice".to_owned(),
            expiry,
        );
        node.client_to_peer_send_bytes.add_at(1500, now);
        node.client_to_peer_channel_bytes.add_at(2500, now);
        node.peer_to_client_bytes.add_at(3000, now);
        node.dropped_unauthorized_peer.inc();

        let mut perms = HashMap::new();
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        perms.insert(ip, Permission::new(ip, now + Duration::from_secs(300)));
        let mut chans = HashMap::new();
        chans.insert(
            0x4000,
            ChannelBinding::new(
                0x4000,
                "192.0.2.10:9000".parse().unwrap(),
                now + Duration::from_secs(600),
            ),
        );
        node.sync_sub_tables(&perms, &chans);

        let snap = node.inspect(now + Duration::from_secs(1));
        assert_eq!(snap.username, "alice");
        assert!(snap.lifetime_remaining_s > 590.0 && snap.lifetime_remaining_s <= 600.0);
        assert_eq!(snap.client_to_peer_total_bytes, 4000);
        assert_eq!(snap.peer_to_client_total_bytes, 3000);
        assert_eq!(snap.dropped_unauthorized_peer, 1);
        assert_eq!(snap.sub_tables.permitted_peer_ips, vec!["192.0.2.10"]);
        assert_eq!(snap.sub_tables.channel_bindings.len(), 1);
        assert_eq!(snap.sub_tables.channel_bindings[0].channel_number, 0x4000);
    }
}
