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
///
/// When Google GeoIP classifies an overseas IP as Mainland China (`CN`), `www.google.com/search`
/// returns `HTTP 302` to `www.google.com.hk` (`pref=hkredirect`) rather than `google.cn`. In that
/// case we issue one non-following check against `www.google.com.hk/search` to distinguish usable
/// `CN`-redirected search (`Verdict::yes_in("CN")`) from a stacked `/sorry/` CAPTCHA challenge.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let req = HttpRequest::get(
            family,
            parse::endpoint(
                base_url,
                SPEC.id,
                "check",
                "https://www.google.com/search?q=wikipedia&hl=en",
            ),
        );
        let res = match parse::send(ctx, req).await {
            Ok(res) => res,
            Err(verdict) => return verdict,
        };

        if is_cn_hk_redirect(&res) {
            let hk_req = HttpRequest::get(
                family,
                parse::endpoint(
                    base_url,
                    SPEC.id,
                    "check-hk",
                    "https://www.google.com.hk/search?q=wikipedia&hl=en",
                ),
            );
            return match parse::send(ctx, hk_req).await {
                Ok(hk_res) => parse_cn_followup(&hk_res),
                Err(verdict) => verdict,
            };
        }

        if base_url.is_none()
            && let Some(next_url) = official_regional_search_redirect(&res)
        {
            let next_req = HttpRequest::get(family, next_url);
            return match parse::send(ctx, next_req).await {
                Ok(next_res) => parse(&next_res),
                Err(verdict) => verdict,
            };
        }

        parse(&res)
    })
}

/// Parses Google Search's initial HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    parse_with_cn(response, false)
}

/// Parses the `www.google.com.hk/search` follow-up response after a `CN -> HK` (`hkredirect`)
/// `302` from `www.google.com`.
#[must_use]
pub fn parse_cn_followup(response: &HttpResponse) -> Verdict {
    parse_with_cn(response, true)
}

