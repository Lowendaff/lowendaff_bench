//! TikTok regional availability probe.

use bench_api::Context;
use bench_api::HttpRequest;
use bench_api::HttpResponse;
use bench_api::IpFamily;
use bench_api::RedirectPolicy;

use super::super::parse;
use super::super::result::Output;
use super::super::result::Verdict;
use super::Platform;
use super::ProbeFuture;

/// Platform specification for TikTok.
pub const SPEC: Platform = Platform {
    id: "tiktok",
    name: "TikTok",
    probe,
};

/// Maximum HTML payload retained for TikTok SSR hydration extraction.
const MAX_HTML_BYTES: usize = 1024 * 1024;

/// Browser document `Accept` header sent on `/explore` fallback.
const ACCEPT_HTML: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

/// Probes TikTok over `family`: checks the homepage first and falls back to `/explore` when the
/// homepage serves a datacenter wait shell without hydration data.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let home_req = HttpRequest::get(
            family,
            parse::endpoint(base_url, SPEC.id, "check", "https://www.tiktok.com/"),
        )
        .with_redirect(RedirectPolicy::Follow { max: 5 })
        .with_max_bytes(MAX_HTML_BYTES);
        let first = match parse::send(ctx, home_req).await {
            Ok(res) => {
                let verdict = parse(&res);
                if !needs_explore_fallback(&res, &verdict) || base_url.is_some() {
                    return verdict;
                }
                verdict
            }
            Err(verdict) => return verdict,
        };

        let explore_req = HttpRequest::get(
            family,
            parse::endpoint(
                base_url,
                SPEC.id,
                "explore",
                "https://www.tiktok.com/explore",
            ),
        )
        .with_redirect(RedirectPolicy::Follow { max: 5 })
        .with_max_bytes(MAX_HTML_BYTES)
        .with_header("accept", ACCEPT_HTML);
        match parse::send(ctx, explore_req).await {
            Ok(res) => promote_idc(parse(&res)),
            Err(_) => first,
        }
    })
}

/// Promotes a fallback `/explore` `Yes` verdict (after a datacenter homepage shell) to
/// [`Verdict::Idc`].
#[must_use]
pub fn promote_idc(verdict: Verdict) -> Verdict {
    match verdict {
        Verdict::Yes { region } => Verdict::Idc { region },
        other => other,
    }
}

fn needs_explore_fallback(response: &HttpResponse, verdict: &Verdict) -> bool {
    matches!(verdict, Verdict::Unexpected(_)) || response.text().contains("Please wait...")
}

/// Parses TikTok's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    let lower_url = response.final_url.to_ascii_lowercase();
    if lower_url.contains("/about") || lower_url.contains("/notfound") {
        return Verdict::no();
    }
    if response.status != 200 {
        return Verdict::Unexpected(format!("HTTP {}", response.status));
    }
    let body = response.text();
    if body.contains("tiktok.com/hk/notfound") {
        return Verdict::no();
    }
    let region = extract_region(&body);
    match region.as_deref() {
        Some("CN" | "HK" | "IN" | "IR" | "KP" | "AF") => Verdict::no(),
        Some(code) => Verdict::yes_in(code),
        None => Verdict::Unexpected("missing TikTok region".to_owned()),
    }
}

fn extract_region(body: &str) -> Option<String> {
    if let Some(code) = parse::cf_trace_loc(body) {
        return Some(code);
    }
    if let Some(start) = body.find("\"webapp.app-context\"") {
        let after = &body[start + "\"webapp.app-context\"".len()..];
        if let Some(obj) = extract_json_object(after)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(obj)
            && let Some(raw) = val.get("region").and_then(serde_json::Value::as_str)
            && let Some(code) = parse::country_code(raw)
        {
            return Some(code);
        }
        let window = &after[..after.len().min(512)];
        if let Some(raw) = parse::extract_between(window, "\"region\":\"", "\"")
            && let Some(code) = parse::country_code(raw)
        {
            return Some(code);
        }
    }
    None
}

fn extract_json_object(text: &str) -> Option<&str> {
    let open = text.find('{')?;
    let tail = &text[open..];
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in tail.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&tail[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}
