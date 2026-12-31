//! Pure RFC 5780 NAT classification and STUN endpoint parsing helpers.

use std::net::IpAddr;
use std::net::Ipv4Addr;

use bench_api::NatStunRaw;

use super::result::Failure;
use super::result::FilteringBehavior;
use super::result::Hairpin;
use super::result::MappingBehavior;
use super::result::NatType;
use super::result::Output;
use super::result::PortPreservation;
use super::result::Settings;

/// Default RFC 5389 / RFC 5780 STUN UDP port.
pub const DEFAULT_STUN_PORT: u16 = 3478;

/// Validated `(host, port, allow_local)` STUN candidate target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateServer {
    /// Lowercased RFC 1123 hostname or IPv4 literal.
    pub host: String,
    /// Non-zero UDP port.
    pub port: u16,
    /// Whether `host` is a loopback literal (`127.0.0.0/8`), permitting loopback `OTHER-ADDRESS`.
    pub allow_local: bool,
}

impl CandidateServer {
    /// Display `host:port` label recorded in [`Output::server`].
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Validates a `host` or `host:port` STUN server specification, allowing public routable IPv4
/// literals, loopback `127.0.0.0/8` IPv4 literals (for local smoke responders), or multi-label
/// public RFC 1123 hostnames.
pub fn parse_server_entry(raw: &str, default_port: u16) -> Result<CandidateServer, Failure> {
    let invalid = || Failure::InvalidEndpoint(raw.to_owned());
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.is_ascii()
        || trimmed.bytes().any(|b| {
            b <= b' ' || b == 0x7f || matches!(b, b'/' | b'?' | b'#' | b'\\' | b'@' | b'[' | b']')
        })
    {
        return Err(invalid());
    }
    let (host_part, port) = match trimmed.split_once(':') {
        Some((h, p)) => {
            if p.contains(':') {
                return Err(invalid());
            }
            let parsed_port: u16 = p.parse().map_err(|_| invalid())?;
            if parsed_port == 0 {
                return Err(invalid());
            }
            (h, parsed_port)
        }
        None => {
            if default_port == 0 {
                return Err(invalid());
            }
            (trimmed, default_port)
        }
    };

    if let Ok(v4) = host_part.parse::<Ipv4Addr>() {
        let is_loopback = v4.is_loopback();
        if !is_loopback && !bench_api::is_routable_endpoint_ip(IpAddr::V4(v4)) {
            return Err(invalid());
        }
        return Ok(CandidateServer {
            host: v4.to_string(),
            port,
            allow_local: is_loopback,
        });
    }

    let host = host_part
        .strip_suffix('.')
        .unwrap_or(host_part)
        .to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || !host.contains('.')
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host == "home.arpa"
        || host.ends_with(".home.arpa")
    {
        return Err(invalid());
    }
    let mut last_is_valid_tld = false;
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid());
        }
        let is_hex_num = label
            .strip_prefix("0x")
            .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        last_is_valid_tld = label.bytes().any(|b| b.is_ascii_alphabetic()) && !is_hex_num;
    }
    if !last_is_valid_tld {
        return Err(invalid());
    }

    Ok(CandidateServer {
        host,
        port,
        allow_local: false,
    })
}

/// Validates that `raw.other_server` is a genuine RFC 5780 dual-IP, dual-port partner for
/// `raw.primary_server`, and that behind-NAT probes received at least one secondary mapping reply.
#[must_use]
pub fn is_valid_rfc5780_pair(raw: &NatStunRaw, allow_local: bool) -> bool {
    let p_ip = raw.primary_server.ip();
    let o_ip = raw.other_server.ip();
    if p_ip == o_ip || raw.primary_server.port() == raw.other_server.port() {
        return false;
    }
    if raw.local_addr != raw.mapped_test1
        && raw.mapped_test2.is_none()
        && raw.mapped_test3.is_none()
    {
        return false;
    }
    let ip_ok = |v4: Ipv4Addr| {
        (allow_local && v4.is_loopback()) || bench_api::is_routable_endpoint_ip(IpAddr::V4(v4))
    };
    ip_ok(*p_ip) && ip_ok(*o_ip)
}

