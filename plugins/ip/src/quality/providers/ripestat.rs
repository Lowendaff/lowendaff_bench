//! RIPEstat official RIR registration probe across ARIN, RIPE, APNIC, LACNIC and AFRINIC:
//! queries `rir-stats-country` (official RIR `delegated` allocation records) for the authoritative
//! registration country alongside `whois` for the RIR authority, organization and origin ASN.

use std::net::IpAddr;
use std::time::Duration;

use bench_api::Context;
use bench_api::HttpRequest;
use bench_api::HttpResponse;
use bench_api::IpFamily;
use serde_json::Value;

use super::super::parse;
use super::super::parse::ProviderData;
use super::super::parse::ProviderFailure;
use super::super::result::Output;
use super::ProbeFuture;
use super::Provider;

/// Provider specification for RIPEstat RIR registration intelligence.
pub const SPEC: Provider = Provider {
    id: "ripestat",
    name: "RIPEstat",
    has_score: false,
    probe,
};

/// Endpoint identifier under `base_url` for RIPEstat's official RIR `delegated` country lookup.
const RIR_STATS_ID: &str = "ripestat-rir";

/// Per-attempt timeout for RIPEstat (`rir-stats-country` cold cache can take 10-15 s on first hit,
/// then responds from cache in milliseconds on retry).
const RIPESTAT_TIMEOUT: Duration = Duration::from_secs(20);

/// Probes RIPEstat's `rir-stats-country` and `whois` endpoints concurrently for `ip`, retrying
/// once on [`ProviderFailure::TimedOut`] after a cold-cache miss warms RIPEstat's cache.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    ip: IpAddr,
    primary: IpFamily,
    fallback: Option<IpFamily>,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let rir_real =
            format!("https://stat.ripe.net/data/rir-stats-country/data.json?resource={ip}");
        let rir_url = parse::endpoint(base_url, RIR_STATS_ID, ip, &rir_real);
        let whois_real = format!("https://stat.ripe.net/data/whois/data.json?resource={ip}");
        let whois_url = parse::endpoint(base_url, SPEC.id, ip, &whois_real);

        let (rir_res, whois_res) = tokio::join!(
            fetch_with_retry(ctx, primary, fallback, &rir_url),
            fetch_with_retry(ctx, primary, fallback, &whois_url),
        );

        let rir_cc = rir_res.and_then(|res| parse_rir_country(&res));
        let whois_data = whois_res.and_then(|res| parse(&res));
        combine(whois_data, rir_cc)
    })
}

async fn fetch_with_retry(
    ctx: &Context<Output>,
    primary: IpFamily,
    fallback: Option<IpFamily>,
    url: &str,
) -> Result<HttpResponse, ProviderFailure> {
    let build =
        |fam: IpFamily| HttpRequest::get(fam, url.to_owned()).with_timeout(RIPESTAT_TIMEOUT);
    match parse::send_for_ip(ctx, primary, fallback, build).await {
        Err(ProviderFailure::TimedOut) if !ctx.cancel_token().is_cancelled() => {
            parse::send_for_ip(ctx, primary, fallback, build).await
        }
        other => other,
    }
}

/// Combines `whois` metadata with the authoritative RIR `delegated` country from
/// `rir-stats-country`.
pub fn combine(
    whois: Result<ProviderData, ProviderFailure>,
    rir_country: Result<Option<String>, ProviderFailure>,
) -> Result<ProviderData, ProviderFailure> {
    match whois {
        Ok(mut data) => {
            if let Ok(Some(cc)) = rir_country {
                data.registered_country = Some(cc);
            }
            Ok(data)
        }
        Err(err) => {
            if let Ok(Some(cc)) = rir_country {
                Ok(ProviderData {
                    registered_country: Some(cc),
                    ..ProviderData::default()
                })
            } else {
                Err(err)
            }
        }
    }
}

/// Parses RIPEstat's `rir-stats-country/data.json` response, returning the most-specific official
/// RIR `delegated` allocation country code when present.
pub fn parse_rir_country(response: &HttpResponse) -> Result<Option<String>, ProviderFailure> {
    let data = extract_data_object(response)?;
    let Some(resources) = data.get("located_resources").and_then(Value::as_array) else {
        return Err(ProviderFailure::Unexpected(
            "missing located_resources".to_owned(),
        ));
    };

    let mut best: Option<((bool, u8), String)> = None;
    for entry in resources {
        let Some(cc) = entry
            .get("location")
            .and_then(Value::as_str)
            .and_then(parse::country_code)
        else {
            continue;
        };
        let rank = entry
            .get("resource")
            .and_then(Value::as_str)
            .map_or((false, 0), prefix_rank);
        if best.as_ref().is_none_or(|(prev_rank, _)| rank > *prev_rank) {
            best = Some((rank, cc));
        }
    }
    Ok(best.map(|(_, cc)| cc))
}

