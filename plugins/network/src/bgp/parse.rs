//! Pure parsers for RIPEstat `bgp-state`, `rpki-validation`, and `as-overview` JSON payloads.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;

use serde::Deserialize;
use serde_json::Value;

use super::asns;
use super::result::BgpPath;
use super::result::IxpPresence;
use super::result::NeighbourCounts;
use super::result::OriginSummary;
use super::result::PeeringDbProfile;
use super::result::QueryError;
use super::result::RpkiStatus;
use super::result::UpstreamShare;

/// Maximum number of distinct `AS_PATH` entries retained per prefix.
pub const MAX_PATHS: usize = 128;

/// Maximum number of deduplicated IXP memberships retained per ASN from PeeringDB.
pub const MAX_IXPS: usize = 256;

/// Parsed BGP routing state for one prefix before RPKI and ASN-name enrichment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBgpState {
    /// Whether any RIS route covered the queried IP.
    pub announced: bool,
    /// Selected most-specific CIDR string, such as `"1.1.1.0/24"`.
    pub prefix: Option<String>,
    /// Parsed network base address of `prefix`.
    pub prefix_base: Option<IpAddr>,
    /// Prefix length in bits.
    pub prefix_len: Option<u8>,
    /// Primary origin ASN.
    pub origin_asn: Option<u32>,
    /// All origin ASNs ordered by peer count descending.
    pub origins: Vec<OriginSummary>,
    /// Total RIS peer observations on the selected prefix.
    pub total_peers: u32,
    /// Total distinct clean paths before truncation to [`MAX_PATHS`].
    pub distinct_paths: usize,
    /// Direct upstream ASNs immediately before the origin, ordered by peer count descending.
    pub upstreams: Vec<UpstreamShare>,
    /// Top distinct paths (up to [`MAX_PATHS`]).
    pub paths: Vec<BgpPath>,
}

#[derive(Deserialize)]
struct BgpStateEnvelope {
    status: Option<String>,
    data: Option<BgpStateData>,
}

#[derive(Deserialize)]
struct BgpStateData {
    resource: Option<String>,
    #[serde(default)]
    bgp_state: Vec<RawRoute>,
}

#[derive(Deserialize)]
struct RawRoute {
    target_prefix: Option<String>,
    #[serde(default)]
    path: Vec<Value>,
}

#[derive(Deserialize)]
struct RpkiEnvelope {
    data: Option<RpkiData>,
}

#[derive(Deserialize)]
struct RpkiData {
    status: Option<String>,
}

#[derive(Deserialize)]
struct AsOverviewEnvelope {
    data: Option<AsOverviewData>,
}

#[derive(Deserialize)]
struct AsOverviewData {
    holder: Option<String>,
}

#[derive(Default)]
struct PathBucket {
    peers: u32,
    raw_variants: BTreeMap<Vec<u32>, u32>,
}

/// Parses a CIDR string such as `"203.0.113.0/24"` or `"2001:db8::/48"`, masking host bits so the
/// returned [`IpAddr`] is the canonical network base address.
#[must_use]
pub fn parse_cidr(text: &str) -> Option<(IpAddr, u8)> {
    let (addr_str, len_str) = text.trim().split_once('/')?;
    let addr: IpAddr = addr_str.trim().parse().ok()?;
    let len: u8 = len_str.trim().parse().ok()?;
    match addr {
        IpAddr::V4(v4) if len <= 32 => {
            let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
            let base = Ipv4Addr::from(u32::from(v4) & mask);
            Some((IpAddr::V4(base), len))
        }
        IpAddr::V6(v6) if len <= 128 => {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - len)
            };
            let base = Ipv6Addr::from(u128::from(v6) & mask);
            Some((IpAddr::V6(base), len))
        }
        _ => None,
    }
}

/// Collapses consecutive duplicate ASNs (AS-PATH prepending) while preserving hop order.
#[must_use]
pub fn clean_path(raw: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(raw.len());
    for &asn in raw {
        if out.last().copied() != Some(asn) {
            out.push(asn);
        }
    }
    out
}

