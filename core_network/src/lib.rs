//! OmniIPTV Engine - Core Network Layer
//!
//! This module provides the foundational network layer including:
//! - IGMP v2/v3 multicast join/leave management
//! - Linux splice() zero-copy forwarding
//! - Multicast probe for source discovery
//! - HTTP streaming server

pub mod capacity;
pub mod channel;
pub mod config;
pub mod error;
pub mod fcc;
pub mod iface;
pub mod igmp;
pub mod live_rev;
pub mod playback;
pub mod policy;
pub mod probe;
pub mod quality_probe;
pub mod snapshot;
pub mod splice;
pub mod splice_server;
pub mod sps;
pub mod stream_guard;
pub mod stream_server;

pub use capacity::{derive_channel_caps, raise_nofile, resolved_channel_caps};
pub use channel::{
    rtp_payload_range, strip_rtp_payload, ChannelCfg, ChannelKey, ChannelMode, ChannelRegistry,
    ChannelTraffic, FccTraffic, QosFecCfg,
};
pub use config::{Config, MulticastConfig};
pub use error::{Error, Result};
pub use iface::{ipv4_of, pin_socket, Pin};
pub use playback::{MulticastRoute, PlaybackLookup, PlaybackRoute};
pub use policy::{
    parse_multicast_addr, prefer_source, prefer_source_in, same_source, same_source_in,
    source_identity, source_identity_in, Admission, PolicyChannel, SourceAddr, SourceForm,
    SourceIdentity, SourcePolicy,
};
pub use snapshot::{Prefer, SnapshotCfg, SnapshotHub, SnapshotStats};
pub use splice_server::{start_front_server, FrontServerConfig};
pub use stream_guard::{StopReason, StreamGuard, StreamGuardCfg};
pub use stream_server::{ChannelManager, FccProvider, StreamHealth, StreamServer, StreamStats};
