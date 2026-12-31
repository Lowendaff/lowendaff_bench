//! OpenAI ChatGPT web and mobile app availability probe.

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

/// Platform specification for ChatGPT.
pub const SPEC: Platform = Platform {
    id: "chatgpt",
    name: "ChatGPT",
    probe,
};

/// Probes ChatGPT's Cloudflare trace, web frontend, and mobile app API concurrently over `family`.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let trace_req = HttpRequest::get(
            family,
            parse::endpoint(
                base_url,
                SPEC.id,
                "trace",
                "https://chatgpt.com/cdn-cgi/trace",
            ),
        );
        let web_req = HttpRequest::get(
            family,
            parse::endpoint(base_url, SPEC.id, "web", "https://chatgpt.com/"),
        )
        .with_redirect(RedirectPolicy::Follow { max: 3 });
        let ios_req = HttpRequest::get(
            family,
            parse::endpoint(
                base_url,
                SPEC.id,
                "ios",
                "https://ios.chat.openai.com/public-api/mobile/server_status/v1",
            ),
        );
        let (trace, web, ios) = tokio::join!(
            ctx.probe(&trace_req),
            ctx.probe(&web_req),
            ctx.probe(&ios_req)
        );
        match (&web, &ios) {
            (Err(err), Err(_)) => parse::error_verdict(err),
            _ => parse(trace.ok().as_ref(), web.ok().as_ref(), ios.ok().as_ref()),
        }
    })
}

/// Evaluates ChatGPT's trace, web entry, and mobile app API responses into a [`Verdict`].
#[must_use]
pub fn parse(
    trace: Option<&HttpResponse>,
    web: Option<&HttpResponse>,
    ios: Option<&HttpResponse>,
) -> Verdict {
    let region = trace.and_then(|res| parse::cf_trace_loc(&res.text()));
    if region.as_deref() == Some("CN") {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    let web_state = web.map_or(Surface::Unreachable, classify_web);
    let ios_state = ios.map_or(Surface::Unreachable, classify_ios);
    match (web_state, ios_state) {
        (Surface::Available, Surface::Available) => Verdict::Yes { region },
        (Surface::Available, _) => Verdict::WebOnly { region },
        (_, Surface::Available) => Verdict::AppOnly { region },
        (Surface::Proxy, _) | (_, Surface::Proxy) => Verdict::No {
            restriction: Some(Restriction::ProxyDetected),
        },
        (Surface::GeoBlocked, _) | (_, Surface::GeoBlocked) => Verdict::no(),
        (Surface::RateLimited, _) | (_, Surface::RateLimited) => Verdict::RateLimited,
        (Surface::Waf, _) | (_, Surface::Waf) => {
            if region.as_deref().is_some_and(is_unsupported_region) {
                Verdict::no()
            } else {
                Verdict::BlockedWaf
            }
        }
        _ if region.as_deref().is_some_and(is_unsupported_region) => Verdict::no(),
        (Surface::Other(code), _) | (_, Surface::Other(code)) => {
            Verdict::Unexpected(format!("HTTP {code}"))
        }
        (Surface::Unreachable, Surface::Unreachable) => {
            Verdict::Unexpected("missing ChatGPT response".to_owned())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Available,
    GeoBlocked,
    Proxy,
    Waf,
    RateLimited,
    Unreachable,
    Other(u16),
}

fn classify_web(response: &HttpResponse) -> Surface {
    if let Some(early) = parse::gate(response) {
        return map_gate(&early, response.status);
    }
    let lower = response.text().to_ascii_lowercase();
    if is_proxy_body(&lower) {
        return Surface::Proxy;
    }
    if response.status == 451 || is_geo_body(&lower) {
        return Surface::GeoBlocked;
    }
    if response.status == 200 {
        return Surface::Available;
    }
    if response.status == 403 {
        return Surface::GeoBlocked;
    }
    Surface::Other(response.status)
}

fn classify_ios(response: &HttpResponse) -> Surface {
    if let Some(early) = parse::gate(response) {
        return map_gate(&early, response.status);
    }
    let lower = response.text().to_ascii_lowercase();
    if is_proxy_body(&lower) {
        return Surface::Proxy;
    }
    if response.status == 451 || is_geo_body(&lower) {
        return Surface::GeoBlocked;
    }
    if response.status == 200 && lower.contains("\"status\"") && lower.contains("\"normal\"") {
        return Surface::Available;
    }
    if response.status == 403 {
        return Surface::GeoBlocked;
    }
    Surface::Other(response.status)
}

const fn map_gate(verdict: &Verdict, status: u16) -> Surface {
    match verdict {
        Verdict::BlockedWaf => Surface::Waf,
        Verdict::RateLimited => Surface::RateLimited,
        _ => Surface::Other(status),
    }
}

fn is_proxy_body(lower: &str) -> bool {
    lower.contains("disallowed isp")
        || lower.contains("disallowed_isp")
        || lower.contains("detected a vpn")
        || (lower.contains("vpn") && (lower.contains("proxy") || lower.contains("unblocker")))
}

fn is_geo_body(lower: &str) -> bool {
    lower.contains("unsupported_country")
        || lower.contains("not available in your country")
        || lower.contains("unavailable in your region")
}

fn is_unsupported_region(code: &str) -> bool {
    matches!(
        code,
        "CN" | "HK" | "MO" | "RU" | "BY" | "IR" | "KP" | "SY" | "CU"
    )
}