/// Parses a RIPEstat `bgp-state` JSON payload into deduplicated paths, upstreams, and origins.
pub fn parse_bgp_state(body: &[u8]) -> Result<ParsedBgpState, QueryError> {
    let env: BgpStateEnvelope =
        serde_json::from_slice(body).map_err(|err| QueryError::InvalidJson(err.to_string()))?;
    if let Some(status) = env.status.as_deref()
        && status != "ok"
    {
        return Err(QueryError::ApiStatus(status.to_owned()));
    }
    let Some(data) = env.data else {
        return Err(QueryError::MissingData);
    };

    // Group routes by canonical (base_ip, prefix_len) so equivalent spellings merge cleanly and,
    // when both a covering supernet and a more specific subnet appear, we evaluate the most
    // specific prefix (longest mask, then most routes).
    let mut by_prefix: BTreeMap<(IpAddr, u8), Vec<Vec<u32>>> = BTreeMap::new();
    let mut untagged_routes: Vec<Vec<u32>> = Vec::new();

    for route in data.bgp_state {
        let raw_asns = extract_asns(&route.path);
        if raw_asns.is_empty() {
            continue;
        }
        match route.target_prefix.as_deref() {
            Some(px) => {
                let Some(cidr) = parse_cidr(px) else {
                    continue;
                };
                by_prefix.entry(cidr).or_default().push(raw_asns);
            }
            None => untagged_routes.push(raw_asns),
        }
    }

    if by_prefix.is_empty()
        && !untagged_routes.is_empty()
        && let Some(fallback_cidr) = data.resource.as_deref().and_then(parse_cidr)
    {
        by_prefix.insert(fallback_cidr, untagged_routes);
    }

    let Some(((base_ip, len), raw_routes)) =
        by_prefix
            .into_iter()
            .max_by(|((ip_a, len_a), routes_a), ((ip_b, len_b), routes_b)| {
                len_a
                    .cmp(len_b)
                    .then_with(|| routes_a.len().cmp(&routes_b.len()))
                    .then_with(|| ip_b.cmp(ip_a))
            })
    else {
        return Ok(ParsedBgpState {
            announced: false,
            prefix: None,
            prefix_base: None,
            prefix_len: None,
            origin_asn: None,
            origins: Vec::new(),
            total_peers: 0,
            distinct_paths: 0,
            upstreams: Vec::new(),
            paths: Vec::new(),
        });
    };

    let chosen_prefix = format!("{base_ip}/{len}");
    let prefix_base = Some(base_ip);
    let prefix_len = Some(len);
    let total_peers = u32::try_from(raw_routes.len()).unwrap_or(u32::MAX);

    // Aggregate by clean_path: count total peers and keep the most frequent raw variant (so
    // prepending is preserved accurately when a majority of peers see a prepended path).
    let mut path_groups: BTreeMap<Vec<u32>, PathBucket> = BTreeMap::new();
    let mut origin_counts: BTreeMap<u32, u32> = BTreeMap::new();
    let mut upstream_counts: BTreeMap<u32, u32> = BTreeMap::new();

    for raw in raw_routes {
        let clean = clean_path(&raw);
        let Some(&origin) = clean.last() else {
            continue;
        };
        *origin_counts.entry(origin).or_insert(0) += 1;
        if clean.len() >= 2 {
            let upstream = clean[clean.len() - 2];
            if upstream != origin {
                *upstream_counts.entry(upstream).or_insert(0) += 1;
            }
        }
        let bucket = path_groups.entry(clean).or_default();
        bucket.peers += 1;
        *bucket.raw_variants.entry(raw).or_insert(0) += 1;
    }

    let distinct_paths = path_groups.len();
    let mut paths: Vec<BgpPath> = path_groups
        .into_iter()
        .map(|(asns, bucket)| {
            let peers = bucket.peers;
            let asns_raw = bucket
                .raw_variants
                .into_iter()
                .max_by(|(raw_a, cnt_a), (raw_b, cnt_b)| {
                    cnt_a
                        .cmp(cnt_b)
                        .then_with(|| raw_b.len().cmp(&raw_a.len()))
                        .then_with(|| raw_b.cmp(raw_a))
                })
                .map_or_else(|| asns.clone(), |(raw, _)| raw);
            BgpPath {
                asns,
                asns_raw,
                peers,
                is_best: false,
            }
        })
        .collect();

    paths.sort_by(|a, b| {
        b.peers
            .cmp(&a.peers)
            .then_with(|| a.asns.len().cmp(&b.asns.len()))
            .then_with(|| a.asns.cmp(&b.asns))
    });
    if let Some(first) = paths.first_mut() {
        first.is_best = true;
    }
    if paths.len() > MAX_PATHS {
        paths = retain_diverse_paths(paths, MAX_PATHS);
    }

    let mut origins: Vec<OriginSummary> = origin_counts
        .into_iter()
        .map(|(asn, peers)| OriginSummary { asn, peers })
        .collect();
    origins.sort_by(|a, b| b.peers.cmp(&a.peers).then_with(|| a.asn.cmp(&b.asn)));
    let origin_asn = origins.first().map(|o| o.asn);

    let mut upstreams: Vec<UpstreamShare> = upstream_counts
        .into_iter()
        .map(|(asn, peers)| UpstreamShare { asn, peers })
        .collect();
    upstreams.sort_by(|a, b| b.peers.cmp(&a.peers).then_with(|| a.asn.cmp(&b.asn)));

    Ok(ParsedBgpState {
        announced: true,
        prefix: Some(chosen_prefix),
        prefix_base,
        prefix_len,
        origin_asn,
        origins,
        total_peers,
        distinct_paths,
        upstreams,
        paths,
    })
}

