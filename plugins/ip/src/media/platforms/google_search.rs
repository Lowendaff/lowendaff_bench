//! Google Search anti-abuse `/sorry/` CAPTCHA status probe.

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

/// Platform specification for Google Search.
pub const SPEC: Platform = Platform {
    id: "google-search",
    name: "Google Search",
    probe,
};

/// Probes Google Search over `family` without following `/sorry/` CAPTCHA redirects.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(
            family,
            url("https://www.google.com/search?q=wikipedia&hl=en"),
        );
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses Google Search's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    let lower_url = response.final_url.to_ascii_lowercase();
    let lower_loc = response
        .header("location")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let lower_body = response.text().to_ascii_lowercase();
    if lower_url.contains("/sorry/")
        || lower_loc.contains("/sorry/")
        || lower_body.contains("unusual traffic from your computer network")
        || lower_body.contains("g-recaptcha")
    {
        return Verdict::No {
            restriction: Some(Restriction::Captcha),
        };
    }
    if let Some(early) = parse::gate(response) {
        return early;
    }
    if (300..400).contains(&response.status) && lower_loc.contains("google.cn") {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    if response.status == 200
        && (lower_body.contains("wikipedia")
            || lower_body.contains("<title>")
            || lower_body.contains("google"))
    {
        return Verdict::yes();
    }
    Verdict::Unexpected(format!("HTTP {}", response.status))
}
