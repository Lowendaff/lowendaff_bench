//! Direct DNS `A` lookups (for DNSBL checks) and non-intrusive TCP port-25 SMTP banner probes.
//! Kept in `bench` so plugins never open sockets of their own.

use std::collections::hash_map::RandomState;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::sync::atomic::AtomicU16;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use bench_api::CancellationToken;
use bench_api::CloudflareStun;
use bench_api::CloudflareStunSpec;
use bench_api::CloudflareTransfer;
use bench_api::CloudflareTransferSpec;
use bench_api::DnsAnswer;
use bench_api::DnsRecords;
use bench_api::FamilyFilter;
use bench_api::InetspeedTarget;
use bench_api::InetspeedTransfer;
use bench_api::InetspeedTransferSpec;
use bench_api::IpFamily;
use bench_api::NatStunOutcome;
use bench_api::NatStunSpec;
use bench_api::NetClient;
use bench_api::NetError;
use bench_api::NetFuture;
use bench_api::SmtpBanner;
use bench_api::TaierAdmission;
use bench_api::TaierStreamSpec;
use bench_api::TaierTransfer;
use bench_api::TcpPingOutcome;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpSocket;
use tokio::net::TcpStream;
use tokio::net::UdpSocket;

use crate::cloudflare_probe;
use crate::inetspeed_probe;
use crate::locale;
use crate::nat_probe;
use crate::taier_probe;

/// Default DNS port.
const DNS_PORT: u16 = 53;

/// Most resolvers tried from `/etc/resolv.conf`.
const MAX_RESOLVERS: usize = 3;

/// Maximum bytes read from an SMTP banner line.
const BANNER_LIMIT: usize = 512;

/// Maximum bytes accepted from a TCP DNS reply.
const MAX_DNS_TCP: usize = 16 * 1024;

/// Maximum bytes read from `/etc/resolv.conf`.
const MAX_RESOLV_CONF: u64 = 64 * 1024;

static TX_SEQ: AtomicU16 = AtomicU16::new(1);

fn next_tx_id(qname: &str, resolver: SocketAddr) -> u16 {
    use std::hash::BuildHasher;

    let seq = TX_SEQ.fetch_add(1, Ordering::Relaxed);
    let digest = RandomState::new().hash_one((qname, resolver, seq));
    let folded = ((digest >> 16) ^ digest) & 0xffff;
    u16::try_from(folded).unwrap_or(seq)
}

/// Direct DNS `A` and TCP SMTP banner prober.
#[derive(Debug, Default, Clone, Copy)]
pub struct NetProbers;

impl NetProbers {
    /// Creates a new [`NetProbers`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Queries `A` records for `qname` against `server` or `/etc/resolv.conf`.
    pub async fn query_a(
        &self,
        qname: &str,
        server: Option<SocketAddr>,
        timeout: Duration,
    ) -> Result<DnsAnswer, NetError> {
        let records = self
            .query_dns(IpFamily::Ipv4, qname, server, timeout, false)
            .await?;
        let mut v4_addrs = Vec::new();
        for addr in records.addresses {
            if let IpAddr::V4(v4) = addr {
                v4_addrs.push(v4);
            }
        }
        if v4_addrs.is_empty() {
            Ok(DnsAnswer::NotFound)
        } else {
            Ok(DnsAnswer::Addresses(v4_addrs))
        }
    }

    /// Queries `A` (`IpFamily::Ipv4`) or `AAAA` (`IpFamily::Ipv6`) records for `qname` against
    /// `server` (when set) or `/etc/hosts` followed by `/etc/resolv.conf`.
    pub async fn query_records(
        &self,
        family: IpFamily,
        qname: &str,
        server: Option<SocketAddr>,
        timeout: Duration,
    ) -> Result<DnsRecords, NetError> {
        self.query_dns(family, qname, server, timeout, server.is_none())
            .await
    }

