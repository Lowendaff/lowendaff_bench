//! Structured data returned by `network.nat`: RFC 5780 STUN NAT classification, mapping and
//! filtering behaviors, port preservation, hairpin support, and failure reasons.

use std::net::SocketAddrV4;

use bench_api::Measurement;
use bench_api::ToolVersion;
use serde::Serialize;

/// Effective runtime settings recorded in [`Output`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settings {
    /// Per-attempt UDP response timeout in milliseconds.
    pub timeout_ms: u16,
    /// Retries per RFC 5780 sub-test (`1..=4`).
    pub retries: u8,
    /// Whether custom STUN servers or loopback endpoints overrode the built-in pool.
    pub custom_endpoints: bool,
}

impl Settings {
    /// Default per-attempt UDP timeout (`500 ms`).
    pub const DEFAULT_TIMEOUT_MS: u16 = 500;
    /// Default UDP tries per RFC 5780 sub-test (`2`).
    pub const DEFAULT_RETRIES: u8 = 2;
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            timeout_ms: Self::DEFAULT_TIMEOUT_MS,
            retries: Self::DEFAULT_RETRIES,
            custom_endpoints: false,
        }
    }
}

/// Summary NAT or firewall topology classification derived from RFC 5780 mapping and filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NatType {
    /// Public IPv4 directly on the local interface with endpoint-independent UDP filtering.
    OpenInternet,
    /// Public IPv4 directly on the local interface with stateful address/port UDP filtering.
    SymmetricUdpFirewall,
    /// NAT with endpoint-independent mapping and endpoint-independent filtering (Full Cone).
    FullCone,
    /// NAT with endpoint-independent mapping and address-dependent filtering (Restricted Cone).
    RestrictedCone,
    /// NAT with endpoint-independent mapping and address-and-port-dependent filtering.
    PortRestrictedCone,
    /// NAT whose external mapping varies by destination IP and/or port (Symmetric NAT).
    Symmetric,
    /// Every probed STUN server timed out over UDP while IPv4 TCP connectivity was available.
    UdpBlocked,
}

impl NatType {
    /// Stable snake_case code for localization lookup.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::OpenInternet => "open_internet",
            Self::SymmetricUdpFirewall => "symmetric_udp_firewall",
            Self::FullCone => "full_cone",
            Self::RestrictedCone => "restricted_cone",
            Self::PortRestrictedCone => "port_restricted_cone",
            Self::Symmetric => "symmetric",
            Self::UdpBlocked => "udp_blocked",
        }
    }
}

/// RFC 4787 / RFC 5780 UDP NAT mapping behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingBehavior {
    /// No NAT translation (`local_addr == mapped_addr`).
    Direct,
    /// Same external `ip:port` reused for all destinations from the same internal `ip:port`.
    EndpointIndependent,
    /// External mapping changes when destination IP changes, but not when destination port changes.
    AddressDependent,
    /// External mapping changes when destination IP or destination port changes.
    AddressAndPortDependent,
    /// Alternate mapping probes timed out or were not answered.
    Unknown,
}

impl MappingBehavior {
    /// Stable snake_case code for localization lookup.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::EndpointIndependent => "endpoint_independent",
            Self::AddressDependent => "address_dependent",
            Self::AddressAndPortDependent => "address_and_port_dependent",
            Self::Unknown => "unknown",
        }
    }
}

/// RFC 4787 / RFC 5780 UDP NAT/firewall filtering behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FilteringBehavior {
    /// Accepts inbound UDP packets to the mapped port from any external IP and port.
    EndpointIndependent,
    /// Accepts inbound UDP packets from a contacted external IP regardless of source port.
    AddressDependent,
    /// Accepts inbound UDP packets only from the exact external `ip:port` previously contacted.
    AddressAndPortDependent,
    /// Filtering behavior could not be determined (e.g. UDP blocked).
    Unknown,
}

impl FilteringBehavior {
    /// Stable snake_case code for localization lookup.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::EndpointIndependent => "endpoint_independent",
            Self::AddressDependent => "address_dependent",
            Self::AddressAndPortDependent => "address_and_port_dependent",
            Self::Unknown => "unknown",
        }
    }
}

/// Whether the NAT preserves the internal UDP source port number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PortPreservation {
    /// No NAT translation (`local_addr == mapped_addr`).
    Direct,
    /// External mapped UDP port equals internal bound UDP port.
    Preserved,
    /// External mapped UDP port differs from internal bound UDP port.
    Changed,
    /// Not determined.
    Unknown,
}

impl PortPreservation {
    /// Stable snake_case code for localization lookup.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Preserved => "preserved",
            Self::Changed => "changed",
            Self::Unknown => "unknown",
        }
    }
}

/// Whether internal hosts can reach their own external NAT-mapped UDP endpoint (NAT loopback).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Hairpin {
    /// Host has a direct public IP without NAT translation.
    NotApplicable,
    /// Self-sent UDP datagram to `mapped_addr` hairpinned back to the bound local socket.
    Supported,
    /// Self-sent UDP datagram to `mapped_addr` did not return to the bound local socket.
    Unsupported,
    /// Not determined (e.g. UDP blocked).
    Unknown,
}

impl Hairpin {
    /// Stable snake_case code for localization lookup.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::Supported => "supported",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

/// Complete measurement output of `network.nat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Output {
    /// Effective settings of the run.
    pub settings: Settings,
    /// Overall NAT / UDP firewall classification.
    pub nat_type: NatType,
    /// RFC 5780 UDP mapping behavior.
    pub mapping: MappingBehavior,
    /// RFC 5780 UDP filtering behavior.
    pub filtering: FilteringBehavior,
    /// Source UDP port preservation behavior.
    pub port_preservation: PortPreservation,
    /// NAT hairpinning (loopback) capability.
    pub hairpin: Hairpin,
    /// STUN server (`host:port`) that answered RFC 5780, when UDP succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Local outbound IPv4 socket address (`ip:port`), masked unless `--show-ip`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_addr: Option<SocketAddrV4>,
    /// Reflexive external mapped IPv4 socket address (`ip:port`), masked unless `--show-ip`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapped_addr: Option<SocketAddrV4>,
    /// Round-trip time of Test I in microseconds, when UDP succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_micros: Option<u64>,
}

impl Measurement for Output {
    fn tools(&self) -> Vec<ToolVersion> {
        Vec::new()
    }
}

/// Why `network.nat` skipped or failed without producing a result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Failure {
    /// Custom STUN server hostname, IP, or port is malformed or non-routable.
    InvalidEndpoint(String),
    /// No STUN server candidate was configured.
    NoServers,
    /// Host has no reachable IPv4 connectivity.
    NoIpv4,
    /// Configured STUN servers answered STUN Test I, but none advertised a valid dual-IP,
    /// dual-port RFC 5780 `OTHER-ADDRESS`.
    NoRfc5780Server,
    /// STUN server hostname resolved to no IPv4 (`A`) address.
    NoIpv4Address {
        /// STUN server hostname that lacked an IPv4 address.
        server: String,
    },
    /// No recursive DNS resolver was available on the host.
    NoResolver,
    /// Underlying local socket or resolver failure before any UDP probe could be sent.
    Transport(String),
    /// Cancelled by timeout or `Ctrl-C`.
    Cancelled,
}
