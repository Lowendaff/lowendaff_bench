//! Pure data types for streaming media unlock results and failure reasons.

use std::fmt;

use bench_api::Measurement;
use bench_api::ToolVersion;
use serde::Deserialize;
use serde::Serialize;

/// Geographic or functional group of a probed service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    /// Multinational streaming platforms.
    Global,
    /// Asian streaming platforms (HK, MO, TW, JP, KR, SEA, IN).
    Asia,
    /// European streaming platforms.
    Europe,
    /// North and Latin American streaming platforms.
    Americas,
    /// Australian and New Zealand streaming platforms.
    Oceania,
    /// Conversational and generative AI platforms.
    Ai,
    /// Search and community web services sensitive to IP reputation.
    Web,
}

impl Group {
    /// Every group in display and probe order.
    pub const ALL: [Self; 7] = [
        Self::Global,
        Self::Asia,
        Self::Europe,
        Self::Americas,
        Self::Oceania,
        Self::Ai,
        Self::Web,
    ];

    /// Identifier used in configuration and progress steps.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Asia => "asia",
            Self::Europe => "europe",
            Self::Americas => "americas",
            Self::Oceania => "oceania",
            Self::Ai => "ai",
            Self::Web => "web",
        }
    }
}

impl fmt::Display for Group {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Group selection in `[plugins."ip.media"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    /// Multinational platforms.
    Global,
    /// Asian platforms.
    Asia,
    /// European platforms.
    Europe,
    /// American platforms.
    Americas,
    /// Oceanian platforms.
    Oceania,
    /// Conversational and generative AI platforms.
    Ai,
    /// Search and community web platforms.
    Web,
    /// Every group.
    All,
}

impl Choice {
    /// Identifier of this choice in configuration files.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Asia => "asia",
            Self::Europe => "europe",
            Self::Americas => "americas",
            Self::Oceania => "oceania",
            Self::Ai => "ai",
            Self::Web => "web",
            Self::All => "all",
        }
    }

    /// Whether `group` is included by this choice.
    #[must_use]
    pub const fn matches(self, group: Group) -> bool {
        matches!(
            (self, group),
            (Self::All, _)
                | (Self::Global, Group::Global)
                | (Self::Asia, Group::Asia)
                | (Self::Europe, Group::Europe)
                | (Self::Americas, Group::Americas)
                | (Self::Oceania, Group::Oceania)
                | (Self::Ai, Group::Ai)
                | (Self::Web, Group::Web)
        )
    }
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// How a streaming service's regional unlock was achieved on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnlockMode {
    /// Resolved directly to the platform's canonical CDN without DNS hijacking.
    Native,
    /// Unlocked through a local `/etc/hosts` entry, wildcard DNS hijack, CNAME-stripping override,
    /// or shared SNI-proxy address.
    Dns,
}

/// Additional detail when a service refuses access or restricts an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Restriction {
    /// Redirected to Mainland China (`CN`), where the service does not operate.
    ChinaMainland,
    /// Announced as coming soon in the detected region.
    ComingSoon,
    /// Refused explicitly due to proxy, VPN or unblocker detection.
    ProxyDetected,
    /// Challenged by an anti-abuse CAPTCHA page (such as Google Search `/sorry/`).
    Captcha,
    /// Read-only browsing works, while anonymous editing is IP-range blocked (Wikipedia).
    EditBlocked,
}

/// Outcome of probing one service over one IP family.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Verdict {
    /// Full catalog or service unlocked, optionally naming the detected region or storefront.
    Yes {
        /// Two-letter ISO 3166 region code (or `HK/MO`), when reported by the service.
        region: Option<String>,
    },
    /// Only self-produced originals are available (such as on Netflix).
    OriginalsOnly {
        /// Two-letter ISO 3166 region code, when reported by the service.
        region: Option<String>,
    },
    /// Accessible via web browser entry only (mobile app API restricted or challenged).
    WebOnly {
        /// Two-letter ISO 3166 region code, when reported by the service.
        region: Option<String>,
    },
    /// Accessible via mobile app API only (web browser entry restricted or challenged).
    AppOnly {
        /// Two-letter ISO 3166 region code, when reported by the service.
        region: Option<String>,
    },
    /// Unlocked with datacenter-routed session handling (such as TikTok IDC shell fallback).
    Idc {
        /// Two-letter ISO 3166 region code, when reported by the service.
        region: Option<String>,
    },
    /// Geographic restriction, anti-abuse block, or unsupported country.
    No {
        /// Specific restriction detail, if reported.
        restriction: Option<Restriction>,
    },
    /// Blocked by an anti-bot challenge or WAF (such as Cloudflare Turnstile).
    BlockedWaf,
    /// Rate limited by the target (`HTTP 429`).
    RateLimited,
    /// The service's domain has no DNS record of this IP family.
    NoAddress,
    /// The probe timed out.
    TimedOut,
    /// Network failure or unrecognized answer, kept for a note under the table.
    Unexpected(String),
}

impl Verdict {
    /// Unlocked without a specific region code.
    #[must_use]
    pub const fn yes() -> Self {
        Self::Yes { region: None }
    }

    /// Unlocked in `region` (uppercased).
    #[must_use]
    pub fn yes_in(region: impl Into<String>) -> Self {
        Self::Yes {
            region: Some(region.into().to_ascii_uppercase()),
        }
    }

    /// Unlocked in `region` (uppercased) with datacenter session tagging.
    #[must_use]
    pub fn idc_in(region: impl Into<String>) -> Self {
        Self::Idc {
            region: Some(region.into().to_ascii_uppercase()),
        }
    }

    /// Blocked in the current region without further qualifier.
    #[must_use]
    pub const fn no() -> Self {
        Self::No { restriction: None }
    }

    /// Whether this verdict represents an unlocked outcome.
    #[must_use]
    pub const fn is_unlocked(&self) -> bool {
        matches!(
            self,
            Self::Yes { .. }
                | Self::OriginalsOnly { .. }
                | Self::WebOnly { .. }
                | Self::AppOnly { .. }
                | Self::Idc { .. }
        )
    }
}

/// Result of one streaming service across IPv4 and IPv6.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceResult {
    /// Stable identifier, such as `netflix` or `bahamut`.
    pub id: &'static str,
    /// Display name of the streaming platform, such as `Netflix` or `BBC iPlayer`.
    pub name: &'static str,
    /// Geographic group the platform belongs to.
    pub group: Group,
    /// IPv4 verdict, or `None` when IPv4 was not reachable or not yet probed.
    pub ipv4: Option<Verdict>,
    /// IPv6 verdict, or `None` when IPv6 was not reachable or not yet probed.
    pub ipv6: Option<Verdict>,
    /// Native vs DNS unlock classification when `ipv4` is unlocked and DNS verification ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv4_unlock: Option<UnlockMode>,
    /// Native vs DNS unlock classification when `ipv6` is unlocked and DNS verification ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv6_unlock: Option<UnlockMode>,
}

/// Configuration snapshot recorded in [`Output`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Settings {
    /// Groups requested in configuration; empty means all groups.
    pub groups: Vec<Choice>,
    /// Specific service ids requested; empty means group selection applies.
    pub services: Vec<String>,
    /// Whether `base_url` overrode the built-in endpoints.
    pub custom_base: bool,
}

/// Complete or partial measurement of `ip.media`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Output {
    /// Effective settings of the run.
    pub settings: Settings,
    /// Unknown service ids named in `services`.
    pub unknown: Vec<String>,
    /// Whether the host had IPv4 reachability.
    pub ipv4_reachable: bool,
    /// Whether the host had IPv6 reachability.
    pub ipv6_reachable: bool,
    /// Probed services in catalog order.
    pub results: Vec<ServiceResult>,
}

impl Measurement for Output {
    fn tools(&self) -> Vec<ToolVersion> {
        Vec::new()
    }
}

/// Why `ip.media` skipped or failed as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Failure {
    /// `base_url` is neither an `https://` URL nor a loopback `http://` URL.
    InvalidBaseUrl(String),
    /// None of the requested `services` exists in the catalog.
    NoService(Vec<String>),
    /// Neither IPv4 nor IPv6 is reachable on this host.
    NoFamily,
    /// The run was interrupted before finishing.
    Cancelled,
}