    async fn query_dns(
        &self,
        family: IpFamily,
        qname: &str,
        server: Option<SocketAddr>,
        timeout: Duration,
        check_hosts: bool,
    ) -> Result<DnsRecords, NetError> {
        let deadline = tokio::time::Instant::now() + timeout;
        if check_hosts
            && let Ok(Some(hosts)) =
                tokio::time::timeout_at(deadline, lookup_etc_hosts(family, qname)).await
        {
            return Ok(DnsRecords {
                addresses: hosts,
                has_cname: false,
                from_hosts: true,
            });
        }
        let resolvers = match server {
            Some(addr) => vec![addr],
            None => tokio::time::timeout_at(deadline, read_resolv_conf())
                .await
                .map_err(|_| NetError::TimedOut)??,
        };
        if resolvers.is_empty() {
            return Err(NetError::NoResolver);
        }
        let qtype = match family {
            IpFamily::Ipv4 => 1_u16,
            IpFamily::Ipv6 => 28_u16,
        };
        let per_try = (timeout / u32::try_from(resolvers.len()).unwrap_or(1))
            .max(Duration::from_millis(800))
            .min(timeout);
        let mut last_err = NetError::NoResolver;
        for resolver in resolvers {
            let Some(remaining) = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(NetError::TimedOut);
            };
            let tx_id = next_tx_id(qname, resolver);
            let query = encode_query(tx_id, qname, qtype)?;
            let attempt_limit = per_try.min(remaining);
            match tokio::time::timeout(
                attempt_limit,
                query_resolver(resolver, &query, tx_id, qtype),
            )
            .await
            {
                Ok(Ok(answer)) => return Ok(answer),
                Ok(Err(err)) => last_err = err,
                Err(_) => last_err = NetError::TimedOut,
            }
        }
        Err(last_err)
    }

    /// Connects to `host:port` over `family`, reads the three-digit SMTP greeting code, sends
    /// `QUIT\r\n`, and closes the socket.
    pub async fn probe_smtp(
        &self,
        family: IpFamily,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<SmtpBanner, NetError> {
        let ipv6 = family == IpFamily::Ipv6;
        let outcome =
            match tokio::time::timeout(timeout, connect_and_read_banner(host, port, ipv6)).await {
                Ok(result) => result,
                Err(_) => Err(NetError::TimedOut),
            };
        let summary = match &outcome {
            Ok(banner) => format!("SMTP {}", banner.code),
            Err(err) => net_error_summary(err),
        };
        tracing::debug!("{}", locale::words().smtp_probe(host, port, ipv6, &summary));
        outcome
    }
}

impl NetClient for NetProbers {
    fn dns_a<'a>(
        &'a self,
        qname: &'a str,
        server: Option<SocketAddr>,
        timeout: Duration,
    ) -> NetFuture<'a, DnsAnswer> {
        Box::pin(async move { self.query_a(qname, server, timeout).await })
    }

    fn dns_lookup<'a>(
        &'a self,
        family: IpFamily,
        qname: &'a str,
        server: Option<SocketAddr>,
        timeout: Duration,
    ) -> NetFuture<'a, DnsRecords> {
        Box::pin(async move { self.query_records(family, qname, server, timeout).await })
    }

    fn smtp_banner<'a>(
        &'a self,
        family: IpFamily,
        host: &'a str,
        port: u16,
        timeout: Duration,
    ) -> NetFuture<'a, SmtpBanner> {
        Box::pin(async move { self.probe_smtp(family, host, port, timeout).await })
    }

    fn taier_acquire<'a>(
        &'a self,
        ip: Ipv4Addr,
        port: u16,
        query: &'a str,
        timeout: Duration,
    ) -> NetFuture<'a, TaierAdmission> {
        Box::pin(async move { taier_probe::acquire(ip, port, query, timeout).await })
    }

    fn taier_release<'a>(
        &'a self,
        ip: Ipv4Addr,
        port: u16,
        key: &'a str,
        timeout: Duration,
    ) -> NetFuture<'a, ()> {
        Box::pin(async move {
            taier_probe::release(ip, port, key, timeout).await;
            Ok(())
        })
    }

    fn taier_download<'a>(
        &'a self,
        spec: &'a TaierStreamSpec,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, TaierTransfer> {
        Box::pin(async move { taier_probe::download(spec, cancel).await })
    }

    fn taier_upload<'a>(
        &'a self,
        spec: &'a TaierStreamSpec,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, TaierTransfer> {
        Box::pin(async move { taier_probe::upload(spec, cancel).await })
    }

    fn cloudflare_download<'a>(
        &'a self,
        spec: &'a CloudflareTransferSpec,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, CloudflareTransfer> {
        Box::pin(async move { cloudflare_probe::download(spec, cancel).await })
    }

    fn cloudflare_upload<'a>(
        &'a self,
        spec: &'a CloudflareTransferSpec,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, CloudflareTransfer> {
        Box::pin(async move { cloudflare_probe::upload(spec, cancel).await })
    }

    fn cloudflare_udp_loss<'a>(
        &'a self,
        spec: &'a CloudflareStunSpec,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, CloudflareStun> {
        Box::pin(async move { cloudflare_probe::udp_loss(spec, cancel).await })
    }

    fn inetspeed_resolve<'a>(
        &'a self,
        host: &'a str,
        families: FamilyFilter,
        timeout: Duration,
    ) -> NetFuture<'a, Vec<IpAddr>> {
        Box::pin(async move { inetspeed_probe::resolve_system(host, families, timeout).await })
    }

    fn inetspeed_probe_rtt<'a>(
        &'a self,
        target: &'a InetspeedTarget,
        count: u8,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, Vec<u64>> {
        Box::pin(async move { inetspeed_probe::probe_rtt(target, count, timeout, cancel).await })
    }

    fn inetspeed_transfer<'a>(
        &'a self,
        spec: &'a InetspeedTransferSpec,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, InetspeedTransfer> {
        Box::pin(async move { inetspeed_probe::transfer(spec, cancel).await })
    }

    fn resolve_endpoint<'a>(
        &'a self,
        family: IpFamily,
        host: &'a str,
        port: u16,
        allow_local: bool,
        timeout: Duration,
    ) -> NetFuture<'a, SocketAddr> {
        Box::pin(
            async move { resolve_tcp_endpoint(family, host, port, allow_local, timeout).await },
        )
    }

    fn tcp_ping<'a>(
        &'a self,
        addr: SocketAddr,
        allow_local: bool,
        timeout: Duration,
    ) -> NetFuture<'a, TcpPingOutcome> {
        Box::pin(async move { probe_tcp_ping(addr, allow_local, timeout).await })
    }

    fn nat_stun<'a>(
        &'a self,
        spec: &'a NatStunSpec,
        cancel: &'a CancellationToken,
    ) -> NetFuture<'a, NatStunOutcome> {
        Box::pin(async move { nat_probe::probe(spec, cancel).await })
    }
}