/// Classifies raw RFC 5780 observations from `server_label` into a complete [`Output`].
#[must_use]
pub fn classify(settings: Settings, server_label: String, raw: &NatStunRaw) -> Output {
    let filtering = if raw.filter_change_ip_and_port {
        FilteringBehavior::EndpointIndependent
    } else if raw.filter_change_port {
        FilteringBehavior::AddressDependent
    } else {
        FilteringBehavior::AddressAndPortDependent
    };

    if raw.local_addr == raw.mapped_test1 {
        let nat_type = match filtering {
            FilteringBehavior::EndpointIndependent => NatType::OpenInternet,
            FilteringBehavior::AddressDependent
            | FilteringBehavior::AddressAndPortDependent
            | FilteringBehavior::Unknown => NatType::SymmetricUdpFirewall,
        };
        return Output {
            settings,
            nat_type,
            mapping: MappingBehavior::Direct,
            filtering,
            port_preservation: PortPreservation::Direct,
            hairpin: Hairpin::NotApplicable,
            server: Some(server_label),
            local_addr: Some(raw.local_addr),
            mapped_addr: Some(raw.mapped_test1),
            rtt_micros: Some(raw.rtt_micros),
        };
    }

    let port_preservation = if raw.local_addr.port() == raw.mapped_test1.port() {
        PortPreservation::Preserved
    } else {
        PortPreservation::Changed
    };

    let hairpin = if raw.local_addr.ip() == raw.mapped_test1.ip() {
        Hairpin::NotApplicable
    } else {
        match raw.hairpin {
            Some(true) => Hairpin::Supported,
            Some(false) => Hairpin::Unsupported,
            None => Hairpin::Unknown,
        }
    };

    let m1 = raw.mapped_test1;
    let mapping = match (raw.mapped_test2, raw.mapped_test3) {
        (Some(m2), Some(m3)) if m2 == m1 && m3 == m1 => MappingBehavior::EndpointIndependent,
        (Some(m2), None) if m2 == m1 => MappingBehavior::EndpointIndependent,
        (None, Some(m3)) if m3 == m1 => MappingBehavior::EndpointIndependent,
        (Some(m2), Some(m3)) if m2 != m1 && m3 == m2 => MappingBehavior::AddressDependent,
        (Some(_), Some(_)) | (Some(_), None) | (None, Some(_)) => {
            MappingBehavior::AddressAndPortDependent
        }
        (None, None) => MappingBehavior::Unknown,
    };

    let nat_type = match mapping {
        MappingBehavior::AddressDependent | MappingBehavior::AddressAndPortDependent => {
            NatType::Symmetric
        }
        MappingBehavior::EndpointIndependent
        | MappingBehavior::Unknown
        | MappingBehavior::Direct => match filtering {
            FilteringBehavior::EndpointIndependent => NatType::FullCone,
            FilteringBehavior::AddressDependent => NatType::RestrictedCone,
            FilteringBehavior::AddressAndPortDependent | FilteringBehavior::Unknown => {
                NatType::PortRestrictedCone
            }
        },
    };

    Output {
        settings,
        nat_type,
        mapping,
        filtering,
        port_preservation,
        hairpin,
        server: Some(server_label),
        local_addr: Some(raw.local_addr),
        mapped_addr: Some(raw.mapped_test1),
        rtt_micros: Some(raw.rtt_micros),
    }
}

/// Builds the [`Output`] reported when every STUN candidate timed out over UDP on an IPv4-connected
/// host.
#[must_use]
pub const fn udp_blocked(settings: Settings) -> Output {
    Output {
        settings,
        nat_type: NatType::UdpBlocked,
        mapping: MappingBehavior::Unknown,
        filtering: FilteringBehavior::Unknown,
        port_preservation: PortPreservation::Unknown,
        hairpin: Hairpin::Unknown,
        server: None,
        local_addr: None,
        mapped_addr: None,
        rtt_micros: None,
    }
}
