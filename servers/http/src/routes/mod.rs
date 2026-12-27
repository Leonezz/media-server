pub mod cmaf;
pub mod dash;
pub mod hello;
pub mod hls;
pub mod httpflv;
pub mod httpfmp4;
pub(crate) mod node;
pub mod observability;
pub(crate) mod relays;
pub mod vod;
pub mod whep;
pub mod whip;
pub mod ws;

mod manifest;
pub(crate) mod media;

pub(crate) const NODE_PATH: &str = "/rest/v1/node";
pub(crate) const NODE_WATCH_PATH: &str = "/rest/v1/node/watch";

#[cfg(test)]
pub(crate) mod tests;
