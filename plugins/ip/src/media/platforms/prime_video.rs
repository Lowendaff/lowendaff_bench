//! Amazon Prime Video unlock probe.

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

/// Platform specification for Prime Video.
pub const SPEC: Platform = Platform {
    id: "prime-video",
    name: "Prime Video",
    probe,
};

/// Maximum HTML payload retained for Prime Video storefront scripts (often >256 KiB).
const MAX_HTML_BYTES: usize = 1024 * 1024;

/// Official Amazon retail storefront hostnames and their two-letter storefront territory codes.
const STOREFRONT_HOSTS: [(&str, &str); 23] = [
    ("www.amazon.com", "US"),
    ("www.amazon.co.jp", "JP"),
    ("www.amazon.co.uk", "UK"),
    ("www.amazon.de", "DE"),
    ("www.amazon.fr", "FR"),
    ("www.amazon.it", "IT"),
    ("www.amazon.es", "ES"),
    ("www.amazon.ca", "CA"),
    ("www.amazon.com.au", "AU"),
    ("www.amazon.in", "IN"),
    ("www.amazon.com.br", "BR"),
    ("www.amazon.com.mx", "MX"),
    ("www.amazon.nl", "NL"),
    ("www.amazon.pl", "PL"),
    ("www.amazon.se", "SE"),
    ("www.amazon.sg", "SG"),
    ("www.amazon.ae", "AE"),
    ("www.amazon.sa", "SA"),
    ("www.amazon.com.tr", "TR"),
    ("www.amazon.co.za", "ZA"),
    ("www.amazon.eg", "EG"),
    ("www.amazon.com.be", "BE"),
    ("www.amazon.ie", "IE"),
];

/// Probes Prime Video over `family`, following an Amazon regional storefront link when the global
/// landing page delegates to a domestic `www.amazon.<tld>` storefront.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(family, url("https://www.primevideo.com/"))
            .with_redirect(RedirectPolicy::Follow { max: 5 })
            .with_max_bytes(MAX_HTML_BYTES);
        let res = match parse::send(ctx, req).await {
            Ok(res) => res,
            Err(verdict) => return verdict,
        };
        let first = parse(&res);
        if base_url.is_none()
            && res.status == 200
            && matches!(first, Verdict::Unexpected(_))
            && let Some(storefront) = extract_storefront_url(&res.text())
        {
            let next_req = HttpRequest::get(family, storefront)
                .with_redirect(RedirectPolicy::Follow { max: 5 })
                .with_max_bytes(MAX_HTML_BYTES);
            if let Ok(next_res) = parse::send(ctx, next_req).await {
                return parse(&next_res);
            }
        }
        first
    })
}

/// Parses Prime Video's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    if response.status != 200 {
        return Verdict::Unexpected(format!("HTTP {}", response.status));
    }
    let body = response.text();
    if body.contains("api-services-support@amazon.com") {
        return Verdict::BlockedWaf;
    }
    if body.contains("\"isServiceRestricted\":true") || body.contains("ServiceAreaRestriction") {
        return Verdict::no();
    }
    if body.contains("vpn") && body.contains("proxy") && body.contains("HTTPProxy") {
        return Verdict::No {
            restriction: Some(Restriction::ProxyDetected),
        };
    }
    if let Some(region) = extract_territory(&body, &response.final_url) {
        return Verdict::Yes {
            region: Some(region),
        };
    }
    Verdict::Unexpected("missing currentTerritory".to_owned())
}

fn extract_territory(body: &str, final_url: &str) -> Option<String> {
    for (prefix, suffix) in [
        ("\"currentTerritory\":\"", "\""),
        ("\\\"currentTerritory\\\":\\\"", "\\\""),
        ("&quot;currentTerritory&quot;:&quot;", "&quot;"),
        ("countryCode=", "\\u0026"),
        ("countryCode=", "&"),
        ("countryCode=", "\""),
    ] {
        if let Some(raw) = parse::extract_between(body, prefix, suffix)
            && let Some(code) = parse::country_code(raw)
        {
            return Some(code);
        }
    }
    if (body.contains("primevideo") || body.contains("dv-web") || body.contains("av-retail"))
        && let Some(code) = storefront_country(final_url)
    {
        return Some(code.to_owned());
    }
    None
}

