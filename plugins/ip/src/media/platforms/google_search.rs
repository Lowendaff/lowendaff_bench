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
    if (300..400).contains(&response.status) && is_consent_redirect(&lower_loc) {
        return Verdict::yes();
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

fn is_consent_redirect(lower_loc: &str) -> bool {
    let trimmed = lower_loc.trim();
    let Some(after_scheme) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    else {
        return false;
    };
    let end = after_scheme
        .find(['/', '?', '#', '\\'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..end];
    if authority.contains('@') {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        None => authority,
        _ => return false,
    };
    if host == "consent.google.com" {
        return true;
    }
    let Some(suffix) = host.strip_prefix("consent.google.") else {
        return false;
    };
    match suffix.split_once('.') {
        None => !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphabetic()),
        Some((sld, cctld)) => {
            matches!(sld, "co" | "com")
                && cctld.len() == 2
                && cctld.bytes().all(|b| b.is_ascii_alphabetic())
        }
    }
}

#[cfg(test)]
mod tests {
    use bench_api::HttpResponse;

    use super::super::super::result::Restriction;
    use super::super::super::result::Verdict;

    fn redirect(location: &str) -> HttpResponse {
        HttpResponse {
            status: 302,
            final_url: "https://www.google.com/search?q=wikipedia&hl=en".to_owned(),
            headers: vec![("location".to_owned(), location.to_owned())],
            body: Vec::new(),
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
        for spoofed in [
            "https://evil.example/?x=consent.google.com",
            "https://evil.example/consent.google.com",
            "https://consent.google.com@evil.example/m",
            "https://consent.google.com.evil.example/m",
            "https://consent.google.attacker.example/m",
            "https://consent.google./m",
        ] {
            assert_eq!(
                super::parse(&redirect(spoofed)),
                Verdict::Unexpected("HTTP 302".to_owned()),
                "spoofed redirect {spoofed} must not pass as consent"
            );
        }
    }
}
