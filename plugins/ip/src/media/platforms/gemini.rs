//! Google Gemini regional availability probe.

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

/// Platform specification for Google Gemini.
pub const SPEC: Platform = Platform {
    id: "gemini",
    name: "Google Gemini",
    probe,
};

/// Maximum HTML payload retained for Gemini initial SSR payload extraction.
const MAX_HTML_BYTES: usize = 1024 * 1024;

/// Probes Google Gemini over `family`.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::get(family, url("https://gemini.google.com/?hl=en"))
            .with_redirect(RedirectPolicy::Follow { max: 5 })
            .with_max_bytes(MAX_HTML_BYTES);
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses Google Gemini's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    let lower_url = response.final_url.to_ascii_lowercase();
    let lower_loc = response
        .header("location")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let body = response.text();
    let lower_body = body.to_ascii_lowercase();
    if lower_url.contains("/sorry/")
        || lower_loc.contains("/sorry/")
        || lower_body.contains("unusual traffic from your computer network")
    {
        return Verdict::No {
            restriction: Some(Restriction::Captcha),
        };
    }
    if let Some(early) = parse::gate(response) {
        return early;
    }
    if lower_url.contains("google.cn") || lower_loc.contains("google.cn") {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    if matches!(response.status, 403 | 451)
        || lower_url.contains("/faq")
        || lower_url.contains("unavailable")
        || lower_url.contains("support.google.com")
    {
        return Verdict::no();
    }
    if response.status != 200 {
        return Verdict::Unexpected(format!("HTTP {}", response.status));
    }
    let Some(region) = extract_region(&body) else {
        return parse::no_region();
    };
    if region == "CN" {
        return Verdict::No {
            restriction: Some(Restriction::ChinaMainland),
        };
    }
    if is_unsupported_region(&region) {
        return Verdict::no();
    }
    Verdict::yes_in(region)
}

fn extract_region(body: &str) -> Option<String> {
    if let Some(iso3) = parse::extract_between(body, ",2,1,200,\"", "\"")
        && let Some(iso2) = iso3_to_iso2(iso3)
    {
        return Some(iso2.to_owned());
    }
    if let Some(raw) = parse::extract_between(body, "\"countryCode\":\"", "\"")
        && let Some(code) = parse::country_code(raw)
    {
        return Some(code);
    }
    None
}

fn is_unsupported_region(code: &str) -> bool {
    matches!(
        code,
        "CN" | "HK" | "MO" | "RU" | "BY" | "IR" | "KP" | "SY" | "CU"
    )
}

