//! Direct Cloudflare `/cdn-cgi/trace` GeoIP probe (`loc=XX`), bound strictly to the target IP
//! family's own egress socket and verified against the reflected `ip=` line.

use std::net::IpAddr;

use bench_api::Context;
use bench_api::HttpRequest;
use bench_api::HttpResponse;
use bench_api::IpFamily;

use super::super::parse;
use super::super::parse::ProviderData;
use super::super::parse::ProviderFailure;
use super::super::result::Output;
use super::ProbeFuture;
use super::Provider;

const TRACE_IPV4: &str = "https://1.1.1.1/cdn-cgi/trace";
const TRACE_IPV6: &str = "https://[2606:4700:4700::1111]/cdn-cgi/trace";

/// Provider specification for Cloudflare `/cdn-cgi/trace` GeoIP.
pub const SPEC: Provider = Provider {
    id: "cloudflare",
    name: "Cloudflare",
    has_score: false,
    probe,
};

/// Probes Cloudflare's `/cdn-cgi/trace` on `primary` for `ip`.
///
/// Over the live Internet (`base_url.is_none()`), cross-family transport fallback is disabled
/// because `/cdn-cgi/trace` reflects the caller's socket source IP rather than a URL parameter.
/// When `base_url` is set (loopback smoke tests), `ip` is embedded in `{base_url}/cloudflare/{ip}`
/// so loopback fallback remains supported.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    ip: IpAddr,
    primary: IpFamily,
    fallback: Option<IpFamily>,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let real = if ip.is_ipv6() { TRACE_IPV6 } else { TRACE_IPV4 };
        let url = parse::endpoint(base_url, SPEC.id, ip, real);
        let effective_fallback = if base_url.is_some() { fallback } else { None };
        let res = parse::send_for_ip(ctx, primary, effective_fallback, |fam| {
            HttpRequest::get(fam, url.clone())
        })
        .await?;
        parse(&res, ip)
    })
}

/// Parses a Cloudflare `/cdn-cgi/trace` response and extracts `loc=XX` only when `ip=` matches
/// `expected_ip`.
pub fn parse(
    response: &HttpResponse,
    expected_ip: IpAddr,
) -> Result<ProviderData, ProviderFailure> {
    if let Some(early) = parse::gate(response) {
        return Err(early);
    }
    if response.status != 200 {
        return Err(ProviderFailure::Unexpected(format!(
            "HTTP {}",
            response.status
        )));
    }
    let body = response.text();
    let mut raw_ip = None;
    let mut raw_loc = None;
    for line in body.lines() {
        if let Some(val) = line.strip_prefix("ip=") {
            raw_ip = Some(val.trim());
        } else if let Some(val) = line.strip_prefix("loc=") {
            raw_loc = Some(val.trim());
        }
    }
    let Some(seen_ip) = raw_ip.and_then(|val| val.parse::<IpAddr>().ok()) else {
        return Err(ProviderFailure::Unexpected(
            "missing Cloudflare trace ip".to_owned(),
        ));
    };
    let Some(loc) = raw_loc else {
        return Err(ProviderFailure::Unexpected(
            "missing Cloudflare trace loc".to_owned(),
        ));
    };
    if seen_ip != expected_ip {
        return Ok(ProviderData::default());
    }
    Ok(ProviderData {
        geo_country: parse::country_code(loc),
        ..ProviderData::default()
    })
}
