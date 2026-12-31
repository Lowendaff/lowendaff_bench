//! Hulu US storefront and authentication geo-block probe.

use bench_api::Context;
use bench_api::HttpRequest;
use bench_api::HttpResponse;
use bench_api::IpFamily;

use super::super::parse;
use super::super::result::Output;
use super::super::result::Restriction;
use super::super::result::Verdict;
use super::Platform;
use super::ProbeFuture;

/// Platform specification for Hulu.
pub const SPEC: Platform = Platform {
    id: "hulu",
    name: "Hulu",
    probe,
};

/// Probes Hulu over `family`: checks `/welcome` (following same-host `/welcome` redirects while
/// stopping on cross-domain geo-redirects to Disney+ or Hulu Japan).
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let mut target =
            parse::endpoint(base_url, SPEC.id, "check", "https://www.hulu.com/welcome");
        for _ in 0..3 {
            let req = HttpRequest::get(family, target);
            let res = match parse::send(ctx, req).await {
                Ok(res) => res,
                Err(verdict) => return verdict,
            };
            let verdict = parse(&res);
            if base_url.is_some()
                || !(300..400).contains(&res.status)
                || !matches!(verdict, Verdict::Unexpected(_))
            {
                return verdict;
            }
            let Some(next) = same_host_hulu_redirect(&res) else {
                return verdict;
            };
            target = next;
        }
        parse::no_region()
    })
}

fn same_host_hulu_redirect(response: &HttpResponse) -> Option<String> {
    let loc = response.header("location")?.trim();
    if let Some(path) = loc.strip_prefix('/')
        && !path.starts_with('/')
    {
        return Some(format!("https://www.hulu.com/{path}"));
    }
    let lower = loc.to_ascii_lowercase();
    if lower.starts_with("https://www.hulu.com/") || lower.starts_with("https://hulu.com/") {
        return Some(loc.to_owned());
    }
    None
}

/// Parses Hulu's storefront or authentication HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    let final_lower = response.final_url.to_ascii_lowercase();
    if final_lower.contains("disneyplus") || final_lower.contains("unavailable") {
        return Verdict::no();
    }
    if final_lower.contains("hulu.jp") || final_lower.contains("happyon.jp") {
        return Verdict::yes_in("JP");
    }
    if (300..400).contains(&response.status)
        && let Some(loc) = response.header("location")
    {
        let lower = loc.to_ascii_lowercase();
        if lower.contains("unavailable") || lower.contains("geo") || lower.contains("disneyplus") {
            return Verdict::no();
        }
        if lower.contains("hulu.jp") || lower.contains("happyon.jp") {
            return Verdict::yes_in("JP");
        }
    }
    let body = response.text();
    let lower = body.to_ascii_lowercase();
    if lower.contains("anonymous proxy tool") || lower.contains("unblocker") {
        return Verdict::No {
            restriction: Some(Restriction::ProxyDetected),
        };
    }
    if matches!(response.status, 403 | 406 | 451)
        || lower.contains("geo_blocked")
        || lower.contains("not available in your region")
    {
        return Verdict::no();
    }
    if lower.contains("login_forbidden")
        || lower.contains("login_bad_request")
        || lower.contains("your login is invalid")
    {
        return Verdict::yes_in("US");
    }
    if response.status == 200 && lower.contains("hulu") {
        return Verdict::yes_in("US");
    }
    if (200..400).contains(&response.status) {
        return parse::no_region();
    }
    Verdict::Unexpected(format!("HTTP {}", response.status))
}
