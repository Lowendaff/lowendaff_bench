//! Concurrent orchestration of intelligence providers, DNSBL checks, and port-25 mail probes,
//! plus multi-source identity, geolocation, and risk aggregation for IPv4 and IPv6.

use std::net::IpAddr;
use std::net::SocketAddr;

use bench_api::Context;
use bench_api::IpFamily;
use bench_api::Step;
use bench_api::Stop;
use bench_host::network::Address;

use super::dnsbl;
use super::mail;
use super::parse;
use super::parse::ProviderData;
use super::parse::ProviderFailure;
use super::providers;
use super::providers::Provider;
use super::result::DnsblSummary;
use super::result::FactorSummary;
use super::result::Failure;
use super::result::FamilyReport;
use super::result::GeoIssue;
use super::result::GeoSource;
use super::result::MailCheck;
use super::result::Output;
use super::result::RiskFactor;
use super::result::Settings;
use super::result::UsageSource;
use super::result::UsageType;

/// Validated runtime endpoints passed into [`measure`].
#[derive(Debug, Clone, Default)]
pub struct Endpoints {
    /// Optional base URL override for intelligence providers.
    pub base_url: Option<String>,
    /// Optional loopback DNS server override for DNSBL checks.
    pub dns_server: Option<SocketAddr>,
    /// Optional loopback SMTP server override for port-25 checks.
    pub smtp_server: Option<SocketAddr>,
}

/// Runs `ip.quality` across the host's reachable public IPv4 and IPv6 addresses.
pub async fn measure(
    ctx: &Context<Output>,
    settings: Settings,
    endpoints: &Endpoints,
) -> Result<Output, Stop<Failure>> {
    let network = &ctx.host().network;
    let ipv4_reachable = network.ipv4.reachable();
    let ipv6_reachable = network.ipv6.reachable();
    if !ipv4_reachable && !ipv6_reachable {
        return Err(Stop::Skipped(Failure::NoFamily));
    }

    let v4_ip = if ipv4_reachable {
        found_ip(&network.ipv4.address)
    } else {
        None
    };
    let v6_ip = if ipv6_reachable {
        found_ip(&network.ipv6.address)
    } else {
        None
    };
    if v4_ip.is_none() && v6_ip.is_none() {
        return Err(Stop::Skipped(Failure::NoPublicAddress));
    }
    if ctx.cancel_token().is_cancelled() {
        return Err(Stop::Failed(Failure::Cancelled));
    }

    let mut output = Output {
        settings: settings.clone(),
        ipv4_reachable,
        ipv6_reachable,
        ipv4: None,
        ipv6: None,
    };

    let targets = [
        (IpFamily::Ipv4, v4_ip, v6_ip, ipv6_reachable, false),
        (IpFamily::Ipv6, v6_ip, v4_ip, ipv4_reachable, true),
    ];
    for (family, maybe_ip, other_ip, other_reachable, ipv6) in targets {
        let Some(ip) = maybe_ip else {
            continue;
        };
        if ctx.cancel_token().is_cancelled() {
            return Err(Stop::Failed(Failure::Cancelled));
        }
        let fallback =
            other_reachable.then_some(if ipv6 { IpFamily::Ipv4 } else { IpFamily::Ipv6 });

        ctx.progress(Step::IpQuality {
            stage: "intelligence",
            ipv6,
        });
        let base_url = endpoints.base_url.as_deref();
        let intel_tasks = providers::ALL.into_iter().map(|spec| async move {
            let res = (spec.probe)(ctx, ip, family, fallback, base_url).await;
            (spec, res)
        });
        let cancel = ctx.cancel_token();
        let mut intel_outcomes =
            bench_api::run_bounded(providers::ALL.len(), &cancel, intel_tasks).await;
        if cancel.is_cancelled() {
            return Err(Stop::Failed(Failure::Cancelled));
        }
        if let Some(peer_ip) = other_ip {
            for (_, res) in &mut intel_outcomes {
                match res {
                    Ok(data) => {
                        if let Some(super::result::ScoreVerdict::Unexpected(why)) = &mut data.score
                        {
                            *why = parse::scrub_ip(why, peer_ip);
                        }
                    }
                    Err(ProviderFailure::Unexpected(why)) => {
                        *why = parse::scrub_ip(why, peer_ip);
                    }
                    Err(_) => {}
                }
            }
        }

        let dnsbl_summary = if settings.dnsbl {
            ctx.progress(Step::IpQuality {
                stage: "dnsbl",
                ipv6,
            });
            let zones = dnsbl::zones_for(ip);
            let dns_server = endpoints.dns_server;
            let zone_tasks = zones
                .into_iter()
                .map(|zone| dnsbl::check_zone(ctx, ip, zone, dns_server));
            let outcomes =
                bench_api::run_bounded(dnsbl::DNSBL_CONCURRENCY, &cancel, zone_tasks).await;
            if cancel.is_cancelled() {
                return Err(Stop::Failed(Failure::Cancelled));
            }
            Some(dnsbl::summarize(outcomes))
        } else {
            None
        };

        let mail_checks = if settings.mail {
            ctx.progress(Step::IpQuality {
                stage: "mail",
                ipv6,
            });
            let smtp = endpoints.smtp_server;
            let mail_tasks = mail::PROVIDERS
                .into_iter()
                .map(|target| mail::check_provider(ctx, family, target, smtp));
            let checks = bench_api::run_bounded(mail::PROVIDERS.len(), &cancel, mail_tasks).await;
            if cancel.is_cancelled() {
                return Err(Stop::Failed(Failure::Cancelled));
            }
            checks
        } else {
            Vec::new()
        };

        let report = aggregate(ip, &intel_outcomes, dnsbl_summary, mail_checks);
        if ipv6 {
            output.ipv6 = Some(Box::new(report));
        } else {
            output.ipv4 = Some(Box::new(report));
        }
        ctx.publish(&output);
    }

    Ok(output)
}

