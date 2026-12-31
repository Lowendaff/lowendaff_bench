//! Rakuten TV market probe.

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

/// Platform specification for Rakuten TV.
pub const SPEC: Platform = Platform {
    id: "rakuten-tv",
    name: "Rakuten TV",
    probe,
};

/// Probes Rakuten TV over `family`.
pub fn probe<'a>(
    ctx: &'a Context<Output>,
    family: IpFamily,
    base_url: Option<&'a str>,
) -> ProbeFuture<'a> {
    Box::pin(async move {
        let url = |real: &str| parse::endpoint(base_url, SPEC.id, "check", real);
        let req = HttpRequest::post(
            family,
            url(concat!(
                "https://gizmo.rakuten.tv/v3/me/start?device_identifier=web",
                "&device_stream_audio_quality=2.0&device_stream_hdr_type=NONE",
                "&device_stream_video_quality=FHD"
            )),
            concat!(
                r#"{"device_identifier":"web","device_metadata":{"app_version":"v5.5.22","#,
                r#""audio_quality":"2.0","brand":"chrome","firmware":"XX.XX.XX","hdr":false,"#,
                r#""model":"GENERIC","os":"Android OS","sdk":"112.0.0","#,
                r#""serial_number":"not implemented","trusted_uid":false,"#,
                r#""uid":"00000000-0000-4000-8000-000000000000","video_quality":"FHD","#,
                r#""year":1970},"ifa_id":"00000000-0000-4000-8000-000000000000"}"#
            )
            .as_bytes()
            .to_vec(),
        )
        .with_header("content-type", "application/json");
        match parse::send(ctx, req).await {
            Ok(res) => parse(&res),
            Err(verdict) => verdict,
        }
    })
}

/// Parses Rakuten TV's HTTP response into a [`Verdict`].
#[must_use]
pub fn parse(response: &HttpResponse) -> Verdict {
    if let Some(early) = parse::gate(response) {
        return early;
    }
    let lower_body = response.text().to_ascii_lowercase();
    if lower_body.contains("forbidden_vpn") {
        return Verdict::No {
            restriction: Some(Restriction::ProxyDetected),
        };
    }
    if response.status == 406 {
        return Verdict::BlockedWaf;
    }
    if matches!(response.status, 403 | 451) {
        return Verdict::no();
    }
    if let Some(val) = parse::json(response) {
        let has_errors = match val.get("errors") {
            None | Some(serde_json::Value::Null | serde_json::Value::Bool(false)) => false,
            Some(serde_json::Value::Array(items)) => !items.is_empty(),
            Some(serde_json::Value::Object(map)) => !map.is_empty(),
            Some(serde_json::Value::String(text)) => !text.trim().is_empty(),
            Some(_) => true,
        };
        if has_errors {
            let geo_err = response.status == 200
                || lower_body.contains("forbidden")
                || lower_body.contains("market")
                || lower_body.contains("country")
                || lower_body.contains("geo")
                || lower_body.contains("not_available")
                || lower_body.contains("unavailable");
            return if geo_err {
                Verdict::no()
            } else {
                Verdict::Unexpected(format!("HTTP {}", response.status))
            };
        }
        let market = [
            "/data/market_code",
            "/data/iso3166_code",
            "/market_code",
            "/iso3166_code",
        ]
        .into_iter()
        .find_map(|ptr| {
            val.pointer(ptr)
                .and_then(serde_json::Value::as_str)
                .and_then(parse::country_code)
        });
        let has_data = val
            .get("data")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|map| !map.is_empty());
        if (200..300).contains(&response.status) && (market.is_some() || has_data) {
            return Verdict::Yes { region: market };
        }
    }
    Verdict::Unexpected(format!("HTTP {}", response.status))
}