async fn read_resolv_conf() -> Result<Vec<SocketAddr>, NetError> {
    let file = tokio::fs::File::open("/etc/resolv.conf")
        .await
        .map_err(|_| NetError::NoResolver)?;
    let mut raw = Vec::new();
    file.take(MAX_RESOLV_CONF)
        .read_to_end(&mut raw)
        .await
        .map_err(|_| NetError::NoResolver)?;
    let text = String::from_utf8_lossy(&raw);
    Ok(parse_resolv_conf(&text))
}

fn parse_resolv_conf(text: &str) -> Vec<SocketAddr> {
    parse_resolv_conf_with_zone(text, lookup_interface_index)
}

fn lookup_interface_index(zone: &str) -> u32 {
    if zone.is_empty()
        || zone.len() > 64
        || zone
            .bytes()
            .any(|b| b == b'/' || b == 0 || b.is_ascii_control())
    {
        return 0;
    }
    std::fs::read_to_string(format!("/sys/class/net/{zone}/ifindex"))
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

fn parse_resolv_conf_with_zone(
    text: &str,
    mut resolve_zone: impl FnMut(&str) -> u32,
) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or_default().trim();
        let mut parts = line.split_whitespace();
        if parts.next() != Some("nameserver") {
            continue;
        }
        let Some(raw) = parts.next() else {
            continue;
        };
        let addr = if let Some((ip_part, zone)) = raw.split_once('%') {
            if zone.is_empty() {
                continue;
            }
            let Ok(IpAddr::V6(v6)) = ip_part.parse::<IpAddr>() else {
                continue;
            };
            if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                let scope_id = zone
                    .parse::<u32>()
                    .ok()
                    .filter(|&id| id > 0)
                    .unwrap_or_else(|| resolve_zone(zone));
                if scope_id == 0 {
                    continue;
                }
                SocketAddr::V6(std::net::SocketAddrV6::new(v6, DNS_PORT, 0, scope_id))
            } else {
                SocketAddr::new(IpAddr::V6(v6), DNS_PORT)
            }
        } else {
            let Ok(ip) = raw.parse::<IpAddr>() else {
                continue;
            };
            if let IpAddr::V6(v6) = ip
                && (v6.segments()[0] & 0xffc0) == 0xfe80
            {
                continue;
            }
            SocketAddr::new(ip, DNS_PORT)
        };
        servers.push(addr);
        if servers.len() >= MAX_RESOLVERS {
            break;
        }
    }
    servers
}

async fn lookup_etc_hosts(family: IpFamily, qname: &str) -> Option<Vec<IpAddr>> {
    let target = qname.trim().trim_end_matches('.');
    if target.is_empty() {
        return None;
    }
    let file = tokio::fs::File::open("/etc/hosts").await.ok()?;
    let mut raw = Vec::new();
    file.take(MAX_RESOLV_CONF)
        .read_to_end(&mut raw)
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&raw);
    let hits = parse_etc_hosts(&text, family, target);
    (!hits.is_empty()).then_some(hits)
}

