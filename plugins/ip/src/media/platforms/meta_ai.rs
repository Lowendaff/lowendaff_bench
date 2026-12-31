//! Meta AI (`meta.ai`) regional availability probe.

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

/// Platform specification for Meta AI.
pub const SPEC: Platform = Platform {
    id: "meta-ai",
    name: "Meta AI",
    probe,
};

/// Browser document `Accept` header sent for standard HTML navigation.
const ACCEPT_HTML: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

/// Probes Meta AI over `family` without bot User-Agent spoofing or challenge bypasses.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(family, url("https://www.meta.ai/"))
            .with_redirect(RedirectPolicy::Follow { max: 5 })
            .with_max_bytes(512 * 1024)
            .with_header("accept", ACCEPT_HTML);
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses Meta AI's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    let body = response.text();
    if body.contains("executeChallenge") || body.contains("__rd_verify_") {
        return Verdict::BlockedWaf;
    }
    if body.contains("AbraRateLimitedErrorRoot") {
        return Verdict::RateLimited;
    }
    if let Some(early) = parse::gate(response) {
        return early;
    }
    let region = extract_tos_region(&body);
    if region.as_deref() == Some("CN") {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    let lower = body.to_ascii_lowercase();
    if response.status == 451
        || body.contains("GeoBlockedErrorRoot")
        || body.contains("AbraGeoBlockedErrorRoot")
        || body.contains("\"isAllowed\":false")
        || body.contains("\\\"isAllowed\\\":false")
        || lower.contains("not yet available in your country")
        || lower.contains("isn't available yet in your")
        || region.as_deref().is_some_and(is_unsupported_region)
    {
        return Verdict::no();
    }
    if response.status == 200
        && (body.contains("AbraHomeRoot")
            || body.contains("KadabraRootContainer")
            || body.contains("AbraRoot")
            || body.contains("\"isAllowed\":true")
            || body.contains("\\\"isAllowed\\\":true"))
    {
        return Verdict::Yes { region };
    }
    if response.status == 403 {
        return Verdict::no();
    }
    Verdict::Unexpected(format!("HTTP {}", response.status))
}

fn extract_tos_region(body: &str) -> Option<String> {
    for (prefix, suffix) in [
        ("\"tosRegion\":\"", "\""),
        ("\\\"tosRegion\\\":\\\"", "\\\""),
    ] {
        if let Some(raw) = parse::extract_between(body, prefix, suffix) {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("UK") {
                return Some("GB".to_owned());
            }
            if trimmed.eq_ignore_ascii_case("EU") {
                continue;
            }
            if let Some(code) = parse::country_code(trimmed) {
                return Some(code);
            }
        }
    }
    None
}

fn is_unsupported_region(code: &str) -> bool {
    matches!(
        code,
        "CN" | "HK" | "MO" | "RU" | "BY" | "IR" | "KP" | "SY" | "CU"
    )
}
