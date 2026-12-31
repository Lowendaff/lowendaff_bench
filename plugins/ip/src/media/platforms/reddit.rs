//! Reddit datacenter IP block probe.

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

/// Platform specification for Reddit.
pub const SPEC: Platform = Platform {
    id: "reddit",
    name: "Reddit",
    probe,
};

/// Probes Reddit over `family`.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(family, url("https://www.reddit.com/"))
            .with_redirect(RedirectPolicy::Follow { max: 3 });
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses Reddit's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    let lower = response.text().to_ascii_lowercase();
    if matches!(response.status, 403 | 451) {
        if lower.contains("blocked by network security")
            || lower.contains("whoa there")
            || lower.contains("blocked")
        {
            return Verdict::No {
                restriction: Some(Restriction::ProxyDetected),
            };
        }
        return Verdict::no();
    }
    if matches!(response.status, 200 | 302) {
        return Verdict::yes();
    }
    Verdict::Unexpected(format!("HTTP {}", response.status))
}