fn prefix_rank(resource: &str) -> (bool, u8) {
    if let Some((_, len_str)) = resource.trim().rsplit_once('/')
        && let Ok(prefix_len) = len_str.trim().parse::<u8>()
    {
        return (true, prefix_len);
    }
    (false, 0)
}

/// Parses RIPEstat's `whois/data.json` response, ignoring customer/LIR sub-assignment `country`
/// attributes (such as `ASSIGNED PA` or IPv6 `ASSIGNED`) that operators edit to push GeoIP.
pub fn parse(response: &HttpResponse) -> Result<ProviderData, ProviderFailure> {
    let data = extract_data_object(response)?;

    let rir = data
        .get("authorities")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .find_map(parse::rir_name)
        });

    let mut registered_country = None;
    let mut org = None;
    let mut asn = None;

    if let Some(groups) = data.get("records").and_then(Value::as_array) {
        for group in groups {
            let Some(attrs) = group.as_array() else {
                continue;
            };
            let sub_assigned = is_sub_assigned_record(attrs);
            for attr in attrs {
                let key = attr
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let Some(raw) = attr.get("value").and_then(Value::as_str) else {
                    continue;
                };
                if key == "country" && !sub_assigned && registered_country.is_none() {
                    registered_country = parse::country_code(raw);
                } else if matches!(key.as_str(), "orgname" | "org-name" | "netname" | "owner")
                    && org.is_none()
                {
                    org = parse::clean_text(raw);
                } else if key == "origin" && asn.is_none() {
                    asn = parse::parse_asn(raw);
                }
            }
        }
    }

    if asn.is_none()
        && let Some(irr_groups) = data.get("irr_records").and_then(Value::as_array)
    {
        'irr: for group in irr_groups {
            let Some(attrs) = group.as_array() else {
                continue;
            };
            for attr in attrs {
                if attr
                    .get("key")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.eq_ignore_ascii_case("origin"))
                    && let Some(raw) = attr.get("value").and_then(Value::as_str)
                    && let Some(parsed) = parse::parse_asn(raw)
                {
                    asn = Some(parsed);
                    break 'irr;
                }
            }
        }
    }

    Ok(ProviderData {
        asn,
        org,
        rir,
        registered_country,
        ..ProviderData::default()
    })
}

fn extract_data_object(response: &HttpResponse) -> Result<Value, ProviderFailure> {
    if let Some(early) = parse::gate(response) {
        return Err(early);
    }
    if response.status != 200 {
        return Err(ProviderFailure::Unexpected(format!(
            "HTTP {}",
            response.status
        )));
    }
    let Some(val) = parse::json(response) else {
        return Err(ProviderFailure::Unexpected("invalid JSON".to_owned()));
    };
    if let Some(status) = val.get("status").and_then(Value::as_str)
        && !status.eq_ignore_ascii_case("ok")
    {
        return Err(ProviderFailure::Unexpected(format!("status {status}")));
    }
    val.get("data")
        .filter(|d| d.is_object())
        .cloned()
        .ok_or_else(|| ProviderFailure::Unexpected("missing data object".to_owned()))
}

fn is_sub_assigned_record(attrs: &[Value]) -> bool {
    let mut is_inet6num = false;
    let mut status_upper = None;
    for attr in attrs {
        let Some(key) = attr.get("key").and_then(Value::as_str) else {
            continue;
        };
        if key.eq_ignore_ascii_case("inet6num") {
            is_inet6num = true;
        } else if (key.eq_ignore_ascii_case("status") || key.eq_ignore_ascii_case("nettype"))
            && status_upper.is_none()
            && let Some(val) = attr.get("value").and_then(Value::as_str)
        {
            status_upper = Some(val.trim().to_ascii_uppercase());
        }
    }
    let Some(st) = status_upper else {
        return false;
    };
    matches!(
        st.as_str(),
        "ASSIGNED PA"
            | "SUB-ALLOCATED PA"
            | "LIR-PARTITIONED PA"
            | "ALLOCATED-BY-LIR"
            | "AGGREGATED-BY-LIR"
            | "ALLOCATED NON-PORTABLE"
            | "ASSIGNED NON-PORTABLE"
            | "REASSIGNED"
            | "REALLOCATED"
            | "SUB-ALLOCATED"
    ) || (is_inet6num && st == "ASSIGNED")
}
