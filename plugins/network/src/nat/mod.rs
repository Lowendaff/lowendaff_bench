//! NAT behavior (`network.nat`): pure-Rust UDP RFC 5389 / RFC 5780 STUN discovery classifying
//! IPv4 NAT topology (`Open Internet`, `Full Cone`, `Restricted Cone`, `Port-Restricted Cone`,
//! `Symmetric`, `UDP Blocked`), mapping behavior, filtering behavior, source port preservation,
//! and NAT hairpin support across verified dual-IP, dual-port STUN servers.

pub mod measure;
pub mod parse;
pub mod result;

use std::time::Duration;

use bench_api::Context;
use bench_api::Descriptor;
use bench_api::Net;
use bench_api::Plugin;
use bench_api::Requirements;
use bench_api::Stop;
use serde::Deserialize;

pub use parse::DEFAULT_STUN_PORT;
pub use result::Failure;
pub use result::FilteringBehavior;
pub use result::Hairpin;
pub use result::MappingBehavior;
pub use result::NatType;
pub use result::Output;
pub use result::PortPreservation;
pub use result::Settings;

/// Verified dual-IP, dual-port RFC 5780 public STUN servers tried in order.
pub const DEFAULT_SERVERS: [&str; 4] = [
    "stun.1und1.de:3478",
    "stunserver2025.stunprotocol.org:3478",
    "stun.hoiio.com:3478",
    "stun.mixvoip.com:3478",
];

/// RFC 5780 STUN NAT behavior plugin (`network.nat`), configured from `[plugins."network.nat"]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Nat {
    /// Optional list of `host[:port]` STUN servers overriding [`DEFAULT_SERVERS`].
    pub servers: Vec<String>,
    /// Optional single STUN host override (used by local smoke responders); wins when set.
    pub stun_host: Option<String>,
    /// Default STUN UDP port when `stun_host` or an entry in `servers` omits `:port` (`3478`).
    pub stun_port: u16,
    /// Per-attempt UDP timeout in milliseconds (`50..=5000`; `500` by default).
    pub timeout_ms: u16,
    /// Maximum UDP tries per RFC 5780 sub-test (`1..=4`; `2` by default).
    pub retries: u8,
}

impl Default for Nat {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            stun_host: None,
            stun_port: DEFAULT_STUN_PORT,
            timeout_ms: Settings::DEFAULT_TIMEOUT_MS,
            retries: Settings::DEFAULT_RETRIES,
        }
    }
}

impl Plugin for Nat {
    type Output = Output;
    type Failure = Failure;

    const DESCRIPTOR: Descriptor = Descriptor {
        id: "network.nat",
        requires: Requirements {
            tools: &[],
            net: Net::Ipv4,
            ..Requirements::NONE
        },
        timeout: Duration::from_secs(30),
    };

    async fn run(&self, ctx: &Context<Output>) -> Result<Output, Stop<Failure>> {
        if self.stun_port == 0 {
            return Err(Stop::Failed(Failure::InvalidEndpoint(
                "stun_port=0".to_owned(),
            )));
        }
        let mut candidates = Vec::new();
        if let Some(host) = self.stun_host.as_deref() {
            let entry = parse::parse_server_entry(host, self.stun_port).map_err(Stop::Failed)?;
            candidates.push(entry);
        } else if !self.servers.is_empty() {
            for raw in &self.servers {
                let entry = parse::parse_server_entry(raw, self.stun_port).map_err(Stop::Failed)?;
                candidates.push(entry);
            }
        } else {
            for raw in DEFAULT_SERVERS {
                let entry =
                    parse::parse_server_entry(raw, DEFAULT_STUN_PORT).map_err(Stop::Failed)?;
                candidates.push(entry);
            }
        }

        let custom_endpoints = self.stun_host.is_some()
            || !self.servers.is_empty()
            || self.stun_port != DEFAULT_STUN_PORT;
        let settings = Settings {
            timeout_ms: self.timeout_ms.clamp(50, 5_000),
            retries: self.retries.clamp(1, 4),
            custom_endpoints,
        };
        measure::measure(ctx, settings, &candidates).await
    }
}
