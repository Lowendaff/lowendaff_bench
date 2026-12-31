//! iQIYI International (`iq.com`) regional availability probe.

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

/// Platform specification for iQIYI International.
pub const SPEC: Platform = Platform {
    id: "iqiyi",
    name: "iQIYI",
    probe,
};

/// Probes iQIYI International over `family`.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(family, url("https://www.iq.com/"));
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses iQIYI International's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    if !(200..400).contains(&response.status) {
        return Verdict::Unexpected(format!("HTTP {}", response.status));
    }
    let Some(region) = extract_region(response) else {
        return parse::no_region();
    };
    if region == "CN" {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    Verdict::yes_in(region)
}

fn extract_region(response: &HttpResponse) -> Option<String> {
    if let Some(header) = response.header("x-custom-client-ip")
        && let Some((_, raw_cc)) = header.rsplit_once(':')
        && let Some(code) = normalize_iqiyi_region(raw_cc)
    {
        return Some(code);
    }
    if let Some(mod_cookie) = parse::cookie(response, "mod")
        && let Some(code) = normalize_iqiyi_region(&mod_cookie)
    {
        return Some(code);
    }
    let body = response.text();
    for (prefix, suffix) in [("\"mod\":\"", "\""), ("\"mod\": \"", "\"")] {
        if let Some(raw) = parse::extract_between(&body, prefix, suffix)
            && let Some(code) = normalize_iqiyi_region(raw)
        {
            return Some(code);
        }
    }
    None
}

fn normalize_iqiyi_region(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("ntw") {
        return Some("TW".to_owned());
    }
    if trimmed.eq_ignore_ascii_case("intl") {
        return None;
    }
    parse::country_code(trimmed)
}
