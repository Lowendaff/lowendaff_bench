//! Pure-Rust UDP RFC 5389 / RFC 5780 STUN client for `network.nat`.
//!
//! Keeps all raw UDP sockets inside `bench` ("Only `bench` connects anywhere"): binds one
//! unconnected IPv4 socket for Mapping Tests I/II/III, a separate fresh IPv4 socket for Filtering
//! Tests II/III so outbound Mapping packets never create conntrack pinholes that mask stateful
//! filtering, and a third ephemeral socket for deterministic self-probe NAT hairpin verification.

use std::collections::hash_map::RandomState;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::time::Duration;
use std::time::Instant;

use bench_api::CancellationToken;
use bench_api::NatStunOutcome;
use bench_api::NatStunRaw;
use bench_api::NatStunSpec;
use bench_api::NetError;
use tokio::net::UdpSocket;

const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_CHANGE_REQUEST: u16 = 0x0003;
const ATTR_CHANGED_ADDRESS: u16 = 0x0005;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_OTHER_ADDRESS: u16 = 0x802c;
const CHANGE_IP_AND_PORT: u32 = 0x0000_0006;
const CHANGE_PORT_ONLY: u32 = 0x0000_0002;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(4);
const HAIRPIN_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(125);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedStunResponse {
    mapped: Option<SocketAddrV4>,
    other: Option<SocketAddrV4>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExchangeOutcome {
    Answered(ParsedStunResponse, u64),
    UnsupportedServer,
    TimedOut,
}

fn is_valid_response_source(
    dest: SocketAddrV4,
    src: SocketAddrV4,
    change_flags: Option<u32>,
) -> bool {
    match change_flags {
        None => src == dest,
        Some(CHANGE_IP_AND_PORT) => src.ip() != dest.ip() && src.port() != dest.port(),
        Some(CHANGE_PORT_ONLY) => src.ip() == dest.ip() && src.port() != dest.port(),
        Some(_) => false,
    }
}

/// Executes the RFC 5780 UDP STUN sequence against `spec`.
pub async fn probe(
    spec: &NatStunSpec,
    cancel: &CancellationToken,
) -> Result<NatStunOutcome, NetError> {
    use std::hash::BuildHasher;

    if cancel.is_cancelled() {
        return Err(NetError::Cancelled);
    }
    let primary_candidates =
        resolve_ipv4_targets(&spec.host, spec.port, spec.allow_local, cancel).await?;
    let mut seed = RandomState::new().hash_one((&spec.host, spec.port));
    let mut seq = 1_u64;
    let base_timeout = spec.timeout.max(Duration::from_millis(50));
    let retries = spec.retries.clamp(1, 4);

    for primary_server in primary_candidates {
        if cancel.is_cancelled() {
            return Err(NetError::Cancelled);
        }
        let sock_map = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(|err| NetError::Transport(err.to_string()))?;
        let map_port = match sock_map.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => return Err(NetError::Transport(err.to_string())),
        };
        let local_ip = route_local_ipv4(primary_server).await?;
        let local_addr = SocketAddrV4::new(local_ip, map_port);

        let (test1, rtt_micros) = match stun_exchange(
            &sock_map,
            primary_server,
            None,
            base_timeout,
            retries,
            &mut seed,
            &mut seq,
            cancel,
        )
        .await?
        {
            ExchangeOutcome::Answered(resp, rtt) => (resp, rtt),
            ExchangeOutcome::UnsupportedServer => return Ok(NatStunOutcome::UnsupportedServer),
            ExchangeOutcome::TimedOut => continue,
        };
        let Some(mapped_test1) = test1.mapped else {
            return Ok(NatStunOutcome::UnsupportedServer);
        };
        let Some(other_server) = test1.other else {
            return Ok(NatStunOutcome::UnsupportedServer);
        };
        if other_server.ip() == primary_server.ip()
            || other_server.port() == primary_server.port()
            || !is_allowed_ipv4(*other_server.ip(), spec.allow_local)
        {
            return Ok(NatStunOutcome::UnsupportedServer);
        }

        // Mapping Tests II and III reuse `sock_map` so outbound packets leave from the exact same
        // local UDP port. Skipped when `local_addr == mapped_test1` (no NAT on the interface).
        let (mapped_test2, mapped_test3) = if local_addr == mapped_test1 {
            (None, None)
        } else {
            let alt_ip_primary_port = SocketAddrV4::new(*other_server.ip(), primary_server.port());
            let m2 = match stun_exchange(
                &sock_map,
                alt_ip_primary_port,
                None,
                base_timeout,
                retries,
                &mut seed,
                &mut seq,
                cancel,
            )
            .await?
            {
                ExchangeOutcome::Answered(resp, _) => resp.mapped,
                ExchangeOutcome::UnsupportedServer => {
                    return Ok(NatStunOutcome::UnsupportedServer);
                }
                ExchangeOutcome::TimedOut => None,
            };

            let m3 = match stun_exchange(
                &sock_map,
                other_server,
                None,
                base_timeout,
                retries,
                &mut seed,
                &mut seq,
                cancel,
            )
            .await?
            {
                ExchangeOutcome::Answered(resp, _) => resp.mapped,
                ExchangeOutcome::UnsupportedServer => {
                    return Ok(NatStunOutcome::UnsupportedServer);
                }
                ExchangeOutcome::TimedOut => None,
            };
            if m2.is_none() && m3.is_none() {
                return Ok(NatStunOutcome::UnsupportedServer);
            }
            (m2, m3)
        };

        // Filtering Tests II and III use a fresh bound UDP port so outbound packets from Mapping
        // Tests II/III to `other_server` do not open stateful conntrack pinholes beforehand.
        let sock_filter = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(|err| NetError::Transport(err.to_string()))?;
        let filter_change_ip_and_port = match stun_exchange(
            &sock_filter,
            primary_server,
            Some(CHANGE_IP_AND_PORT),
            base_timeout,
            retries,
            &mut seed,
            &mut seq,
            cancel,
        )
        .await?
        {
            ExchangeOutcome::Answered(_, _) => true,
            ExchangeOutcome::UnsupportedServer => return Ok(NatStunOutcome::UnsupportedServer),
            ExchangeOutcome::TimedOut => false,
        };

        let filter_change_port = if filter_change_ip_and_port {
            true
        } else {
            match stun_exchange(
                &sock_filter,
                primary_server,
                Some(CHANGE_PORT_ONLY),
                base_timeout,
                retries,
                &mut seed,
                &mut seq,
                cancel,
            )
            .await?
            {
                ExchangeOutcome::Answered(_, _) => true,
                ExchangeOutcome::UnsupportedServer => {
                    return Ok(NatStunOutcome::UnsupportedServer);
                }
                ExchangeOutcome::TimedOut => false,
            }
        };

        let hairpin = if local_addr.ip() == mapped_test1.ip() {
            None
        } else {
            Some(probe_hairpin(&sock_map, mapped_test1, &mut seed, &mut seq, cancel).await?)
        };

        return Ok(NatStunOutcome::Probed(NatStunRaw {
            primary_server,
            other_server,
            local_addr,
            mapped_test1,
            mapped_test2,
            mapped_test3,
            rtt_micros,
            filter_change_ip_and_port,
            filter_change_port,
            hairpin,
        }));
    }

    Ok(NatStunOutcome::Unreachable)
}