fn storefront_country(url: &str) -> Option<&'static str> {
    if !url
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
    {
        return None;
    }
    let after_scheme = &url[8..];
    let end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..end];
    if authority.contains(['@', ':']) {
        return None;
    }
    STOREFRONT_HOSTS
        .iter()
        .find_map(|&(host, code)| authority.eq_ignore_ascii_case(host).then_some(code))
}

fn extract_storefront_url(body: &str) -> Option<String> {
    let mut rest = body;
    while let Some(pos) = rest.find("https://www.amazon.") {
        let candidate_tail = &rest[pos..];
        let end = candidate_tail
            .find(['"', '\'', '<', '>', ' ', '\t', '\r', '\n', '\\'])
            .unwrap_or(candidate_tail.len());
        let raw_url = &candidate_tail[..end];
        if raw_url.contains("storefront")
            && !raw_url.bytes().any(|b| b.is_ascii_control())
            && storefront_country(raw_url).is_some()
        {
            return Some(raw_url.replace("&amp;", "&"));
        }
        rest = &candidate_tail[end..];
    }
    None
}

#[cfg(test)]
mod tests {
    use bench_api::HttpResponse;

    use super::super::super::result::Verdict;

    fn response(final_url: &str, body: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            final_url: final_url.to_owned(),
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn storefront_extractor_trims_js_backslash_and_enforces_amazon_host_allowlist() {
        let js_escaped = r#"{"redirect":"\"https://www.amazon.co.jp/gp/video/storefront\""}"#;
        assert_eq!(
            super::extract_storefront_url(js_escaped).as_deref(),
            Some("https://www.amazon.co.jp/gp/video/storefront")
        );

        let html_amp = concat!(
            "<a href=\"https://www.amazon.com.au/gp/video/storefront",
            "?ref=atv&amp;language=en_AU\">Prime</a>"
        );
        assert_eq!(
            super::extract_storefront_url(html_amp).as_deref(),
            Some("https://www.amazon.com.au/gp/video/storefront?ref=atv&language=en_AU")
        );

        for rejected in [
            r#"<a href="https://www.amazon.attacker.example/gp/video/storefront">x</a>"#,
            r#"<a href="https://www.amazon.com.evil.example/gp/video/storefront">x</a>"#,
            r#"<a href="https://www.amazon.com@attacker.example/gp/video/storefront">x</a>"#,
            r#"<a href="https://www.amazon.com:8443/gp/video/storefront">x</a>"#,
            r#"<a href="https://sub.www.amazon.com/gp/video/storefront">x</a>"#,
            r#"<a href="http://www.amazon.com/gp/video/storefront">x</a>"#,
        ] {
            assert_eq!(
                super::extract_storefront_url(rejected),
                None,
                "must reject non-allowlisted storefront URL in {rejected}"
            );
        }

        let mixed = concat!(
            r#"<a href="https://www.amazon.attacker.example/gp/video/storefront">bad</a>"#,
            r#"<script>var u = "https://www.amazon.de/gp/video/storefront\";</script>"#,
        );
        assert_eq!(
            super::extract_storefront_url(mixed).as_deref(),
            Some("https://www.amazon.de/gp/video/storefront")
        );
    }

    #[test]
    fn territory_fallback_shares_allowlist_and_rejects_rogue_domains() {
        for (url, expected) in [
            ("https://www.amazon.com/gp/video/storefront", "US"),
            ("https://www.amazon.co.jp/gp/video/storefront", "JP"),
            ("https://www.amazon.co.uk/gp/video/storefront", "UK"),
            ("https://www.amazon.com.be/gp/video/storefront", "BE"),
            ("https://WWW.AMAZON.IE/gp/video/storefront", "IE"),
        ] {
            assert_eq!(
                super::parse(&response(url, "<div class=\"dv-web\"></div>")),
                Verdict::yes_in(expected)
            );
        }

        for bad_url in [
            "https://www.amazon.attacker.example/gp/video/storefront",
            "https://www.amazon.com@attacker.example/gp/video/storefront",
            "https://www.amazon.com:443/gp/video/storefront",
            "https://evil.www.amazon.com/gp/video/storefront",
            "http://www.amazon.com/gp/video/storefront",
        ] {
            assert_eq!(
                super::parse(&response(bad_url, "<div class=\"dv-web\"></div>")),
                Verdict::Unexpected("missing currentTerritory".to_owned()),
                "must reject final_url {bad_url}"
            );
        }
    }
}
