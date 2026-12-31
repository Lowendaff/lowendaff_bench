//! Peacock `/unavailable` redirect and territory header probe.

use bench_api::Context;
use bench_api::HttpRequest;
use bench_api::HttpResponse;
use bench_api::IpFamily;

use super::super::parse;
use super::super::result::Output;
use super::super::result::Verdict;
use super::Platform;
use super::ProbeFuture;

/// Platform specification for Peacock.
pub const SPEC: Platform = Platform {
    id: "peacock",
    name: "Peacock",
    probe,
};

/// Probes Peacock over `family`.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(family, url("https://www.peacocktv.com/"));
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses Peacock's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    if response
        .final_url
        .to_ascii_lowercase()
        .contains("unavailable")
    {
        return Verdict::no();
    }
    if let Some(loc) = response.header("location")
        && loc.to_ascii_lowercase().contains("unavailable")
    {
        return Verdict::no();
    }
    if let Some(raw) = response.header("x-skyott-territory")
        && let Some(territory) = parse::country_code(raw)
    {
        if matches!(response.status, 200 | 301 | 302) {
            return Verdict::yes_in(territory);
        }
        return Verdict::Unexpected(format!("HTTP {}", response.status));
    }
    if response.status == 200 {
        let lower = response.text().to_ascii_lowercase();
        if lower.contains("unavailable in your") || lower.contains("not available in your") {
            return Verdict::no();
        }
        if lower.contains("peacock") {
            return Verdict::yes_in("US");
        }
        return parse::no_region();
    }
    if (300..400).contains(&response.status) {
        return parse::no_region();
    }
    Verdict::Unexpected(format!("HTTP {}", response.status))
}