fn parse_etc_hosts(text: &str, family: IpFamily, qname: &str) -> Vec<IpAddr> {
    let want_v6 = family == IpFamily::Ipv6;
    let target = qname.trim().trim_end_matches('.');
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or_default().trim();
        let mut tokens = line.split_whitespace();
        let Some(addr_tok) = tokens.next() else {
            continue;
        };
        let Ok(ip) = addr_tok.parse::<IpAddr>() else {
            continue;
        };
        if ip.is_ipv6() != want_v6 {
            continue;
        }
        let mut matched = false;
        for alias in tokens {
            if alias.trim_end_matches('.').eq_ignore_ascii_case(target) {
                matched = true;
                break;
            }
        }
        if matched && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

async fn query_resolver(
    resolver: SocketAddr,
    query: &[u8],
    tx_id: u16,
    qtype: u16,
) -> Result<DnsRecords, NetError> {
    let bind_addr = if resolver.is_ipv6() {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    socket
        .connect(resolver)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    socket
        .send(query)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    let mut buf = [0_u8; 2048];
    let len = socket
        .recv(&mut buf)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    match decode_answer(&buf[..len], tx_id, qtype)? {
        DecodeOutcome::Answer(answer) => Ok(answer),
        DecodeOutcome::Truncated => query_resolver_tcp(resolver, query, tx_id, qtype).await,
    }
}

async fn query_resolver_tcp(
    resolver: SocketAddr,
    query: &[u8],
    tx_id: u16,
    qtype: u16,
) -> Result<DnsRecords, NetError> {
    let mut stream = TcpStream::connect(resolver)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    let len = u16::try_from(query.len())
        .map_err(|_| NetError::Transport("DNS query too large".to_owned()))?;
    stream
        .write_all(&len.to_be_bytes())
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    stream
        .write_all(query)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    let mut len_buf = [0_u8; 2];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    let reply_len = usize::from(u16::from_be_bytes(len_buf));
    if reply_len == 0 || reply_len > MAX_DNS_TCP {
        return Err(NetError::Transport("invalid TCP DNS length".to_owned()));
    }
    let mut reply = vec![0_u8; reply_len];
    stream
        .read_exact(&mut reply)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    match decode_answer(&reply, tx_id, qtype)? {
        DecodeOutcome::Answer(answer) => Ok(answer),
        DecodeOutcome::Truncated => Err(NetError::Transport("TCP DNS reply truncated".to_owned())),
    }
}

enum DecodeOutcome {
    Truncated,
    Answer(DnsRecords),
}

fn encode_query(tx_id: u16, qname: &str, qtype: u16) -> Result<Vec<u8>, NetError> {
    let trimmed = qname.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 || !trimmed.is_ascii() {
        return Err(NetError::Transport("invalid DNS query name".to_owned()));
    }
    let mut buf = Vec::with_capacity(trimmed.len() + 18);
    buf.extend_from_slice(&tx_id.to_be_bytes());
    buf.extend_from_slice(&0x0100_u16.to_be_bytes());
    buf.extend_from_slice(&1_u16.to_be_bytes());
    buf.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    for label in trimmed.split('.') {
        let Ok(len) = u8::try_from(label.len()) else {
            return Err(NetError::Transport("DNS label too long".to_owned()));
        };
        if len == 0 || len > 63 {
            return Err(NetError::Transport("invalid DNS label length".to_owned()));
        }
        buf.push(len);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0);
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&1_u16.to_be_bytes());
    Ok(buf)
}

fn decode_answer(
    packet: &[u8],
    expected_id: u16,
    expected_qtype: u16,
) -> Result<DecodeOutcome, NetError> {
    if packet.len() < 12 {
        return Err(NetError::Transport(
            "DNS packet shorter than header".to_owned(),
        ));
    }
    let id = u16::from_be_bytes([packet[0], packet[1]]);
    if id != expected_id {
        return Err(NetError::Transport(
            "DNS transaction ID mismatch".to_owned(),
        ));
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if flags & 0x8000 == 0 {
        return Err(NetError::Transport(
            "DNS packet is not a response".to_owned(),
        ));
    }
    if flags & 0x0200 != 0 {
        return Ok(DecodeOutcome::Truncated);
    }
    let rcode = flags & 0x000f;
    if rcode == 3 {
        return Ok(DecodeOutcome::Answer(DnsRecords::default()));
    }
    if rcode != 0 {
        return Err(NetError::Transport(format!("DNS RCODE {rcode}")));
    }
    let qdcount = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
    let ancount = usize::from(u16::from_be_bytes([packet[6], packet[7]]));
    let mut pos = 12;
    for _ in 0..qdcount {
        pos = skip_name(packet, pos)?;
        if pos + 4 > packet.len() {
            return Err(NetError::Transport("truncated DNS question".to_owned()));
        }
        pos += 4;
    }
    let mut addresses = Vec::new();
    let mut has_cname = false;
    for _ in 0..ancount {
        pos = skip_name(packet, pos)?;
        if pos + 10 > packet.len() {
            return Err(NetError::Transport(
                "truncated DNS resource record".to_owned(),
            ));
        }
        let rtype = u16::from_be_bytes([packet[pos], packet[pos + 1]]);
        let rclass = u16::from_be_bytes([packet[pos + 2], packet[pos + 3]]);
        let rdlen = usize::from(u16::from_be_bytes([packet[pos + 8], packet[pos + 9]]));
        pos += 10;
        if pos + rdlen > packet.len() {
            return Err(NetError::Transport("truncated DNS RDATA".to_owned()));
        }
        if rclass == 1 {
            if rtype == 5 {
                has_cname = true;
            } else if expected_qtype == 1 && rtype == 1 && rdlen == 4 {
                addresses.push(IpAddr::V4(Ipv4Addr::new(
                    packet[pos],
                    packet[pos + 1],
                    packet[pos + 2],
                    packet[pos + 3],
                )));
            } else if expected_qtype == 28
                && rtype == 28
                && let Ok(octets) = <[u8; 16]>::try_from(&packet[pos..pos + rdlen])
            {
                addresses.push(IpAddr::V6(Ipv6Addr::from(octets)));
            }
        }
        pos += rdlen;
    }
    Ok(DecodeOutcome::Answer(DnsRecords {
        addresses,
        has_cname,
        from_hosts: false,
    }))
}

fn skip_name(packet: &[u8], mut pos: usize) -> Result<usize, NetError> {
    for _ in 0..128 {
        let Some(&head) = packet.get(pos) else {
            return Err(NetError::Transport("unterminated DNS name".to_owned()));
        };
        if head == 0 {
            return Ok(pos + 1);
        }
        if head & 0xc0 == 0xc0 {
            if pos + 2 > packet.len() {
                return Err(NetError::Transport("truncated DNS pointer".to_owned()));
            }
            return Ok(pos + 2);
        }
        if head & 0xc0 != 0 {
            return Err(NetError::Transport("invalid DNS label header".to_owned()));
        }
        let len = usize::from(head);
        pos += 1 + len;
        if pos > packet.len() {
            return Err(NetError::Transport("truncated DNS label".to_owned()));
        }
    }
    Err(NetError::Transport(
        "DNS name exceeds label limit".to_owned(),
    ))
}

async fn connect_and_read_banner(
    host: &str,
    port: u16,
    ipv6: bool,
) -> Result<SmtpBanner, NetError> {
    let target = resolve_family(host, port, ipv6).await?;
    let socket = if ipv6 {
        let sock = TcpSocket::new_v6().map_err(|err| NetError::Transport(err.to_string()))?;
        sock.bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))
            .map_err(|err| NetError::Transport(err.to_string()))?;
        sock
    } else {
        let sock = TcpSocket::new_v4().map_err(|err| NetError::Transport(err.to_string()))?;
        sock.bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
            .map_err(|err| NetError::Transport(err.to_string()))?;
        sock
    };
    let mut stream = socket
        .connect(target)
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?;
    let mut buf = Vec::with_capacity(128);
    let mut chunk = [0_u8; 128];
    while buf.len() < BANNER_LIMIT && !buf.contains(&b'\n') {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|err| NetError::Transport(err.to_string()))?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let _ = stream.write_all(b"QUIT\r\n").await;
    let _ = stream.shutdown().await;
    parse_smtp_code(&buf)
}