/// Keeps up to `limit` paths while ensuring every distinct Tier-1-truncated upstream topology
/// retains its highest-peer representative even when a single upstream (such as AS6939) has over
/// `limit` distinct collector-side peers.
fn retain_diverse_paths(paths: Vec<BgpPath>, limit: usize) -> Vec<BgpPath> {
    let mut seen_subtrees = BTreeSet::new();
    let mut primary = Vec::with_capacity(limit);
    let mut overflow = Vec::new();
    for path in paths {
        let key = asns::trunc_to_tier1(&path.asns);
        if primary.len() < limit && seen_subtrees.insert(key) {
            primary.push(path);
        } else {
            overflow.push(path);
        }
    }
    for path in overflow {
        if primary.len() >= limit {
            break;
        }
        primary.push(path);
    }
    primary.sort_by(|a, b| {
        b.peers
            .cmp(&a.peers)
            .then_with(|| a.asns.len().cmp(&b.asns.len()))
            .then_with(|| a.asns.cmp(&b.asns))
    });
    primary
}

/// Extracts non-zero 32-bit ASN numbers from a RIPEstat JSON `path` array, flattening any legacy
/// `AS_SET` array element to its first valid ASN.
fn extract_asns(values: &[Value]) -> Vec<u32> {
    let parse_asn = |val: &Value| {
        val.as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&asn| asn > 0)
    };
    let mut out = Vec::with_capacity(values.len());
    for item in values {
        let maybe_asn = match item {
            Value::Number(_) => parse_asn(item),
            Value::Array(set) => set.iter().find_map(parse_asn),
            _ => None,
        };
        if let Some(asn) = maybe_asn {
            out.push(asn);
        }
    }
    out
}

/// Parses a RIPEstat `rpki-validation` JSON payload into [`RpkiStatus`].
#[must_use]
pub fn parse_rpki(body: &[u8]) -> Option<RpkiStatus> {
    let env: RpkiEnvelope = serde_json::from_slice(body).ok()?;
    let raw = env.data?.status?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "valid" => Some(RpkiStatus::Valid),
        "invalid" | "invalid_asn" | "invalid_length" => Some(RpkiStatus::Invalid),
        "unknown" | "not-found" | "not_found" => Some(RpkiStatus::NotFound),
        _ => None,
    }
}

/// Parses a RIPEstat `as-overview` JSON payload into a cleaned short holder name.
#[must_use]
pub fn parse_as_overview(body: &[u8]) -> Option<String> {
    let env: AsOverviewEnvelope = serde_json::from_slice(body).ok()?;
    let holder = env.data?.holder?;
    let cleaned = asns::clean_holder(&holder);
    (!cleaned.is_empty()).then_some(cleaned)
}

#[derive(Deserialize)]
struct AsnNeighboursEnvelope {
    status: Option<String>,
    data: Option<AsnNeighboursData>,
}

#[derive(Deserialize)]
struct AsnNeighboursData {
    neighbour_counts: Option<RawNeighbourCounts>,
    #[serde(default)]
    neighbours: Vec<RawNeighbour>,
}

#[derive(Deserialize)]
struct RawNeighbourCounts {
    left: Option<u32>,
    right: Option<u32>,
    unique: Option<u32>,
    uncertain: Option<u32>,
}