fn found_ip(address: &Address) -> Option<IpAddr> {
    match address {
        Address::Found { address, .. } => Some(*address),
        _ => None,
    }
}

/// Combines provider responses into one [`FamilyReport`].
#[must_use]
pub fn aggregate(
    address: IpAddr,
    intel: &[(Provider, Result<ProviderData, ProviderFailure>)],
    dnsbl: Option<DnsblSummary>,
    mail: Vec<MailCheck>,
) -> FamilyReport {
    let find_ok = |id: &str| -> Option<&ProviderData> {
        intel
            .iter()
            .find_map(|(spec, res)| (spec.id == id).then(|| res.as_ref().ok()).flatten())
    };

    let priority_ids = [
        "ipapi",
        "ripestat",
        "ipinfo",
        "ipwhois",
        "proxycheck",
        "shodan",
        "scamalytics",
    ];
    let asn = priority_ids
        .iter()
        .find_map(|id| find_ok(id).and_then(|d| d.asn));
    let org = match asn {
        Some(chosen) => priority_ids
            .iter()
            .find_map(|id| {
                find_ok(id)
                    .filter(|d| d.asn == Some(chosen))
                    .and_then(|d| d.org.clone())
            })
            .or_else(|| {
                priority_ids.iter().find_map(|id| {
                    find_ok(id)
                        .filter(|d| d.asn.is_none())
                        .and_then(|d| d.org.clone())
                })
            }),
        None => priority_ids
            .iter()
            .find_map(|id| find_ok(id).and_then(|d| d.org.clone())),
    };
    let hostname = ["ipinfo", "shodan", "scamalytics"]
        .iter()
        .find_map(|id| find_ok(id).and_then(|d| d.hostname.clone()));
    let rir = ["ripestat", "ipapi", "ipwhois"]
        .iter()
        .find_map(|id| find_ok(id).and_then(|d| d.rir.clone()));
    let registered_country = ["ripestat", "ipapi"]
        .iter()
        .find_map(|id| find_ok(id).and_then(|d| d.registered_country.clone()));
    let asn_usage = resolve_asn_usage(
        find_ok("ipapi").and_then(|d| d.asn_usage),
        find_ok("ipwhois").and_then(|d| d.asn_usage),
        find_ok("proxycheck").and_then(|d| d.asn_usage),
        find_ok("shodan").and_then(|d| d.asn_usage),
    );
    let company_usage = find_ok("ipapi")
        .and_then(|d| d.company_usage)
        .or_else(|| find_ok("scamalytics").and_then(|d| d.company_usage))
        .or_else(|| corroborated_company_usage(intel));
    let usage = company_usage.or(asn_usage);
    let dual_isp = match (asn_usage, company_usage) {
        (Some(asn_t), Some(comp_t)) => {
            Some(asn_t == UsageType::Residential && comp_t == UsageType::Residential)
        }
        _ => None,
    };
    let mut usage_sources = Vec::new();
    for id in ["ipapi", "ipwhois", "scamalytics", "proxycheck", "shodan"] {
        if let Some((spec, Ok(data))) = intel.iter().find(|(s, _)| s.id == id)
            && (data.asn_usage.is_some() || data.company_usage.is_some())
        {
            usage_sources.push(UsageSource {
                source: spec.name,
                asn_usage: data.asn_usage,
                company_usage: data.company_usage,
            });
        }
    }

    let geolocation = collect_geolocation(intel);

    let mut scores = Vec::new();
    let mut notes = Vec::new();
    for (spec, res) in intel {
        match res {
            Ok(data) => {
                if spec.has_score
                    && let Some(score) = &data.score
                {
                    let scrubbed_score = match score {
                        super::result::ScoreVerdict::Unexpected(why) => {
                            super::result::ScoreVerdict::Unexpected(parse::scrub_ip(why, address))
                        }
                        other => other.clone(),
                    };
                    scores.push((spec.name, scrubbed_score));
                }
            }
            Err(fail) => {
                let scrubbed = match fail {
                    ProviderFailure::Unexpected(why) => {
                        ProviderFailure::Unexpected(parse::scrub_ip(why, address))
                    }
                    other => other.clone(),
                };
                if let ProviderFailure::Unexpected(why) = &scrubbed {
                    notes.push((spec.name, why.clone()));
                }
                if spec.has_score {
                    scores.push((spec.name, scrubbed.into_score()));
                }
            }
        }
    }

    let factors = RiskFactor::ALL
        .into_iter()
        .map(|factor| {
            let mut checked = 0;
            let mut flagged_by = Vec::new();
            for (spec, res) in intel {
                if let Ok(data) = res
                    && let Some((_, hit)) = data.flags.iter().find(|(f, _)| *f == factor)
                {
                    checked += 1;
                    if *hit {
                        flagged_by.push(spec.name);
                    }
                }
            }
            FactorSummary {
                factor,
                checked,
                flagged_by,
            }
        })
        .collect();

    FamilyReport {
        address,
        asn,
        org,
        hostname,
        rir,
        registered_country,
        geolocation,
        usage,
        asn_usage,
        company_usage,
        dual_isp,
        usage_sources,
        scores,
        factors,
        dnsbl,
        mail,
        notes,
    }
}