fn parse_smtp_code(bytes: &[u8]) -> Result<SmtpBanner, NetError> {
    let first_line = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
    let trimmed = String::from_utf8_lossy(first_line);
    let prefix = trimmed.trim_start();
    if prefix.len() < 3 || !prefix.as_bytes()[..3].iter().all(u8::is_ascii_digit) {
        return Err(NetError::Transport("invalid SMTP greeting".to_owned()));
    }
    let code: u16 = prefix[..3]
        .parse()
        .map_err(|_| NetError::Transport("invalid SMTP code".to_owned()))?;
    Ok(SmtpBanner { code })
}

async fn resolve_family(host: &str, port: u16, ipv6: bool) -> Result<SocketAddr, NetError> {
    let clean = host.trim_matches(['[', ']']);
    if let Ok(ip) = clean.parse::<IpAddr>() {
        if ip.is_ipv6() != ipv6 {
            return Err(NetError::NoAddress);
        }
        if !ip.is_loopback() && !bench_api::is_routable_endpoint_ip(ip) {
            return Err(NetError::Transport(
                "non-public SMTP target address refused".to_owned(),
            ));
        }
        return Ok(SocketAddr::new(ip, port));
    }
    let family_addrs: Vec<SocketAddr> = tokio::net::lookup_host((clean, port))
        .await
        .map_err(|err| NetError::Transport(err.to_string()))?
        .filter(|addr| addr.is_ipv6() == ipv6)
        .collect();
    if family_addrs.is_empty() {
        return Err(NetError::NoAddress);
    }
    for addr in family_addrs {
        if bench_api::is_routable_endpoint_ip(addr.ip()) {
            return Ok(addr);
        }
    }
    Err(NetError::Transport(
        "SMTP host resolved to non-public address".to_owned(),
    ))
}

fn net_error_summary(err: &NetError) -> String {
    match err {
        NetError::NoAddress => "no address for family".to_owned(),
        NetError::TimedOut => "timed out".to_owned(),
        NetError::NoResolver => "no DNS resolver".to_owned(),
        NetError::Transport(why) => why.clone(),
        NetError::Cancelled => "interrupted".to_owned(),
    }
}

/// Minimum non-loopback `ECONNREFUSED` round-trip (`100 us`) accepted as a genuine remote `RST`
/// rather than an immediate local firewall/TUN synthetic reject.
const MIN_REMOTE_RST_MICROS: u64 = 100;

