//! Amazon Prime Video unlock probe.

use bench_api::Context;
use bench_api::HttpRequest;
use bench_api::HttpResponse;
use bench_api::IpFamily;
use bench_api::RedirectPolicy;

use super::super::parse;
use super::super::result::Output;
use super::super::result::Restriction;
use super::super::result::Verdict;
use super::Platform;
use super::ProbeFuture;

/// Platform specification for Prime Video.
pub const SPEC: Platform = Platform {
    id: "prime-video",
    name: "Prime Video",
    probe,
};

/// Maximum HTML payload retained for Prime Video storefront scripts (often >256 KiB).
const MAX_HTML_BYTES: usize = 1024 * 1024;

/// Probes Prime Video over `family`, following an Amazon regional storefront link when the global
/// landing page delegates to a domestic `www.amazon.<tld>` storefront.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(family, url("https://www.primevideo.com/"))
            .with_redirect(RedirectPolicy::Follow { max: 5 })
            .with_max_bytes(MAX_HTML_BYTES);
        let res = match parse::send(ctx, req).await {
            Ok(res) => res,
            Err(verdict) => return verdict,
        };
        let first = parse(&res);
        if base_url.is_none()
            && res.status == 200
            && matches!(first, Verdict::Unexpected(_))
            && let Some(storefront) = extract_storefront_url(&res.text())
        {
            let next_req = HttpRequest::get(family, storefront)
                .with_redirect(RedirectPolicy::Follow { max: 5 })
                .with_max_bytes(MAX_HTML_BYTES);
            if let Ok(next_res) = parse::send(ctx, next_req).await {
                return parse(&next_res);
            }
        }
        first
    })
}

/// Parses Prime Video's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    if response.status != 200 {
        return Verdict::Unexpected(format!("HTTP {}", response.status));
    }
    let body = response.text();
    if body.contains("api-services-support@amazon.com") {
        return Verdict::BlockedWaf;
    }
    if body.contains("\"isServiceRestricted\":true") || body.contains("ServiceAreaRestriction") {
        return Verdict::no();
    }
    if body.contains("vpn") && body.contains("proxy") && body.contains("HTTPProxy") {
        return Verdict::No {
            restriction: Some(Restriction::ProxyDetected),
        };
    }
    if let Some(region) = extract_territory(&body, &response.final_url) {
        return Verdict::Yes {
            region: Some(region),
        };
    }
    Verdict::Unexpected("missing currentTerritory".to_owned())
}

fn extract_territory(body: &str, final_url: &str) -> Option<String> {
    for (prefix, suffix) in [
        ("\"currentTerritory\":\"", "\""),
        ("\\\"currentTerritory\\\":\\\"", "\\\""),
        ("&quot;currentTerritory&quot;:&quot;", "&quot;"),
        ("countryCode=", "\\u0026"),
        ("countryCode=", "&"),
        ("countryCode=", "\""),
    ] {
        if let Some(raw) = parse::extract_between(body, prefix, suffix)
            && let Some(code) = parse::country_code(raw)
        {
            return Some(code);
        }
    }
    if body.contains("primevideo") || body.contains("dv-web") || body.contains("av-retail") {
        let lower_url = final_url.to_ascii_lowercase();
        for (host, code) in [
            ("://www.amazon.co.jp/", "JP"),
            ("://www.amazon.co.uk/", "GB"),
            ("://www.amazon.de/", "DE"),
            ("://www.amazon.com/", "US"),
        ] {
            if lower_url.contains(host) {
                return Some(code.to_owned());
            }
        }
    }
    None
}

fn extract_storefront_url(body: &str) -> Option<String> {
    let mut rest = body;
    while let Some(pos) = rest.find("https://www.amazon.") {
        let candidate_tail = &rest[pos..];
        let end = candidate_tail
            .find(['"', '\'', '<', '>', ' ', '\t', '\r', '\n'])
            .unwrap_or(candidate_tail.len());
        let raw_url = &candidate_tail[..end];
        if raw_url.contains("storefront") {
            return Some(raw_url.replace("&amp;", "&"));
        }
        rest = &candidate_tail[end..];
    }
    None
}