#[allow(clippy::too_many_lines)]
fn iso3_to_iso2(code: &str) -> Option<&'static str> {
    match code.trim().to_ascii_uppercase().as_str() {
        "AFG" => Some("AF"),
        "ALB" => Some("AL"),
        "DZA" => Some("DZ"),
        "AND" => Some("AD"),
        "AGO" => Some("AO"),
        "ARG" => Some("AR"),
        "ARM" => Some("AM"),
        "AUS" => Some("AU"),
        "AUT" => Some("AT"),
        "AZE" => Some("AZ"),
        "BHS" => Some("BS"),
        "BHR" => Some("BH"),
        "BGD" => Some("BD"),
        "BRB" => Some("BB"),
        "BLR" => Some("BY"),
        "BEL" => Some("BE"),
        "BLZ" => Some("BZ"),
        "BOL" => Some("BO"),
        "BIH" => Some("BA"),
        "BWA" => Some("BW"),
        "BRA" => Some("BR"),
        "BRN" => Some("BN"),
        "BGR" => Some("BG"),
        "KHM" => Some("KH"),
        "CMR" => Some("CM"),
        "CAN" => Some("CA"),
        "CHL" => Some("CL"),
        "CHN" => Some("CN"),
        "COL" => Some("CO"),
        "CRI" => Some("CR"),
        "HRV" => Some("HR"),
        "CUB" => Some("CU"),
        "CYP" => Some("CY"),
        "CZE" => Some("CZ"),
        "DNK" => Some("DK"),
        "DOM" => Some("DO"),
        "ECU" => Some("EC"),
        "EGY" => Some("EG"),
        "SLV" => Some("SV"),
        "EST" => Some("EE"),
        "ETH" => Some("ET"),
        "FJI" => Some("FJ"),
        "FIN" => Some("FI"),
        "FRA" => Some("FR"),
        "GEO" => Some("GE"),
        "DEU" => Some("DE"),
        "GHA" => Some("GH"),
        "GRC" => Some("GR"),
        "GTM" => Some("GT"),
        "HND" => Some("HN"),
        "HKG" => Some("HK"),
        "HUN" => Some("HU"),
        "ISL" => Some("IS"),
        "IND" => Some("IN"),
        "IDN" => Some("ID"),
        "IRN" => Some("IR"),
        "IRQ" => Some("IQ"),
        "IRL" => Some("IE"),
        "ISR" => Some("IL"),
        "ITA" => Some("IT"),
        "JAM" => Some("JM"),
        "JPN" => Some("JP"),
        "JOR" => Some("JO"),
        "KAZ" => Some("KZ"),
        "KEN" => Some("KE"),
        "PRK" => Some("KP"),
        "KOR" => Some("KR"),
        "KWT" => Some("KW"),
        "KGZ" => Some("KG"),
        "LAO" => Some("LA"),
        "LVA" => Some("LV"),
        "LBN" => Some("LB"),
        "LIE" => Some("LI"),
        "LTU" => Some("LT"),
        "LUX" => Some("LU"),
        "MAC" => Some("MO"),
        "MYS" => Some("MY"),
        "MDV" => Some("MV"),
        "MLT" => Some("MT"),
        "MEX" => Some("MX"),
        "MDA" => Some("MD"),
        "MCO" => Some("MC"),
        "MNG" => Some("MN"),
        "MNE" => Some("ME"),
        "MAR" => Some("MA"),
        "MMR" => Some("MM"),
        "NPL" => Some("NP"),
        "NLD" => Some("NL"),
        "NZL" => Some("NZ"),
        "NGA" => Some("NG"),
        "MKD" => Some("MK"),
        "NOR" => Some("NO"),
        "OMN" => Some("OM"),
        "PAK" => Some("PK"),
        "PAN" => Some("PA"),
        "PRY" => Some("PY"),
        "PER" => Some("PE"),
        "PHL" => Some("PH"),
        "POL" => Some("PL"),
        "PRT" => Some("PT"),
        "PRI" => Some("PR"),
        "QAT" => Some("QA"),
        "ROU" => Some("RO"),
        "RUS" => Some("RU"),
        "SAU" => Some("SA"),
        "SRB" => Some("RS"),
        "SGP" => Some("SG"),
        "SVK" => Some("SK"),
        "SVN" => Some("SI"),
        "ZAF" => Some("ZA"),
        "ESP" => Some("ES"),
        "LKA" => Some("LK"),
        "SWE" => Some("SE"),
        "CHE" => Some("CH"),
        "SYR" => Some("SY"),
        "TWN" => Some("TW"),
        "TJK" => Some("TJ"),
        "TZA" => Some("TZ"),
        "THA" => Some("TH"),
        "TUN" => Some("TN"),
        "TUR" => Some("TR"),
        "TKM" => Some("TM"),
        "UGA" => Some("UG"),
        "UKR" => Some("UA"),
        "ARE" => Some("AE"),
        "GBR" => Some("GB"),
        "USA" => Some("US"),
        "URY" => Some("UY"),
        "UZB" => Some("UZ"),
        "VEN" => Some("VE"),
        "VNM" => Some("VN"),
        "ZMB" => Some("ZM"),
        "ZWE" => Some("ZW"),
        _ => None,
    }
}