fn is_allowed_probe_ip(ip: IpAddr, allow_local: bool) -> bool {
    (allow_local && ip.is_loopback()) || bench_api::is_routable_endpoint_ip(ip)
}

async fn resolve_tcp_endpoint(
    family: IpFamily,
    host: &str,
    port: u16,
    allow_local: bool,
    timeout: Duration,
) -> Result<SocketAddr, NetError> {
    let ipv6 = family == IpFamily::Ipv6;
    let clean = host.trim_matches(['[', ']']);
    if let Ok(ip) = clean.parse::<IpAddr>() {
        if ip.is_ipv6() != ipv6 {
            return Err(NetError::NoAddress);
        }
        if !is_allowed_probe_ip(ip, allow_local) {
            return Err(NetError::Transport(
                "non-public TCP probe address refused".to_owned(),
            ));
        }
        return Ok(SocketAddr::new(ip, port));
    }
    let resolved = match tokio::time::timeout(timeout, tokio::net::lookup_host((clean, port))).await
    {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(err)) => return Err(NetError::Transport(err.to_string())),
        Err(_) => return Err(NetError::TimedOut),
    };
    let family_addrs: Vec<SocketAddr> = resolved.filter(|addr| addr.is_ipv6() == ipv6).collect();
    if family_addrs.is_empty() {
        return Err(NetError::NoAddress);
    }
    for addr in family_addrs {
        if is_allowed_probe_ip(addr.ip(), allow_local) {
            return Ok(addr);
        }
    }
    Err(NetError::Transport(
        "TCP probe host resolved to non-public address".to_owned(),
    ))
}

async fn probe_tcp_ping(
    addr: SocketAddr,
    allow_local: bool,
    timeout: Duration,
) -> Result<TcpPingOutcome, NetError> {
    if port_is_zero(addr.port()) || !is_allowed_probe_ip(addr.ip(), allow_local) {
        return Err(NetError::Transport(
            "non-public TCP probe address refused".to_owned(),
        ));
    }
    let socket = if addr.is_ipv6() {
        let sock = TcpSocket::new_v6().map_err(|err| NetError::Transport(err.to_string()))?;
        sock.bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))
            .map_err(|err| NetError::Transport(err.to_string()))?;
        sock
    } else {
        let sock = TcpSocket::new_v4().map_err(|err| NetError::Transport(err.to_string()))?;
        sock.bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
            .map_err(|err| NetError::Transport(err.to_string()))?;
        sock
    };
    let started = Instant::now();
    match tokio::time::timeout(timeout, socket.connect(addr)).await {
        Ok(Ok(stream)) => {
            let micros = u64::try_from(started.elapsed().as_micros())
                .unwrap_or(u64::MAX)
                .max(1);
            let _ = stream.set_nodelay(true);
            drop(stream);
            Ok(TcpPingOutcome::Connected { micros, rst: false })
        }
        Ok(Err(err)) if err.kind() == ErrorKind::ConnectionRefused => {
            let raw_micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            if !addr.ip().is_loopback() && raw_micros < MIN_REMOTE_RST_MICROS {
                Ok(TcpPingOutcome::Unreachable(
                    "local connection refused".to_owned(),
                ))
            } else {
                Ok(TcpPingOutcome::Connected {
                    micros: raw_micros.max(1),
                    rst: true,
                })
            }
        }
        Ok(Err(err)) => Ok(TcpPingOutcome::Unreachable(err.to_string())),
        Err(_) => Ok(TcpPingOutcome::TimedOut),
    }
}

