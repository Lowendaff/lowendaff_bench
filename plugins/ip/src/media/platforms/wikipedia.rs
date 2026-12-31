//! Wikipedia read-only anonymous IP-range editability probe.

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

/// Platform specification for Wikipedia.
pub const SPEC: Platform = Platform {
    id: "wikipedia",
    name: "Wikipedia",
    probe,
};

/// Wikimedia API etiquette User-Agent header identifying this read-only diagnostic check.
const API_USER_AGENT: &str = "lowendaff-bench (https://github.com/Lowendaff/lowendaff_bench)";

/// Probes Wikipedia anonymous edit permissions via a strictly read-only MediaWiki `GET` query.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(
            family,
            url(concat!(
                "https://en.wikipedia.org/w/api.php?action=query",
                "&titles=Wikipedia:Sandbox&prop=info&intestactions=edit",
                "&intestactionsdetail=full&format=json"
            )),
        )
        .with_header("user-agent", API_USER_AGENT)
        .with_header("accept", "application/json");
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses Wikipedia's read-only permission response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    let region = extract_geoip_cookie(response);
    if response.status == 403 {
        return Verdict::No {
            restriction: Some(Restriction::EditBlocked),
        };
    }
    if response.status != 200 {
        return Verdict::Unexpected(format!("HTTP {}", response.status));
    }
    if let Some(val) = parse::json(response)
        && let Some(pages) = val
            .pointer("/query/pages")
            .and_then(serde_json::Value::as_object)
    {
        for page in pages.values() {
            match page.pointer("/actions/edit") {
                Some(serde_json::Value::Array(errors)) => {
                    return if errors.is_empty() {
                        Verdict::Yes { region }
                    } else {
                        Verdict::No {
                            restriction: Some(Restriction::EditBlocked),
                        }
                    };
                }
                Some(serde_json::Value::Bool(allowed)) => {
                    return if *allowed {
                        Verdict::Yes { region }
                    } else {
                        Verdict::No {
                            restriction: Some(Restriction::EditBlocked),
                        }
                    };
                }
                _ => {}
            }
        }
    }
    let body = response.text();
    if body.contains("wgBlocked")
        || body.contains("blockedtext")
        || body.contains("autoblockedtext")
        || body.contains("globalblocking-ipblocked")
    {
        return Verdict::No {
            restriction: Some(Restriction::EditBlocked),
        };
    }
    if body.contains("wpTextbox1") {
        return Verdict::Yes { region };
    }
    Verdict::Unexpected("unrecognized Wikipedia response".to_owned())
}

fn extract_geoip_cookie(response: &HttpResponse) -> Option<String> {
    let raw = parse::cookie(response, "GeoIP")?;
    let cc = raw.split(':').next()?;
    parse::country_code(cc)
}