#[allow(clippy::too_many_arguments)]
async fn stun_exchange(
    sock: &UdpSocket,
    dest: SocketAddrV4,
    change_flags: Option<u32>,
    base_timeout: Duration,
    retries: u8,
    seed: &mut u64,
    seq: &mut u64,
    cancel: &CancellationToken,
) -> Result<ExchangeOutcome, NetError> {
    let mut buf = [0_u8; 1500];
    for attempt in 0..retries {
        if cancel.is_cancelled() {
            return Err(NetError::Cancelled);
        }
        *seq = seq.wrapping_add(1);
        let txid = next_txid(seed, *seq);
        let pkt = build_binding_request(txid, change_flags);
        let started = Instant::now();
        if sock.send_to(&pkt, SocketAddr::V4(dest)).await.is_err() {
            continue;
        }
        let step_timeout = if attempt == 0 {
            base_timeout
        } else {
            base_timeout.saturating_add(base_timeout / 2)
        };
        let deadline = started + step_timeout;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let recv_res = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(NetError::Cancelled),
                res = tokio::time::timeout(remaining, sock.recv_from(&mut buf)) => res,
            };
            match recv_res {
                Ok(Ok((len, peer))) => {
                    let SocketAddr::V4(src) = peer else {
                        continue;
                    };
                    if change_flags.is_none() && src != dest {
                        continue;
                    }
                    if let Some(parsed) = parse_binding_response(&buf[..len], &txid) {
                        if !is_valid_response_source(dest, src, change_flags) {
                            return Ok(ExchangeOutcome::UnsupportedServer);
                        }
                        let micros =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        return Ok(ExchangeOutcome::Answered(parsed, micros.max(1)));
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
    }
    Ok(ExchangeOutcome::TimedOut)
}

async fn probe_hairpin(
    sock_map: &UdpSocket,
    mapped_target: SocketAddrV4,
    seed: &mut u64,
    seq: &mut u64,
    cancel: &CancellationToken,
) -> Result<bool, NetError> {
    let Ok(sender) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).await else {
        return Ok(false);
    };
    *seq = seq.wrapping_add(1);
    let txid = next_txid(seed, *seq);
    let pkt = build_binding_request(txid, None);
    let mut buf = [0_u8; 512];
    for _ in 0..2 {
        if cancel.is_cancelled() {
            return Err(NetError::Cancelled);
        }
        if sender
            .send_to(&pkt, SocketAddr::V4(mapped_target))
            .await
            .is_err()
        {
            continue;
        }
        let deadline = Instant::now() + HAIRPIN_ATTEMPT_TIMEOUT;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let recv_res = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(NetError::Cancelled),
                res = tokio::time::timeout(remaining, sock_map.recv_from(&mut buf)) => res,
            };
            match recv_res {
                Ok(Ok((len, _))) => {
                    if is_matching_binding_request(&buf[..len], &txid) {
                        return Ok(true);
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
    }
    Ok(false)
}

async fn route_local_ipv4(dest: SocketAddrV4) -> Result<Ipv4Addr, NetError> {
    let probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    probe
        .connect(SocketAddr::V4(dest))
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    match probe.local_addr() {
        Ok(SocketAddr::V4(v4)) => Ok(*v4.ip()),
        Ok(SocketAddr::V6(_)) => Err(NetError::NoAddress),
        Err(err) => Err(NetError::Transport(err.to_string())),
    }
}

async fn resolve_ipv4_targets(
    host: &str,
    port: u16,
    allow_local: bool,
    cancel: &CancellationToken,
) -> Result<Vec<SocketAddrV4>, NetError> {
    let clean = host.trim();
    if let Ok(v4) = clean.parse::<Ipv4Addr>() {
        if !is_allowed_ipv4(v4, allow_local) {
            return Err(NetError::Transport(
                "non-public STUN target address refused".to_owned(),
            ));
        }
        return Ok(vec![SocketAddrV4::new(v4, port)]);
    }
    if clean.parse::<IpAddr>().is_ok() {
        return Err(NetError::NoAddress);
    }
    let lookup = tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((clean, port)));
    let resolved = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(NetError::Cancelled),
        res = lookup => match res {
            Ok(Ok(addrs)) => addrs,
            Ok(Err(err)) => return Err(NetError::Transport(err.to_string())),
            Err(_) => return Err(NetError::TimedOut),
        },
    };
    let mut v4_addrs = Vec::new();
    for addr in resolved {
        if let SocketAddr::V4(v4) = addr {
            v4_addrs.push(v4);
        }
    }
    if v4_addrs.is_empty() {
        return Err(NetError::NoAddress);
    }
    let mut safe = Vec::new();
    for addr in v4_addrs {
        if is_allowed_ipv4(*addr.ip(), allow_local) && !safe.contains(&addr) {
            safe.push(addr);
        }
    }
    if safe.is_empty() {
        Err(NetError::Transport(
            "STUN host resolved to non-public address".to_owned(),
        ))
    } else {
        Ok(safe)
    }
}

fn is_allowed_ipv4(ip: Ipv4Addr, allow_local: bool) -> bool {
    (allow_local && ip.is_loopback()) || bench_api::is_routable_endpoint_ip(IpAddr::V4(ip))
}

fn next_txid(state: &mut u64, seq: u64) -> [u8; 12] {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(seq ^ 0x9e37_79b9_7f4a_7c15);
    let hi = *state;
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
    let lo = (*state >> 32) as u32;
    let mut out = [0_u8; 12];
    out[..8].copy_from_slice(&hi.to_le_bytes());
    out[8..12].copy_from_slice(&lo.to_le_bytes());
    out
}

fn build_binding_request(txid: [u8; 12], change_flags: Option<u32>) -> Vec<u8> {
    let attr_len: u16 = if change_flags.is_some() { 8 } else { 0 };
    let mut pkt = Vec::with_capacity(20 + usize::from(attr_len));
    pkt.extend_from_slice(&BINDING_REQUEST.to_be_bytes());
    pkt.extend_from_slice(&attr_len.to_be_bytes());
    pkt.extend_from_slice(&MAGIC_COOKIE);
    pkt.extend_from_slice(&txid);
    if let Some(flags) = change_flags {
        pkt.extend_from_slice(&ATTR_CHANGE_REQUEST.to_be_bytes());
        pkt.extend_from_slice(&4_u16.to_be_bytes());
        pkt.extend_from_slice(&flags.to_be_bytes());
    }
    pkt
}

fn is_matching_binding_request(buf: &[u8], expected_txid: &[u8; 12]) -> bool {
    buf.len() >= 20
        && u16::from_be_bytes([buf[0], buf[1]]) == BINDING_REQUEST
        && buf[4..8] == MAGIC_COOKIE
        && &buf[8..20] == expected_txid
}

fn parse_binding_response(buf: &[u8], expected_txid: &[u8; 12]) -> Option<ParsedStunResponse> {
    if buf.len() < 20
        || u16::from_be_bytes([buf[0], buf[1]]) != BINDING_RESPONSE
        || buf[4..8] != MAGIC_COOKIE
        || &buf[8..20] != expected_txid
    {
        return None;
    }
    let msg_len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    let end = (20 + msg_len).min(buf.len());
    let mut xor_mapped = None;
    let mut plain_mapped = None;
    let mut other_addr = None;
    let mut changed_addr = None;

    let mut pos = 20;
    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]));
        let val_start = pos + 4;
        let val_end = val_start.saturating_add(attr_len);
        if val_end > end {
            break;
        }
        let val = &buf[val_start..val_end];
        match attr_type {
            ATTR_XOR_MAPPED_ADDRESS => xor_mapped = decode_ipv4_attr(val, true),
            ATTR_MAPPED_ADDRESS => plain_mapped = decode_ipv4_attr(val, false),
            ATTR_OTHER_ADDRESS => other_addr = decode_ipv4_attr(val, false),
            ATTR_CHANGED_ADDRESS => changed_addr = decode_ipv4_attr(val, false),
            _ => {}
        }
        let padded = (attr_len + 3) & !3;
        pos = val_start.saturating_add(padded);
    }

    Some(ParsedStunResponse {
        mapped: xor_mapped.or(plain_mapped),
        other: other_addr.or(changed_addr),
    })
}