#[derive(Deserialize)]
struct RawNeighbour {
    asn: Option<u32>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

/// Parses a RIPEstat `asn-neighbours` JSON payload into [`NeighbourCounts`].
#[must_use]
pub fn parse_asn_neighbours(body: &[u8]) -> Option<NeighbourCounts> {
    let env: AsnNeighboursEnvelope = serde_json::from_slice(body).ok()?;
    if env.status.as_deref().is_some_and(|s| s != "ok") {
        return None;
    }
    let data = env.data?;
    if let Some(counts) = data.neighbour_counts {
        let upstreams = counts.left.unwrap_or(0);
        let downstreams = counts.right.unwrap_or(0);
        let peers = counts.uncertain.unwrap_or(0);
        let sum = upstreams.saturating_add(downstreams).saturating_add(peers);
        let total = counts.unique.unwrap_or(sum);
        return Some(NeighbourCounts {
            upstreams,
            peers,
            downstreams,
            total,
        });
    }
    if data.neighbours.is_empty() {
        return None;
    }
    let mut upstreams = 0_u32;
    let mut downstreams = 0_u32;
    let mut peers = 0_u32;
    let mut unique = BTreeSet::new();
    for item in data.neighbours {
        let Some(asn) = item.asn.filter(|&n| n > 0) else {
            continue;
        };
        unique.insert(asn);
        match item.kind.as_deref() {
            Some("left") => upstreams = upstreams.saturating_add(1),
            Some("right") => downstreams = downstreams.saturating_add(1),
            _ => peers = peers.saturating_add(1),
        }
    }
    let total = u32::try_from(unique.len()).unwrap_or(u32::MAX);
    Some(NeighbourCounts {
        upstreams,
        peers,
        downstreams,
        total,
    })
}

#[derive(Deserialize)]
struct PeeringDbEnvelope {
    #[serde(default)]
    data: Vec<PeeringDbNet>,
}

#[derive(Deserialize)]
struct PeeringDbNet {
    info_type: Option<String>,
    fac_count: Option<u32>,
    #[serde(default)]
    netixlan_set: Vec<PeeringDbNetIxlan>,
}

#[derive(Deserialize)]
struct PeeringDbNetIxlan {
    ix_id: Option<u64>,
    name: Option<String>,
    speed: Option<u64>,
    ipaddr4: Option<String>,
    ipaddr6: Option<String>,
    operational: Option<bool>,
}

/// Parses a PeeringDB `/api/net?asn=<n>&depth=2` response (`status` + `body`) into a
/// [`PeeringDbProfile`], deduplicating multiple ports on the same IXP and summing operational port
/// capacity.
#[must_use]
pub fn parse_peeringdb(status: u16, body: &[u8]) -> PeeringDbProfile {
    match status {
        404 => return PeeringDbProfile::NotRegistered,
        429 => return PeeringDbProfile::RateLimited,
        200 => {}
        _ => return PeeringDbProfile::Unavailable,
    }
    let Ok(env) = serde_json::from_slice::<PeeringDbEnvelope>(body) else {
        return PeeringDbProfile::Unavailable;
    };
    let Some(net) = env.data.into_iter().next() else {
        return PeeringDbProfile::NotRegistered;
    };
    let network_type = net
        .info_type
        .as_deref()
        .map(sanitize_label)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("Not Disclosed"));
    let facilities = net.fac_count;

    // Group attachments by `ix_id` when positive, or by normalized IXP name otherwise.
    let mut by_ix: BTreeMap<(u64, String), IxpPresence> = BTreeMap::new();
    for lan in net.netixlan_set {
        if lan.operational == Some(false) {
            continue;
        }
        let Some(raw_name) = lan.name.as_deref() else {
            continue;
        };
        let clean_name = normalize_ixp_name(raw_name);
        if clean_name.is_empty() {
            continue;
        }
        let key = match lan.ix_id.filter(|&id| id > 0) {
            Some(id) => (id, String::new()),
            None => (0, clean_name.to_ascii_lowercase()),
        };
        let has_v4 = lan.ipaddr4.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_v6 = lan.ipaddr6.as_deref().is_some_and(|s| !s.trim().is_empty());
        let speed = lan.speed.unwrap_or(0);
        let entry = by_ix.entry(key).or_insert_with(|| IxpPresence {
            name: clean_name,
            speed_mbps: 0,
            ipv4: false,
            ipv6: false,
        });
        entry.speed_mbps = entry.speed_mbps.saturating_add(speed);
        entry.ipv4 |= has_v4;
        entry.ipv6 |= has_v6;
    }

    let mut ixps: Vec<IxpPresence> = by_ix.into_values().collect();
    ixps.sort_by(|a, b| {
        b.speed_mbps
            .cmp(&a.speed_mbps)
            .then_with(|| a.name.cmp(&b.name))
    });
    ixps.truncate(MAX_IXPS);

    PeeringDbProfile::Registered {
        network_type,
        facilities,
        ixps,
    }
}

fn normalize_ixp_name(raw: &str) -> String {
    let clean = sanitize_label(raw);
    if let Some((ix_part, lan_part)) = clean.split_once(':') {
        let ix = ix_part.trim();
        let lan = lan_part.trim();
        if !ix.is_empty()
            && (lan.is_empty()
                || lan.eq_ignore_ascii_case("main")
                || lan.eq_ignore_ascii_case("peering")
                || lan.eq_ignore_ascii_case("peering lan")
                || lan
                    .to_ascii_lowercase()
                    .starts_with(&ix.to_ascii_lowercase()))
        {
            return ix.to_owned();
        }
    }
    clean
}

fn sanitize_label(raw: &str) -> String {
    let mut words = Vec::new();
    let mut buf = String::new();
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        }
        if ch.is_whitespace() {
            if !buf.is_empty() {
                words.push(std::mem::take(&mut buf));
            }
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        words.push(buf);
    }
    let joined = words.join(" ");
    joined.chars().take(80).collect()
}
