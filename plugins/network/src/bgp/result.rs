//! Structured data returned by `network.bgp`: announced prefix, origin ASNs, RPKI validity,
//! direct upstreams, deduplicated `AS_PATH` observations, and failure reasons.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::net::IpAddr;

use bench_api::Measurement;
use bench_api::ToolVersion;
use serde::Serialize;

use super::asns;

/// Runtime settings recorded in [`Output`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settings {
    /// Whether `base_url`, `peeringdb_url`, or `upload_url` was overridden (for local smoke runs).
    pub custom_endpoints: bool,
    /// Whether topology SVG upload is enabled for `text` reports.
    pub upload: bool,
    /// Validated upload endpoint override, omitted from serialized JSON reports.
    #[serde(skip)]
    pub upload_url: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            custom_endpoints: false,
            upload: true,
            upload_url: None,
        }
    }
}

/// RPKI Route Origin Authorization (ROA) status for a prefix and origin ASN.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RpkiStatus {
    /// Covered by a matching valid ROA.
    Valid,
    /// Conflicts with a covering ROA's ASN or max-length.
    Invalid,
    /// No covering ROA exists (`unknown` / `not-found` in RPKI validators).
    NotFound,
    /// RPKI lookup was not performed or did not answer.
    Unknown,
}

/// One origin Autonomous System seen announcing the prefix, with its collector peer count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OriginSummary {
    /// Autonomous System number.
    pub asn: u32,
    /// Number of RIS collector peers observing this origin on the prefix.
    pub peers: u32,
}

/// One direct upstream Autonomous System immediately preceding the origin ASN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpstreamShare {
    /// Upstream Autonomous System number.
    pub asn: u32,
    /// Number of RIS collector peers whose route enters the origin through `asn`.
    pub peers: u32,
}

/// One deduplicated `AS_PATH` observed for the prefix, ordered from collector peer (`0`) to origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BgpPath {
    /// Clean ASN sequence with consecutive AS-PATH prepends collapsed.
    pub asns: Vec<u32>,
    /// Representative raw ASN sequence preserving AS-PATH prepends.
    pub asns_raw: Vec<u32>,
    /// Number of RIS collector peers observing this clean path.
    pub peers: u32,
    /// Whether this path has the highest peer support (tie-broken by shorter length).
    pub is_best: bool,
}

/// BGP routing state collected for one public IP address family (IPv4 or IPv6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FamilyBgp {
    /// Queried public address of the host.
    pub address: IpAddr,
    /// Whether at least one collector route covers `address`.
    pub announced: bool,
    /// Encompassing announced CIDR prefix, such as `"203.0.113.0/24"`, when announced.
    pub prefix: Option<String>,
    /// Network base address of `prefix`, used by the reporter to mask host prefixes cleanly.
    #[serde(skip)]
    pub prefix_base: Option<IpAddr>,
    /// Prefix length in bits (`0..=32` for IPv4, `0..=128` for IPv6), when announced.
    pub prefix_len: Option<u8>,
    /// Primary origin ASN (highest collector peer count), when announced.
    pub origin_asn: Option<u32>,
    /// Every origin ASN seen announcing `prefix` (more than one indicates MOAS).
    pub origins: Vec<OriginSummary>,
    /// RPKI validation outcome for `(origin_asn, prefix)`.
    pub rpki: RpkiStatus,
    /// Total RIS collector peer observations on `prefix`.
    pub total_peers: u32,
    /// Total distinct clean `AS_PATH`s observed before capping `paths`.
    pub distinct_paths: usize,
    /// Direct upstream ASNs immediately before the origin, ordered by `peers` descending.
    pub upstreams: Vec<UpstreamShare>,
    /// Distinct `AS_PATH`s ordered by `peers` descending then length ascending (up to 128).
    pub paths: Vec<BgpPath>,
    /// Concise display names keyed by ASN for nodes appearing in `origins`, `upstreams` or `paths`.
    pub asn_names: BTreeMap<u32, String>,
    /// Hosted topology diagram URL (`https://imageupload.app/i/<key>`) populated in `text` mode.
    #[serde(skip)]
    pub diagram_url: Option<String>,
}

/// Global Tier-1 backbone reachability observed across `upstreams` and `paths` of a [`FamilyBgp`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Tier1Reachability {
    /// Global Tier-1 ASNs directly adjacent to the origin (`1` hop upstream), ordered by peer
    /// share descending.
    pub direct: Vec<u32>,
    /// Global Tier-1 ASNs reached via intermediate transit (`>= 2` hops upstream), ordered by
    /// aggregated RIS peer weight descending.
    pub transit: Vec<u32>,
}

impl FamilyBgp {
    /// Computes direct vs. transit Tier-1 backbone reachability from `upstreams` and `paths`.
    #[must_use]
    pub fn tier1_reachability(&self) -> Tier1Reachability {
        if !self.announced {
            return Tier1Reachability::default();
        }
        let origin = self.origin_asn;
        let mut direct = Vec::new();
        let mut direct_set = BTreeSet::new();
        for up in &self.upstreams {
            if Some(up.asn) != origin && asns::is_tier1(up.asn) && direct_set.insert(up.asn) {
                direct.push(up.asn);
            }
        }
        let mut transit_weights: BTreeMap<u32, u32> = BTreeMap::new();
        for path in &self.paths {
            let non_origin_end = match origin {
                Some(orig) => path
                    .asns
                    .iter()
                    .rposition(|&asn| asn != orig)
                    .map_or(0, |idx| idx + 1),
                None => path.asns.len(),
            };
            let weight = path.peers.max(1);
            let mut seen_in_path = BTreeSet::new();
            for &asn in &path.asns[..non_origin_end] {
                if asns::is_tier1(asn) && !direct_set.contains(&asn) && seen_in_path.insert(asn) {
                    let entry = transit_weights.entry(asn).or_insert(0);
                    *entry = entry.saturating_add(weight);
                }
            }
        }
        let mut transit_ranked: Vec<(u32, u32)> = transit_weights.into_iter().collect();
        transit_ranked
            .sort_by(|(asn_a, w_a), (asn_b, w_b)| w_b.cmp(w_a).then_with(|| asn_a.cmp(asn_b)));
        let transit = transit_ranked.into_iter().map(|(asn, _)| asn).collect();
        Tier1Reachability { direct, transit }
    }
}