fn decode_ipv4_attr(val: &[u8], xored: bool) -> Option<SocketAddrV4> {
    if val.len() < 8 || val[1] != 0x01 {
        return None;
    }
    let raw_port = u16::from_be_bytes([val[2], val[3]]);
    let (port, ip) = if xored {
        (
            raw_port ^ 0x2112,
            Ipv4Addr::new(
                val[4] ^ MAGIC_COOKIE[0],
                val[5] ^ MAGIC_COOKIE[1],
                val[6] ^ MAGIC_COOKIE[2],
                val[7] ^ MAGIC_COOKIE[3],
            ),
        )
    } else {
        (raw_port, Ipv4Addr::new(val[4], val[5], val[6], val[7]))
    };
    (port > 0).then(|| SocketAddrV4::new(ip, port))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::SocketAddr;
    use std::net::SocketAddrV4;
    use std::time::Duration;
    use std::time::Instant;

    use bench_api::CancellationToken;
    use bench_api::NatStunOutcome;
    use bench_api::NatStunSpec;
    use tokio::net::UdpSocket;

    fn encode_stun_response(
        txid: [u8; 12],
        mapped: SocketAddrV4,
        other: Option<SocketAddrV4>,
    ) -> Vec<u8> {
        let mut attrs = Vec::new();
        let xport = (mapped.port() ^ 0x2112).to_be_bytes();
        let m_ip = mapped.ip().octets();
        attrs.extend_from_slice(&[
            0x00,
            0x20,
            0x00,
            0x08,
            0x00,
            0x01,
            xport[0],
            xport[1],
            m_ip[0] ^ super::MAGIC_COOKIE[0],
            m_ip[1] ^ super::MAGIC_COOKIE[1],
            m_ip[2] ^ super::MAGIC_COOKIE[2],
            m_ip[3] ^ super::MAGIC_COOKIE[3],
        ]);
        if let Some(other_addr) = other {
            let oport = other_addr.port().to_be_bytes();
            let o_ip = other_addr.ip().octets();
            attrs.extend_from_slice(&[
                0x80, 0x2c, 0x00, 0x08, 0x00, 0x01, oport[0], oport[1], o_ip[0], o_ip[1], o_ip[2],
                o_ip[3],
            ]);
        }
        let len = u16::try_from(attrs.len()).expect("STUN attributes fit u16");
        let mut resp = Vec::with_capacity(20 + attrs.len());
        resp.extend_from_slice(&super::BINDING_RESPONSE.to_be_bytes());
        resp.extend_from_slice(&len.to_be_bytes());
        resp.extend_from_slice(&super::MAGIC_COOKIE);
        resp.extend_from_slice(&txid);
        resp.extend_from_slice(&attrs);
        resp
    }

    fn parse_change_flags(pkt: &[u8]) -> Option<u32> {
        if pkt.len() < 20 {
            return None;
        }
        let msg_len = usize::from(u16::from_be_bytes([pkt[2], pkt[3]]));
        let end = (20 + msg_len).min(pkt.len());
        let mut pos = 20;
        while pos + 4 <= end {
            let attr_type = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
            let attr_len = usize::from(u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]));
            let val_start = pos + 4;
            let val_end = val_start.saturating_add(attr_len);
            if val_end > end {
                break;
            }
            if attr_type == super::ATTR_CHANGE_REQUEST && attr_len >= 4 {
                return Some(u32::from_be_bytes([
                    pkt[val_start],
                    pkt[val_start + 1],
                    pkt[val_start + 2],
                    pkt[val_start + 3],
                ]));
            }
            pos = val_start.saturating_add((attr_len + 3) & !3);
        }
        None
    }

    fn v4_local_addr(sock: &UdpSocket) -> SocketAddrV4 {
        match sock.local_addr().expect("bound IPv4 socket address") {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(v6) => panic!("expected IPv4 socket address, got {v6}"),
        }
    }

    #[test]
    fn stun_request_and_response_codec_decodes_xor_mapped_and_other_address() {
        let txid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let req = super::build_binding_request(txid, Some(super::CHANGE_IP_AND_PORT));
        assert_eq!(req.len(), 28);
        assert!(super::is_matching_binding_request(&req, &txid));
        assert_eq!(
            &req[20..28],
            &[0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x00, 0x06]
        );

        // Build Binding Success Response with padded unknown attribute, XOR-MAPPED-ADDRESS
        // (198.51.100.42:54321), and OTHER-ADDRESS (203.0.113.9:3479).
        let mut attrs = Vec::new();
        // Padded 5-byte SOFTWARE attribute (0x8022) -> padded to 8 bytes.
        attrs.extend_from_slice(&[
            0x80, 0x22, 0x00, 0x05, b't', b'e', b's', b't', b'1', 0, 0, 0,
        ]);
        // XOR-MAPPED-ADDRESS (0x0020): port 54321 ^ 0x2112, IP 198.51.100.42 ^ cookie.
        let xport = (54321_u16 ^ 0x2112).to_be_bytes();
        attrs.extend_from_slice(&[
            0x00,
            0x20,
            0x00,
            0x08,
            0x00,
            0x01,
            xport[0],
            xport[1],
            198 ^ 0x21,
            51 ^ 0x12,
            100 ^ 0xa4,
            42 ^ 0x42,
        ]);
        // OTHER-ADDRESS (0x802c): 203.0.113.9:3479.
        let oport = 3479_u16.to_be_bytes();
        attrs.extend_from_slice(&[
            0x80, 0x2c, 0x00, 0x08, 0x00, 0x01, oport[0], oport[1], 203, 0, 113, 9,
        ]);

        let mut resp = Vec::new();
        resp.extend_from_slice(&super::BINDING_RESPONSE.to_be_bytes());
        resp.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
        resp.extend_from_slice(&super::MAGIC_COOKIE);
        resp.extend_from_slice(&txid);
        resp.extend_from_slice(&attrs);

        let parsed = super::parse_binding_response(&resp, &txid).expect("valid response");
        assert_eq!(
            parsed.mapped,
            Some(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 42), 54321))
        );
        assert_eq!(
            parsed.other,
            Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 3479))
        );
        assert!(super::parse_binding_response(&resp, &[0; 12]).is_none());
    }

    #[test]
    fn response_source_validation_enforces_rfc5780_change_request_contract() {
        let dest = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 3478);
        let same_ip_same_port = dest;
        let same_ip_diff_port = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 3479);
        let diff_ip_same_port = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 11), 3478);
        let diff_ip_diff_port = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 11), 3479);

        assert!(super::is_valid_response_source(
            dest,
            same_ip_same_port,
            None
        ));
        assert!(!super::is_valid_response_source(
            dest,
            same_ip_diff_port,
            None
        ));
        assert!(!super::is_valid_response_source(
            dest,
            diff_ip_same_port,
            None
        ));
        assert!(!super::is_valid_response_source(
            dest,
            diff_ip_diff_port,
            None
        ));

        assert!(!super::is_valid_response_source(
            dest,
            same_ip_same_port,
            Some(super::CHANGE_IP_AND_PORT)
        ));
        assert!(!super::is_valid_response_source(
            dest,
            same_ip_diff_port,
            Some(super::CHANGE_IP_AND_PORT)
        ));
        assert!(!super::is_valid_response_source(
            dest,
            diff_ip_same_port,
            Some(super::CHANGE_IP_AND_PORT)
        ));
        assert!(super::is_valid_response_source(
            dest,
            diff_ip_diff_port,
            Some(super::CHANGE_IP_AND_PORT)
        ));

        assert!(!super::is_valid_response_source(
            dest,
            same_ip_same_port,
            Some(super::CHANGE_PORT_ONLY)
        ));
        assert!(super::is_valid_response_source(
            dest,
            same_ip_diff_port,
            Some(super::CHANGE_PORT_ONLY)
        ));
        assert!(!super::is_valid_response_source(
            dest,
            diff_ip_same_port,
            Some(super::CHANGE_PORT_ONLY)
        ));
        assert!(!super::is_valid_response_source(
            dest,
            diff_ip_diff_port,
            Some(super::CHANGE_PORT_ONLY)
        ));
    }

    #[tokio::test]
    async fn stun_exchange_ignores_stray_sources_and_skips_recv_wait_on_send_error() {
        let client = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind client");
        let primary = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind primary");
        let stray = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind stray");
        let primary_addr = v4_local_addr(&primary);

        let responder = tokio::spawn(async move {
            let mut buf = [0_u8; 512];
            // Round 1: stray replies first with matching txid, then primary replies.
            let (len, peer) = primary.recv_from(&mut buf).await.expect("recv round 1");
            assert!(len >= 20, "STUN header must be at least 20 bytes");
            let mut txid = [0_u8; 12];
            txid.copy_from_slice(&buf[8..20]);
            let bogus = encode_stun_response(
                txid,
                SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 99), 9999),
                None,
            );
            stray.send_to(&bogus, peer).await.expect("send stray");
            tokio::time::sleep(Duration::from_millis(10)).await;
            let real = encode_stun_response(
                txid,
                SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 42000),
                None,
            );
            primary.send_to(&real, peer).await.expect("send real");

            // Round 2: only stray replies; primary stays silent.
            let (_, peer2) = primary.recv_from(&mut buf).await.expect("recv round 2");
            txid.copy_from_slice(&buf[8..20]);
            let bogus2 = encode_stun_response(
                txid,
                SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 99), 9999),
                None,
            );
            stray
                .send_to(&bogus2, peer2)
                .await
                .expect("send stray only");
        });

        let cancel = CancellationToken::new();
        let mut seed = 7_u64;
        let mut seq = 0_u64;
        let first = super::stun_exchange(
            &client,
            primary_addr,
            None,
            Duration::from_millis(250),
            1,
            &mut seed,
            &mut seq,
            &cancel,
        )
        .await
        .expect("round 1 exchange");
        match first {
            super::ExchangeOutcome::Answered(parsed, _) => {
                assert_eq!(
                    parsed.mapped,
                    Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 42000)),
                    "stray packet from non-dest port must be ignored"
                );
            }
            other => panic!("expected Answered from primary server, got {other:?}"),
        }

        let second = super::stun_exchange(
            &client,
            primary_addr,
            None,
            Duration::from_millis(60),
            1,
            &mut seed,
            &mut seq,
            &cancel,
        )
        .await
        .expect("round 2 exchange");
        assert_eq!(
            second,
            super::ExchangeOutcome::TimedOut,
            "stray reply alone must time out instead of being accepted"
        );
        responder.await.expect("responder task");

        // Fast-fail `send_to`: a loopback-bound socket cannot send to a public destination, so
        // `stun_exchange` must skip the 2 s + 3 s `recv_from` timeout wait immediately.
        let started = Instant::now();
        let fast_fail = super::stun_exchange(
            &client,
            SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 3478),
            None,
            Duration::from_secs(2),
            2,
            &mut seed,
            &mut seq,
            &cancel,
        )
        .await
        .expect("fast-fail send_to exchange");
        assert_eq!(fast_fail, super::ExchangeOutcome::TimedOut);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "send_to failure must not block waiting on recv_from timeout: {:?}",
            started.elapsed()
        );
    }

    #[derive(Clone, Copy)]
    enum ChangeReplyMode {
        IpAndPortFromSameAddr,
        IpAndPortFromSameIpAltPort,
        PortOnlyFromSamePort,
        PortOnlyFromAltPort,
    }

    async fn run_change_request_mode(mode: ChangeReplyMode) -> NatStunOutcome {
        let s_p1 = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind s_p1");
        let s_p2 = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind s_p2");
        let p1_addr = v4_local_addr(&s_p1);
        let p2_port = v4_local_addr(&s_p2).port();
        let advertised_other = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), p2_port);

        let server = tokio::spawn(async move {
            let mut buf = [0_u8; 512];
            while let Ok((len, peer)) = s_p1.recv_from(&mut buf).await {
                if len < 20 {
                    continue;
                }
                let SocketAddr::V4(peer_v4) = peer else {
                    continue;
                };
                let mut txid = [0_u8; 12];
                txid.copy_from_slice(&buf[8..20]);
                let resp = encode_stun_response(txid, peer_v4, Some(advertised_other));
                match parse_change_flags(&buf[..len]) {
                    None => {
                        let _ = s_p1.send_to(&resp, peer).await;
                    }
                    Some(super::CHANGE_IP_AND_PORT) => match mode {
                        ChangeReplyMode::IpAndPortFromSameAddr => {
                            let _ = s_p1.send_to(&resp, peer).await;
                            break;
                        }
                        ChangeReplyMode::IpAndPortFromSameIpAltPort => {
                            let _ = s_p2.send_to(&resp, peer).await;
                            break;
                        }
                        ChangeReplyMode::PortOnlyFromSamePort
                        | ChangeReplyMode::PortOnlyFromAltPort => {}
                    },
                    Some(super::CHANGE_PORT_ONLY) => {
                        match mode {
                            ChangeReplyMode::PortOnlyFromSamePort => {
                                let _ = s_p1.send_to(&resp, peer).await;
                            }
                            ChangeReplyMode::PortOnlyFromAltPort => {
                                let _ = s_p2.send_to(&resp, peer).await;
                            }
                            _ => {}
                        }
                        break;
                    }
                    Some(_) => break,
                }
            }
        });

        let spec = NatStunSpec {
            host: "127.0.0.1".to_owned(),
            port: p1_addr.port(),
            allow_local: true,
            timeout: Duration::from_millis(60),
            retries: 1,
        };
        let cancel = CancellationToken::new();
        let outcome = super::probe(&spec, &cancel).await.expect("probe completes");
        server.abort();
        outcome
    }

    #[tokio::test]
    async fn probe_rejects_violated_change_request_reply_sources_and_accepts_valid_port_change() {
        assert_eq!(
            run_change_request_mode(ChangeReplyMode::IpAndPortFromSameAddr).await,
            NatStunOutcome::UnsupportedServer,
            "CHANGE_IP_AND_PORT answered from primary IP:port must be rejected"
        );
        assert_eq!(
            run_change_request_mode(ChangeReplyMode::IpAndPortFromSameIpAltPort).await,
            NatStunOutcome::UnsupportedServer,
            "CHANGE_IP_AND_PORT answered from primary IP on alt port must be rejected"
        );
        assert_eq!(
            run_change_request_mode(ChangeReplyMode::PortOnlyFromSamePort).await,
            NatStunOutcome::UnsupportedServer,
            "CHANGE_PORT_ONLY answered from primary port must be rejected"
        );
        match run_change_request_mode(ChangeReplyMode::PortOnlyFromAltPort).await {
            NatStunOutcome::Probed(raw) => {
                assert!(
                    !raw.filter_change_ip_and_port && raw.filter_change_port,
                    "valid CHANGE_PORT_ONLY from primary IP + alt port must succeed"
                );
            }
            other => panic!("expected Probed for valid CHANGE_PORT_ONLY reply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn probe_returns_unsupported_server_when_behind_nat_and_secondary_ip_is_dead() {
        let s_p1 = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind primary");
        let p1_port = v4_local_addr(&s_p1).port();
        let dead_other =
            SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), p1_port.wrapping_add(1).max(1));

        let server = tokio::spawn(async move {
            let mut buf = [0_u8; 512];
            if let Ok((len, peer)) = s_p1.recv_from(&mut buf).await
                && len >= 20
            {
                let mut txid = [0_u8; 12];
                txid.copy_from_slice(&buf[8..20]);
                // Return a synthetic reflexive address != local 127.0.0.1 so `probe` enters
                // behind-NAT Mapping Tests II & III against `dead_other`.
                let nat_mapped = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 54321);
                let resp = encode_stun_response(txid, nat_mapped, Some(dead_other));
                let _ = s_p1.send_to(&resp, peer).await;
            }
        });

        let spec = NatStunSpec {
            host: "127.0.0.1".to_owned(),
            port: p1_port,
            allow_local: true,
            timeout: Duration::from_millis(50),
            retries: 1,
        };
        let cancel = CancellationToken::new();
        let outcome = super::probe(&spec, &cancel).await.expect("probe completes");
        server.abort();
        assert_eq!(
            outcome,
            NatStunOutcome::UnsupportedServer,
            "dead secondary STUN IP behind NAT must return UnsupportedServer for fallback"
        );
    }
}
