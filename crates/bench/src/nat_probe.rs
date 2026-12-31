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

        let Some((test1, rtt_micros)) = stun_exchange(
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
        else {
            continue;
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
            let m2 = stun_exchange(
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
            .and_then(|(resp, _)| resp.mapped);

            let m3 = stun_exchange(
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
            .and_then(|(resp, _)| resp.mapped);
            (m2, m3)
        };

        // Filtering Tests II and III use a fresh bound UDP port so outbound packets from Mapping
        // Tests II/III to `other_server` do not open stateful conntrack pinholes beforehand.
        let sock_filter = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(|err| NetError::Transport(err.to_string()))?;
        let filter_change_ip_and_port = stun_exchange(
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
        .is_some();

        let filter_change_port = if filter_change_ip_and_port {
            true
        } else {
            stun_exchange(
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
            .is_some()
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
) -> Result<Option<(ParsedStunResponse, u64)>, NetError> {
    let mut buf = [0_u8; 1500];
    for attempt in 0..retries {
        if cancel.is_cancelled() {
            return Err(NetError::Cancelled);
        }
        *seq = seq.wrapping_add(1);
        let txid = next_txid(seed, *seq);
        let pkt = build_binding_request(txid, change_flags);
        let started = Instant::now();
        let _ = sock.send_to(&pkt, SocketAddr::V4(dest)).await;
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
                Ok(Ok((len, _))) => {
                    if let Some(parsed) = parse_binding_response(&buf[..len], &txid) {
                        let micros =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        return Ok(Some((parsed, micros.max(1))));
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
    }
    Ok(None)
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
        let _ = sender.send_to(&pkt, SocketAddr::V4(mapped_target)).await;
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
    use std::net::SocketAddrV4;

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
}