/// Global BGP neighbor counts from RIPEstat `asn-neighbours` for an origin Autonomous System.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct NeighbourCounts {
    /// Left-side neighbors (transit providers / upstreams).
    pub upstreams: u32,
    /// Uncertain-direction neighbors (bilateral / route-server peers).
    pub peers: u32,
    /// Right-side neighbors (downstream customer ASNs).
    pub downstreams: u32,
    /// Total distinct active BGP neighbors (`unique`).
    pub total: u32,
}

/// One Internet Exchange Point (IXP) membership reported by PeeringDB (`netixlan_set`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IxpPresence {
    /// Public IXP name, such as `"HKIX"`, `"AMS-IX"`, or `"Equinix Tokyo"`.
    pub name: String,
    /// Aggregated operational port speed at this IXP in Mbit/s (`0` when unreported).
    pub speed_mbps: u64,
    /// Whether at least one operational attachment at this IXP has an IPv4 peering address.
    pub ipv4: bool,
    /// Whether at least one operational attachment at this IXP has an IPv6 peering address.
    pub ipv6: bool,
}

/// Outcome of querying PeeringDB for an Autonomous System's public profile and IXP memberships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PeeringDbProfile {
    /// ASN has a public PeeringDB network record.
    Registered {
        /// PeeringDB `info_type` classification (`"NSP"`, `"Content"`, `"Cable/DSL/ISP"`, etc.).
        #[serde(skip_serializing_if = "Option::is_none")]
        network_type: Option<String>,
        /// Reported colocation facility count (`fac_count`), when present.
        #[serde(skip_serializing_if = "Option::is_none")]
        facilities: Option<u32>,
        /// Deduplicated IXP memberships ordered by `speed_mbps` descending then `name`.
        ixps: Vec<IxpPresence>,
    },
    /// ASN has no PeeringDB record (`HTTP 404` or empty `data` array).
    NotRegistered,
    /// PeeringDB rate-limited the unauthenticated lookup (`HTTP 429`).
    RateLimited,
    /// PeeringDB lookup failed or timed out without failing `network.bgp`.
    Unavailable,
}

/// Global interconnection metrics and public IXP roster for one origin Autonomous System.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AsnProfile {
    /// Global BGP neighbor counts from RIPEstat `asn-neighbours`, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbours: Option<NeighbourCounts>,
    /// PeeringDB network metadata and IXP exchange memberships.
    pub peeringdb: PeeringDbProfile,
}

/// Structured reason why a RIPEstat `bgp-state` lookup failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum QueryError {
    /// API host has no DNS address for this IP family.
    NoAddress,
    /// HTTP probe timed out.
    TimedOut,
    /// Redirect hop cap exceeded.
    TooManyRedirects,
    /// Redirect target was malformed or unsafe.
    InvalidRedirect(String),
    /// Non-HTTPS endpoint rejected.
    NotHttps(String),
    /// Underlying HTTP/TLS/TCP transport error.
    Transport(String),
    /// Non-200 HTTP status returned by `bgp-state`.
    HttpStatus(u16),
    /// Malformed JSON payload returned by `bgp-state`.
    InvalidJson(String),
    /// Non-`ok` envelope `status` field returned by `bgp-state`.
    ApiStatus(String),
    /// Envelope lacked a `data` object.
    MissingData,
    /// No family returned BGP data.
    NoData,
}

/// Complete output of `network.bgp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Output {
    /// Effective settings of the run.
    pub settings: Settings,
    /// Whether IPv4 reached the Internet during host profiling.
    pub ipv4_reachable: bool,
    /// Whether IPv6 reached the Internet during host profiling.
    pub ipv6_reachable: bool,
    /// BGP state for the host's public IPv4 address, when available.
    pub ipv4: Option<Box<FamilyBgp>>,
    /// BGP state for the host's public IPv6 address, when available.
    pub ipv6: Option<Box<FamilyBgp>>,
    /// Per-origin-ASN interconnection counts and PeeringDB IXP rosters, keyed by ASN.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub asn_profiles: BTreeMap<u32, AsnProfile>,
    /// Per-family notes `(ipv6, error)` when one family's lookup failed while the other succeeded.
    pub notes: Vec<(bool, QueryError)>,
    /// Per-family notes `(ipv6, reason)` when topology image upload failed in `text` mode.
    #[serde(skip)]
    pub upload_notes: Vec<(bool, String)>,
}

impl Measurement for Output {
    fn tools(&self) -> Vec<ToolVersion> {
        Vec::new()
    }
}

/// Why `network.bgp` skipped or failed without producing a result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Failure {
    /// The configured `base_url` override is neither `https://` nor loopback `http://`.
    InvalidEndpoint(String),
    /// Neither IPv4 nor IPv6 is reachable on the host.
    NoFamily,
    /// Network is reachable, but no public IPv4 or IPv6 address was discovered.
    NoPublicAddress,
    /// Every attempted `bgp-state` query failed or returned malformed JSON.
    QueryFailed(QueryError),
    /// Cancelled by timeout or `Ctrl-C`.
    Cancelled,
}