fn parse_with_cn(response: &HttpResponse, cn_redirected: bool) -> Verdict {
    let lower_url = response.final_url.to_ascii_lowercase();
    let lower_loc = response
        .header("location")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let lower_body = response.text().to_ascii_lowercase();
    if lower_url.contains("/sorry/")
        || is_sorry_location(&lower_loc)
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
    if (300..400).contains(&response.status) && is_google_cn_redirect(&lower_loc) {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    let ok_verdict = || {
        if cn_redirected {
            Verdict::yes_in("CN")
        } else {
            Verdict::yes()
        }
    };
    if (300..400).contains(&response.status) && is_consent_redirect(&lower_loc) {
        return ok_verdict();
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    if response.status == 200
        && (lower_body.contains("wikipedia")
            || lower_body.contains("<title>")
            || lower_body.contains("google"))
    {
        return ok_verdict();
    }
    Verdict::Unexpected(format!("HTTP {}", response.status))
}

fn parse_location_host_and_rest(lower_loc: &str) -> Option<(&str, &str)> {
    let trimmed = lower_loc.trim();
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let end = after_scheme
        .find(['/', '?', '#', '\\'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..end];
    let rest = &after_scheme[end..];
    if authority.contains('@') {
        return None;
    }
    let host = match authority.split_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        None => authority,
        _ => return None,
    };
    if host.is_empty() {
        return None;
    }
    Some((host, rest))
}

fn is_sorry_location(lower_loc: &str) -> bool {
    let trimmed = lower_loc.trim();
    if trimmed.starts_with("/sorry/") || trimmed == "/sorry" {
        return true;
    }
    let Some((host, rest)) = parse_location_host_and_rest(trimmed) else {
        return false;
    };
    is_official_google_host(host) && (rest.starts_with("/sorry/") || rest == "/sorry")
}

fn is_google_cn_redirect(lower_loc: &str) -> bool {
    let Some((host, _)) = parse_location_host_and_rest(lower_loc) else {
        return false;
    };
    matches!(host, "google.cn" | "www.google.cn")
}

fn is_cn_hk_redirect(response: &HttpResponse) -> bool {
    if !(300..400).contains(&response.status) {
        return false;
    }
    let lower_loc = response
        .header("location")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some((host, rest)) = parse_location_host_and_rest(&lower_loc) else {
        return false;
    };
    if rest.starts_with("/sorry/") || rest == "/sorry" {
        return false;
    }
    matches!(host, "www.google.com.hk" | "google.com.hk")
}

fn official_regional_search_redirect(response: &HttpResponse) -> Option<String> {
    if !(300..400).contains(&response.status) {
        return None;
    }
    let raw_loc = response.header("location")?.trim();
    let lower_loc = raw_loc.to_ascii_lowercase();
    if !lower_loc.starts_with("https://") {
        return None;
    }
    let (host, rest) = parse_location_host_and_rest(&lower_loc)?;
    if matches!(
        host,
        "google.cn" | "www.google.cn" | "google.com.hk" | "www.google.com.hk"
    ) {
        return None;
    }
    if !is_official_google_search_host(host) || !rest.starts_with("/search") {
        return None;
    }
    Some(raw_loc.to_owned())
}

fn is_official_google_tld(suffix: &str) -> bool {
    match suffix.split_once('.') {
        None => !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphabetic()),
        Some((sld, cctld)) => {
            matches!(sld, "co" | "com")
                && cctld.len() == 2
                && cctld.bytes().all(|b| b.is_ascii_alphabetic())
        }
    }
}

fn is_official_google_search_host(host: &str) -> bool {
    let suffix = host
        .strip_prefix("www.google.")
        .or_else(|| host.strip_prefix("google."));
    suffix.is_some_and(is_official_google_tld)
}

fn is_official_google_host(host: &str) -> bool {
    if is_official_google_search_host(host) {
        return true;
    }
    host.strip_prefix("consent.google.")
        .is_some_and(is_official_google_tld)
}

fn is_consent_redirect(lower_loc: &str) -> bool {
    let Some((host, _)) = parse_location_host_and_rest(lower_loc) else {
        return false;
    };
    host.strip_prefix("consent.google.")
        .is_some_and(is_official_google_tld)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use bench_api::CancellationToken;
    use bench_api::Context;
    use bench_api::HttpClient;
    use bench_api::HttpError;
    use bench_api::HttpFuture;
    use bench_api::HttpRequest;
    use bench_api::HttpResponse;
    use bench_api::IpFamily;
    use bench_host::profile::HostProfile;
    use tokio::time::Instant;

    use super::super::super::result::Output;
    use super::super::super::result::Restriction;
    use super::super::super::result::Verdict;

    fn test_context(http: Arc<dyn HttpClient>) -> Context<Output> {
        let (ctx, _channels) = Context::new(
            Arc::new(HostProfile::default()),
            Arc::new(BTreeMap::new()),
            Arc::new(BTreeMap::new()),
            Instant::now() + Duration::from_secs(60),
            PathBuf::from("/run/work"),
            CancellationToken::new(),
        );
        ctx.with_http(http)
    }

    struct SequencedHttp {
        calls: Mutex<Vec<String>>,
        answers: Mutex<Vec<Result<HttpResponse, HttpError>>>,
    }

    impl SequencedHttp {
        fn new(answers: Vec<Result<HttpResponse, HttpError>>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                answers: Mutex::new(answers),
            })
        }

        fn seen(&self) -> Vec<String> {
            self.calls.lock().expect("lock calls").clone()
        }
    }

    impl HttpClient for SequencedHttp {
        fn send<'a>(&'a self, request: &'a HttpRequest) -> HttpFuture<'a> {
            self.calls
                .lock()
                .expect("lock calls")
                .push(request.url.clone());
            let next = self.answers.lock().expect("lock answers").remove(0);
            Box::pin(async move { next })
        }
    }

    fn redirect(location: &str) -> HttpResponse {
        HttpResponse {
            status: 302,
            final_url: "https://www.google.com/search?q=wikipedia&hl=en".to_owned(),
            headers: vec![("location".to_owned(), location.to_owned())],
            body: Vec::new(),
        }
    }

    fn ok_html(url: &str, body: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            final_url: url.to_owned(),
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn distinguishes_eu_consent_redirects_from_sorry_captchas_and_spoofed_urls() {
        assert_eq!(
            super::parse(&redirect(
                "https://consent.google.com/m?continue=https://www.google.com/search?q%3Dwikipedia"
            )),
            Verdict::yes()
        );
        assert_eq!(
            super::parse(&redirect("https://consent.google.co.uk/m?continue=x")),
            Verdict::yes()
        );
        assert_eq!(
            super::parse(&redirect("https://consent.google.de/ml?continue=x")),
            Verdict::yes()
        );
        assert_eq!(
            super::parse(&redirect("https://www.google.com/sorry/index?continue=x")),
            Verdict::No {
                restriction: Some(Restriction::Captcha),
            }
        );
        assert_eq!(
            super::parse(&redirect("/sorry/index?continue=x")),
            Verdict::No {
                restriction: Some(Restriction::Captcha),
            }
        );
        assert_eq!(
            super::parse(&redirect("https://www.google.cn/")),
            Verdict::No {
                restriction: Some(Restriction::ChinaMainland),
            }
        );
        for spoofed in [
            "https://evil.example/?x=consent.google.com",
            "https://evil.example/consent.google.com",
            "https://consent.google.com@evil.example/m",
            "https://consent.google.com.evil.example/m",
            "https://consent.google.attacker.example/m",
            "https://consent.google./m",
            "https://evil.example/?x=google.cn",
            "https://evil.example/sorry/index",
            "https://evil.example/?pref=hkredirect&q=https://www.google.com.hk/search",
            "https://www.google.com.hk@evil.example/url?pref=hkredirect",
            "https://www.google.com.hk.evil.example/url?pref=hkredirect",
        ] {
            assert_eq!(
                super::parse(&redirect(spoofed)),
                Verdict::Unexpected("HTTP 302".to_owned()),
                "spoofed redirect {spoofed} must not pass"
            );
            assert!(
                !super::is_cn_hk_redirect(&redirect(spoofed)),
                "spoofed redirect {spoofed} must not trigger CN->HK follow-up"
            );
        }
    }

    #[tokio::test]
    async fn follows_cn_hkredirect_to_distinguish_usable_cn_search_from_sorry_captcha() {
        let hk_redirect_loc = concat!(
            "https://www.google.com.hk/url?sa=p&hl=zh-CN&pref=hkredirect&pval=yes",
            "&q=https://www.google.com.hk/search%3Fq%3Dwikipedia%26hl%3Den"
        );

        // Case 1: CN -> google.com.hk redirect where .com.hk search succeeds without CAPTCHA.
        let http_ok = SequencedHttp::new(vec![
            Ok(redirect(hk_redirect_loc)),
            Ok(ok_html(
                "https://www.google.com.hk/search?q=wikipedia&hl=en",
                "<title>wikipedia - Google Search</title>",
            )),
        ]);
        let ctx_ok = test_context(Arc::clone(&http_ok) as Arc<dyn HttpClient>);
        let verdict_ok =
            (super::SPEC.probe)(&ctx_ok, IpFamily::Ipv4, Some("http://127.0.0.1:9")).await;
        assert_eq!(verdict_ok, Verdict::yes_in("CN"));
        assert_eq!(
            http_ok.seen(),
            vec![
                "http://127.0.0.1:9/google-search/check",
                "http://127.0.0.1:9/google-search/check-hk",
            ]
        );

        // Case 2: CN -> google.com.hk redirect where .com.hk then challenges with /sorry/ CAPTCHA.
        let http_captcha = SequencedHttp::new(vec![
            Ok(redirect(hk_redirect_loc)),
            Ok(HttpResponse {
                status: 302,
                final_url: "https://www.google.com.hk/search?q=wikipedia&hl=en".to_owned(),
                headers: vec![(
                    "location".to_owned(),
                    "https://www.google.com.hk/sorry/index?continue=x".to_owned(),
                )],
                body: Vec::new(),
            }),
        ]);
        let ctx_captcha = test_context(Arc::clone(&http_captcha) as Arc<dyn HttpClient>);
        let verdict_captcha =
            (super::SPEC.probe)(&ctx_captcha, IpFamily::Ipv6, Some("http://127.0.0.1:9")).await;
        assert_eq!(
            verdict_captcha,
            Verdict::No {
                restriction: Some(Restriction::Captcha),
            }
        );
        assert_eq!(http_captcha.seen().len(), 2, "must never fetch /sorry/");
    }
}
