//! xAI Grok regional availability probe.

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

/// Platform specification for Grok.
pub const SPEC: Platform = Platform {
    id: "grok",
    name: "Grok",
    probe,
};

/// Probes Grok's Cloudflare trace and public xAI API endpoint concurrently over `family`.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let trace_req = HttpRequest::get(
            family,
            parse::endpoint(base_url, SPEC.id, "trace", "https://grok.com/cdn-cgi/trace"),
        );
        let api_req = HttpRequest::get(
            family,
            parse::endpoint(base_url, SPEC.id, "check", "https://api.x.ai/v1/models"),
        );
        let (trace, api) = tokio::join!(ctx.probe(&trace_req), ctx.probe(&api_req));
        match api {
            Ok(res) => parse(trace.ok().as_ref(), &res),
            Err(err) => parse::error_verdict(&err),
        }
    })
}

/// Evaluates Grok's trace and API responses into a [`Verdict`].
#[must_use]
pub fn parse(trace: Option<&HttpResponse>, api: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(api) {
        return early;
    }
    let region = trace.and_then(|res| parse::cf_trace_loc(&res.text()));
    if region.as_deref() == Some("CN") {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    if region.as_deref().is_some_and(is_unsupported_region) || matches!(api.status, 403 | 451) {
        return Verdict::no();
    }
    if matches!(api.status, 200 | 400 | 401) {
        return Verdict::Yes { region };
    }
    Verdict::Unexpected(format!("HTTP {}", api.status))
}

fn is_unsupported_region(code: &str) -> bool {
    matches!(code, "CN" | "RU" | "BY" | "IR" | "KP" | "SY" | "CU")
}