const fn port_is_zero(port: u16) -> bool {
    port == 0
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use bench_api::DnsAnswer;
    use bench_api::IpFamily;
    use bench_api::NetError;
    use bench_api::SmtpBanner;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::net::UdpSocket;

    use super::NetProbers;

    #[test]
    fn resolv_conf_extracts_up_to_three_valid_nameservers() {
        let sample = "\
            # comment\n\
            search example.com\n\
            nameserver 1.1.1.1\n\
            nameserver 2606:4700:4700::1111%eth0 ; inline\n\
            nameserver not-an-ip\n\
            nameserver 8.8.8.8\n\
            nameserver 9.9.9.9\n";
        let parsed = super::parse_resolv_conf(sample);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], "1.1.1.1:53".parse().expect("v4"));
        assert_eq!(parsed[1], "[2606:4700:4700::1111]:53".parse().expect("v6"));
        assert_eq!(parsed[2], "8.8.8.8:53".parse().expect("v4"));
        let scoped = super::parse_resolv_conf_with_zone(
            "nameserver fe80::1\nnameserver fe80::1%eth0\nnameserver 1.1.1.1%eth0\n",
            |zone| if zone == "eth0" { 7 } else { 0 },
        );
        assert_eq!(scoped.len(), 1);
        assert_eq!(
            scoped[0],
            std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                "fe80::1".parse().expect("ll"),
                53,
                0,
                7,
            ))
        );
    }

    #[tokio::test]
    async fn dns_prober_handles_nxdomain_compressed_answers_and_tcp_fallback() {
        let (tcp, udp, addr) = {
            let mut bound = None;
            for _ in 0..16 {
                let candidate_tcp = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
                let candidate_addr = candidate_tcp.local_addr().expect("tcp addr");
                if let Ok(candidate_udp) = UdpSocket::bind(candidate_addr).await {
                    bound = Some((candidate_tcp, candidate_udp, candidate_addr));
                    break;
                }
            }
            bound.expect("bind tcp and udp on same port")
        };

        tokio::spawn(async move {
            let mut buf = [0_u8; 512];
            while let Ok((len, peer)) = udp.recv_from(&mut buf).await {
                if len < 12 {
                    continue;
                }
                let id = [buf[0], buf[1]];
                let qtext = String::from_utf8_lossy(&buf[12..len]);
                let mut reply = Vec::new();
                reply.extend_from_slice(&id);
                if qtext.contains("trunc") {
                    // QR=1, TC=1 -> triggers TCP fallback.
                    reply.extend_from_slice(&0x8200_u16.to_be_bytes());
                    reply.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
                    reply.extend_from_slice(&buf[12..len]);
                } else if qtext.contains("clean") {
                    // QR=1, RCODE=3 (NXDOMAIN).
                    reply.extend_from_slice(&0x8183_u16.to_be_bytes());
                    reply.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
                    reply.extend_from_slice(&buf[12..len]);
                } else {
                    // QR=1, NOERROR, 1 answer using compression pointer 0xc00c -> 127.0.0.2.
                    reply.extend_from_slice(&0x8180_u16.to_be_bytes());
                    reply.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 0]);
                    reply.extend_from_slice(&buf[12..len]);
                    reply.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                    reply.extend_from_slice(&[127, 0, 0, 2]);
                }
                let _ = udp.send_to(&reply, peer).await;
            }
        });

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = tcp.accept().await {
                let mut len_buf = [0_u8; 2];
                if stream.read_exact(&mut len_buf).await.is_err() {
                    continue;
                }
                let qlen = usize::from(u16::from_be_bytes(len_buf));
                if qlen < 12 {
                    continue;
                }
                let mut qbuf = vec![0_u8; qlen];
                if stream.read_exact(&mut qbuf).await.is_err() {
                    continue;
                }
                let mut reply = Vec::new();
                reply.extend_from_slice(&qbuf[0..2]);
                reply.extend_from_slice(&0x8180_u16.to_be_bytes());
                reply.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 0]);
                reply.extend_from_slice(&qbuf[12..]);
                reply.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                reply.extend_from_slice(&[127, 0, 0, 4]);
                let rlen = u16::try_from(reply.len()).expect("len");
                let _ = stream.write_all(&rlen.to_be_bytes()).await;
                let _ = stream.write_all(&reply).await;
            }
        });

        let probers = NetProbers::new();
        let limit = Duration::from_secs(3);
        assert_eq!(
            probers
                .query_a("1.100.51.198.clean.example", Some(addr), limit)
                .await,
            Ok(DnsAnswer::NotFound)
        );
        assert_eq!(
            probers
                .query_a("2.0.0.127.hit.example", Some(addr), limit)
                .await,
            Ok(DnsAnswer::Addresses(vec![Ipv4Addr::new(127, 0, 0, 2)]))
        );
        assert_eq!(
            probers
                .query_a("4.0.0.127.trunc.example", Some(addr), limit)
                .await,
            Ok(DnsAnswer::Addresses(vec![Ipv4Addr::new(127, 0, 0, 4)]))
        );
    }

    #[test]
    fn hosts_parser_and_aaaa_cname_decoder_handle_dual_stack_records() {
        let hosts = "\
            127.0.0.1 localhost\n\
            198.51.100.77 www.netflix.com netflix.com # custom sni proxy\n\
            2001:db8::77 www.netflix.com.\n";
        let v4 = super::parse_etc_hosts(hosts, IpFamily::Ipv4, "WWW.NETFLIX.COM.");
        assert_eq!(
            v4,
            ["198.51.100.77".parse::<std::net::IpAddr>().expect("v4")]
        );
        let v6 = super::parse_etc_hosts(hosts, IpFamily::Ipv6, "www.netflix.com");
        assert_eq!(
            v6,
            ["2001:db8::77".parse::<std::net::IpAddr>().expect("v6")]
        );

        // Construct a packet with 1 question (`a.example` AAAA) and 2 answers: CNAME + AAAA.
        let mut pkt = super::encode_query(0x1234, "a.example", 28).expect("encode");
        pkt[2] = 0x81;
        pkt[3] = 0x80;
        pkt[6] = 0x00;
        pkt[7] = 0x02;
        // Answer 1: CNAME (type 5) with 2-byte compressed target 0xc00c
        pkt.extend_from_slice(&[0xc0, 0x0c, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 0x0c]);
        // Answer 2: AAAA (type 28) -> 2001:db8::1
        pkt.extend_from_slice(&[0xc0, 0x0c, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        let v6_addr: std::net::Ipv6Addr = "2001:db8::1".parse().expect("aaaa");
        pkt.extend_from_slice(&v6_addr.octets());
        let super::DecodeOutcome::Answer(rec) =
            super::decode_answer(&pkt, 0x1234, 28).expect("decode aaaa")
        else {
            panic!("expected non-truncated AAAA answer");
        };
        assert!(rec.has_cname);
        assert!(!rec.from_hosts);
        assert_eq!(rec.addresses, [std::net::IpAddr::V6(v6_addr)]);
    }

    #[tokio::test]
    async fn smtp_prober_reads_greeting_sends_quit_and_checks_family() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind smtp");
        let addr = listener.local_addr().expect("smtp addr");
        let (quit_tx, mut quit_rx) = tokio::sync::mpsc::channel(4);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let tx = quit_tx.clone();
                tokio::spawn(async move {
                    let _ = stream.write_all(b"220 mx.example ESMTP ready\r\n").await;
                    let mut received = String::new();
                    let _ = stream.read_to_string(&mut received).await;
                    let _ = tx.send(received).await;
                });
            }
        });

        let probers = NetProbers::new();
        let limit = Duration::from_secs(3);
        assert_eq!(
            probers
                .probe_smtp(IpFamily::Ipv6, "127.0.0.1", addr.port(), limit)
                .await,
            Err(NetError::NoAddress)
        );
        assert_eq!(
            probers
                .probe_smtp(IpFamily::Ipv4, "127.0.0.1", addr.port(), limit)
                .await,
            Ok(SmtpBanner { code: 220 })
        );
        let quit_cmd = tokio::time::timeout(Duration::from_secs(2), quit_rx.recv())
            .await
            .expect("quit timeout")
            .expect("quit message");
        assert_eq!(quit_cmd, "QUIT\r\n");

        for blocked_ip in ["10.0.0.1", "169.254.169.254"] {
            assert_eq!(
                probers
                    .probe_smtp(IpFamily::Ipv4, blocked_ip, addr.port(), limit)
                    .await,
                Err(NetError::Transport(
                    "non-public SMTP target address refused".to_owned()
                )),
                "non-public SMTP IP {blocked_ip} must be rejected"
            );
        }
        assert_eq!(
            probers
                .probe_smtp(IpFamily::Ipv4, "localhost", addr.port(), limit)
                .await,
            Err(NetError::Transport(
                "SMTP host resolved to non-public address".to_owned()
            ))
        );
    }

    #[tokio::test]
    async fn tcp_ping_measures_syn_ack_and_rst_and_rejects_non_public_targets() {
        use bench_api::NetClient;
        use bench_api::TcpPingOutcome;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind open");
        let open_addr = listener.local_addr().expect("open addr");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });

        let closed_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind closed");
        let closed_addr = closed_listener.local_addr().expect("closed addr");
        drop(closed_listener);

        let probers = NetProbers::new();
        let limit = Duration::from_secs(2);

        // Without allow_local, loopback is refused.
        assert_eq!(
            probers.tcp_ping(open_addr, false, limit).await,
            Err(NetError::Transport(
                "non-public TCP probe address refused".to_owned()
            ))
        );
        assert_eq!(
            probers
                .resolve_endpoint(IpFamily::Ipv4, "127.0.0.1", open_addr.port(), false, limit)
                .await,
            Err(NetError::Transport(
                "non-public TCP probe address refused".to_owned()
            ))
        );

        // With allow_local, loopback succeeds for both SYN-ACK and closed-port RST, while RFC1918
        // and link-local remain blocked.
        let resolved = probers
            .resolve_endpoint(IpFamily::Ipv4, "127.0.0.1", open_addr.port(), true, limit)
            .await
            .expect("loopback allowed in local override mode");
        assert_eq!(resolved, open_addr);
        assert_eq!(
            probers
                .resolve_endpoint(IpFamily::Ipv4, "10.0.0.1", 443, true, limit)
                .await,
            Err(NetError::Transport(
                "non-public TCP probe address refused".to_owned()
            ))
        );

        match probers
            .tcp_ping(open_addr, true, limit)
            .await
            .expect("open tcp_ping")
        {
            TcpPingOutcome::Connected { micros, rst } => {
                assert!(micros >= 1);
                assert!(!rst);
            }
            other => panic!("expected Connected(rst=false), got {other:?}"),
        }

        match probers
            .tcp_ping(closed_addr, true, limit)
            .await
            .expect("closed tcp_ping")
        {
            TcpPingOutcome::Connected { micros, rst } => {
                assert!(micros >= 1);
                assert!(rst);
            }
            other => panic!("expected Connected(rst=true), got {other:?}"),
        }
    }
}