const GEO_PROVIDER_IDS: [&str; 5] = ["ipinfo", "cloudflare", "ipwhois", "dbip", "ipapi"];

fn resolve_asn_usage(
    ipapi: Option<UsageType>,
    ipwhois: Option<UsageType>,
    proxycheck: Option<UsageType>,
    shodan: Option<UsageType>,
) -> Option<UsageType> {
    if ipapi.is_some() {
        return ipapi;
    }
    // IPWHOIS uses a 5-class taxonomy without `mobile` or `cdn` (folding wireless carriers into
    // `isp` and edge CDNs into `hosting`); preserve specific `Mobile` / `ContentDelivery` signals.
    if proxycheck == Some(UsageType::Mobile)
        && matches!(ipwhois, None | Some(UsageType::Residential))
    {
        return Some(UsageType::Mobile);
    }
    if shodan == Some(UsageType::ContentDelivery)
        && matches!(ipwhois, None | Some(UsageType::Hosting))
    {
        return Some(UsageType::ContentDelivery);
    }
    ipwhois.or(proxycheck).or(shodan)
}

fn corroborated_company_usage(
    intel: &[(Provider, Result<ProviderData, ProviderFailure>)],
) -> Option<UsageType> {
    let find_ok = |id: &str| -> Option<&ProviderData> {
        intel
            .iter()
            .find_map(|(spec, res)| (spec.id == id).then(|| res.as_ref().ok()).flatten())
    };
    let any_datacenter_flagged = intel.iter().any(|(_, res)| {
        res.as_ref().is_ok_and(|data| {
            data.flags
                .iter()
                .any(|&(factor, hit)| factor == RiskFactor::Datacenter && hit)
        })
    });

    // When Scamalytics explicitly verified `Datacenter: No` / `Server: No` on an IP block whose
    // `Connection type` is `n/a` (common on European FTTH/broadband ISPs), pair that block-level
    // non-datacenter check with the WHOIS/intelligence connection usage.
    if let Some(scam) = find_ok("scamalytics") {
        let verified_non_dc = scam
            .flags
            .iter()
            .any(|&(factor, hit)| factor == RiskFactor::Datacenter && !hit);
        if verified_non_dc && !any_datacenter_flagged {
            return find_ok("ipwhois")
                .and_then(|d| d.asn_usage)
                .or_else(|| find_ok("proxycheck").and_then(|d| d.asn_usage))
                .filter(|&u| u != UsageType::Hosting);
        }
        return None;
    }

    // When Scamalytics was unavailable (e.g. WAF challenge or timeout), accept `company_usage`
    // only when IPWHOIS and ProxyCheck independently agree and no source flagged `Datacenter`.
    let whois_u = find_ok("ipwhois").and_then(|d| d.asn_usage)?;
    let pc_u = find_ok("proxycheck").and_then(|d| d.asn_usage)?;
    if whois_u == pc_u && (whois_u == UsageType::Hosting || !any_datacenter_flagged) {
        Some(whois_u)
    } else {
        None
    }
}

fn collect_geolocation(
    intel: &[(Provider, Result<ProviderData, ProviderFailure>)],
) -> Vec<GeoSource> {
    let mut out = Vec::new();
    for id in GEO_PROVIDER_IDS {
        let Some((spec, res)) = intel.iter().find(|(s, _)| s.id == id) else {
            continue;
        };
        let entry = match res {
            Ok(data) => {
                let has_country = data.geo_country.is_some();
                GeoSource {
                    source: spec.name,
                    country: data.geo_country.clone(),
                    city: has_country.then(|| data.city.clone()).flatten(),
                    region: has_country.then(|| data.region.clone()).flatten(),
                    timezone: has_country.then(|| data.timezone.clone()).flatten(),
                    issue: None,
                }
            }
            Err(fail) => GeoSource {
                source: spec.name,
                country: None,
                city: None,
                region: None,
                timezone: None,
                issue: Some(match fail {
                    ProviderFailure::BlockedWaf => GeoIssue::BlockedWaf,
                    ProviderFailure::RateLimited => GeoIssue::RateLimited,
                    ProviderFailure::NoAddress => GeoIssue::NoAddress,
                    ProviderFailure::TimedOut => GeoIssue::TimedOut,
                    ProviderFailure::Unexpected(_) => GeoIssue::Unexpected,
                }),
            },
        };
        out.push(entry);
    }
    out
}
