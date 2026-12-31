//! End-to-end measurement tests for `ip.quality` with mock `HttpClient` and `NetClient`:
//! RIR registry and per-source GeoIP collection, cross-family API fallback, DNSBL listing +
//! refusal filtering, and port-25 SMTP outcomes.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bench_api::CancellationToken;
use bench_api::Context;
use bench_api::DnsAnswer;
use bench_api::HttpClient;
use bench_api::HttpError;
use bench_api::HttpFuture;
use bench_api::HttpRequest;
use bench_api::HttpResponse;
use bench_api::IpFamily;
use bench_api::NetClient;
use bench_api::NetError;
use bench_api::NetFuture;
use bench_api::Plugin;
use bench_api::Progress;
use bench_api::SmtpBanner;
use bench_api::Step;
use bench_api::Stop;
use bench_host::network::Address;
use bench_host::network::Family;
use bench_host::network::Network;
use bench_host::network::Reach;
use bench_host::profile::HostProfile;
use plugin_ip::quality::Failure;
use plugin_ip::quality::GeoIssue;
use plugin_ip::quality::MailStatus;
use plugin_ip::quality::Output;
use plugin_ip::quality::Quality;
use plugin_ip::quality::RiskFactor;
use plugin_ip::quality::UsageType;
use tokio::time::Instant;

struct MockHttp;

impl HttpClient for MockHttp {
    fn send<'a>(&'a self, req: &'a HttpRequest) -> HttpFuture<'a> {
        Box::pin(async move {
            // Simulate ProxyCheck lacking IPv6 AAAA so IPv6 query falls back to IPv4 transport.
            if req.family == IpFamily::Ipv6 && req.url.contains("/proxycheck/") {
                return Err(HttpError::NoAddress);
            }
            let is_v6_ip = req.url.contains("2001:db8::7");
            let body = if req.url.contains("/ipapi/") {
                let cc = if is_v6_ip { "SG" } else { "US" };
                format!(
                    concat!(
                        r#"{{"rir":"ARIN","is_proxy":false,"is_vpn":false,"is_tor":false,"#,
                        r#""is_datacenter":true,"is_abuser":false,"is_crawler":false,"#,
                        r#""location":{{"country_code":"{cc}"}},"#,
                        r#""company":{{"name":"Example Host","type":"hosting","#,
                        r#""abuser_score":"0.0020 (Low)"}},"#,
                        r#""asn":{{"asn":64500,"org":"Example Host","#,
                        r#""country":"US","type":"hosting"}}}}"#
                    ),
                    cc = cc
                )
            } else if req.url.contains("/ripestat-rir/") {
                concat!(
                    r#"{"status":"ok","data":{"located_resources":["#,
                    r#"{"resource":"198.51.100.0/24","location":"US"}]}}"#
                )
                .to_owned()
            } else if req.url.contains("/ripestat/") {
                r#"{"data":{"authorities":["arin"],"records":[[{"key":"country","value":"US"}]]}}"#
                    .to_owned()
            } else if req.url.contains("/scamalytics/") {
                r#"<pre>{"score":"8","risk":"low"}</pre>"#.to_owned()
            } else if req.url.contains("/proxycheck/") {
                let cc = if is_v6_ip { "SG" } else { "US" };
                format!(
                    concat!(
                        r#"{{"status":"ok","target":{{"asn":"AS64500","#,
                        r#""isocode":"{cc}","proxy":"no","type":"Hosting","risk":10}}}}"#
                    ),
                    cc = cc
                )
            } else if req.url.contains("/greynoise/") {
                return Ok(HttpResponse {
                    status: 404,
                    final_url: req.url.clone(),
                    headers: Vec::new(),
                    body: b"{}".to_vec(),
                });
            } else if req.url.contains("/shodan/") {
                r#"{"ports":[22,443],"tags":["cloud"],"vulns":[],"hostnames":["node.example"]}"#
                    .to_owned()
            } else if req.url.contains("/ipinfo/") {
                let cc = if is_v6_ip { "SG" } else { "US" };
                format!(
                    r#"{{"country":"{cc}","org":"AS64500 Example Host","hostname":"ptr.example"}}"#
                )
            } else if req.url.contains("/cloudflare/") {
                let (ip_str, cc) = if is_v6_ip {
                    ("2001:db8::7", "SG")
                } else {
                    ("198.51.100.7", "US")
                };
                format!("ip={ip_str}\nloc={cc}\n")
            } else if req.url.contains("/dbip/") {
                let cc = if is_v6_ip { "SG" } else { "US" };
                format!(r#"{{"countryCode":"{cc}"}}"#)
            } else {
                let cc = if is_v6_ip { "SG" } else { "US" };
                format!(
                    concat!(
                        r#"{{"success":true,"country_code":"{cc}","#,
                        r#""connection":{{"asn":64500,"org":"Example Host"}}}}"#
                    ),
                    cc = cc
                )
            };
            Ok(HttpResponse {
                status: 200,
                final_url: req.url.clone(),
                headers: Vec::new(),
                body: body.into_bytes(),
            })
        })
    }
}

struct MockNet;

impl NetClient for MockNet {
    fn dns_a<'a>(
        &'a self,
        qname: &'a str,
        _server: Option<SocketAddr>,
        _timeout: Duration,
    ) -> NetFuture<'a, DnsAnswer> {
        Box::pin(async move {
            if qname.ends_with("zen.spamhaus.org") {
                Ok(DnsAnswer::Addresses(vec![Ipv4Addr::new(
                    127, 255, 255, 254,
                )]))
            } else if qname.ends_with("bl.spamcop.net") {
                Ok(DnsAnswer::Addresses(vec![Ipv4Addr::new(127, 0, 0, 2)]))
            } else {
                Ok(DnsAnswer::NotFound)
            }
        })
    }

    fn smtp_banner<'a>(
        &'a self,
        family: IpFamily,
        host: &'a str,
        _port: u16,
        _timeout: Duration,
    ) -> NetFuture<'a, SmtpBanner> {
        Box::pin(async move {
            if family == IpFamily::Ipv6 {
                return Err(NetError::TimedOut);
            }
            if host.contains("icloud") {
                Ok(SmtpBanner { code: 554 })
            } else {
                Ok(SmtpBanner { code: 220 })
            }
        })
    }
}

fn dual_stack_host() -> HostProfile {
    HostProfile {
        network: Network {
            ipv4: Family {
                targets: vec![("1.1.1.1:443".parse().expect("v4"), Reach::Connected)],
                address: Address::Found {
                    address: "198.51.100.7".parse().expect("ip4"),
                    source: "Cloudflare",
                },
            },
            ipv6: Family {
                targets: vec![(
                    "[2606:4700:4700::1111]:443".parse().expect("v6"),
                    Reach::Connected,
                )],
                address: Address::Found {
                    address: "2001:db8::7".parse().expect("ip6"),
                    source: "Cloudflare",
                },
            },
        },
        ..HostProfile::default()
    }
}

fn make_ctx(host: HostProfile) -> (Context<Output>, bench_api::Channels<Output>) {
    let cancel = CancellationToken::new();
    let (ctx, channels) = Context::new(
        Arc::new(host),
        Arc::new(BTreeMap::new()),
        Arc::new(BTreeMap::new()),
        Instant::now() + Duration::from_secs(60),
        PathBuf::from("/run/work"),
        cancel,
    );
    (
        ctx.with_http(Arc::new(MockHttp))
            .with_net(Arc::new(MockNet)),
        channels,
    )
}

#[tokio::test]
async fn quality_evaluates_registry_geolocation_dnsbl_and_mail_across_both_families() {
    let (ctx, mut channels) = make_ctx(dual_stack_host());
    let plugin = Quality {
        dnsbl: true,
        mail: true,
        base_url: Some("http://127.0.0.1:18081".to_owned()),
        dns_server: None,
        smtp_server: None,
    };
    let out = plugin.run(&ctx).await.expect("quality succeeds");

    let v4 = out.ipv4.expect("ipv4 report");
    assert_eq!(v4.asn, Some(64500));
    assert_eq!(v4.rir.as_deref(), Some("ARIN"));
    assert_eq!(v4.registered_country.as_deref(), Some("US"));
    assert_eq!(v4.geolocation.len(), 5);
    assert!(
        v4.geolocation
            .iter()
            .all(|g| g.country.as_deref() == Some("US") && g.issue.is_none())
    );
    assert_eq!(v4.usage, Some(UsageType::Hosting));
    let dc = v4
        .factors
        .iter()
        .find(|f| f.factor == RiskFactor::Datacenter)
        .expect("dc factor");
    assert_eq!(dc.flagged_by, ["ProxyCheck", "ipapi.is", "Shodan"]);

    let v4_dns = v4.dnsbl.expect("v4 dnsbl");
    assert_eq!(v4_dns.listed, ["SpamCop"]);
    assert_eq!(
        v4_dns.refused, 1,
        "Spamhaus 127.255.255.254 counted as refused"
    );
    assert_eq!(v4_dns.checked, 23);

    assert_eq!(v4.mail[0].status, MailStatus::Deliverable(220));
    assert_eq!(v4.mail[3].status, MailStatus::Rejected(554));

    let v6 = out.ipv6.expect("ipv6 report");
    assert_eq!(v6.geolocation.len(), 5, "5 independent GeoIP sources");
    assert!(
        v6.geolocation
            .iter()
            .all(|g| g.country.as_deref() == Some("SG") && g.issue.is_none())
    );
    let v6_dc = v6
        .factors
        .iter()
        .find(|f| f.factor == RiskFactor::Datacenter)
        .expect("v6 dc factor");
    assert_eq!(v6_dc.flagged_by, ["ProxyCheck", "ipapi.is", "Shodan"]);
    assert_eq!(v6.rir.as_deref(), Some("ARIN"));
    assert_eq!(v6.registered_country.as_deref(), Some("US"));
    assert!(v6.mail.iter().all(|m| m.status == MailStatus::Blocked));

    let mut steps = Vec::new();
    while let Ok(Progress::Step(step)) = channels.progress.try_recv() {
        steps.push(step);
    }
    assert_eq!(
        steps,
        [
            Step::IpQuality {
                stage: "intelligence",
                ipv6: false
            },
            Step::IpQuality {
                stage: "dnsbl",
                ipv6: false
            },
            Step::IpQuality {
                stage: "mail",
                ipv6: false
            },
            Step::IpQuality {
                stage: "intelligence",
                ipv6: true
            },
            Step::IpQuality {
                stage: "dnsbl",
                ipv6: true
            },
            Step::IpQuality {
                stage: "mail",
                ipv6: true
            },
        ]
    );
}

#[tokio::test]
async fn quality_skips_when_offline_or_without_public_address_and_rejects_bad_endpoints() {
    let (offline_ctx, _) = make_ctx(HostProfile::default());
    assert_eq!(
        Quality::default().run(&offline_ctx).await,
        Err(Stop::Skipped(Failure::NoFamily))
    );

    let no_addr_host = HostProfile {
        network: Network {
            ipv4: Family {
                targets: vec![("1.1.1.1:443".parse().expect("v4"), Reach::Connected)],
                address: Address::NotAsked,
            },
            ipv6: Family::default(),
        },
        ..HostProfile::default()
    };
    let (no_addr_ctx, _) = make_ctx(no_addr_host);
    assert_eq!(
        Quality::default().run(&no_addr_ctx).await,
        Err(Stop::Skipped(Failure::NoPublicAddress))
    );

    let (ctx, _) = make_ctx(dual_stack_host());
    let bad = Quality {
        dns_server: Some("8.8.8.8:53".to_owned()),
        ..Quality::default()
    };
    assert_eq!(
        bad.run(&ctx).await,
        Err(Stop::Failed(Failure::InvalidEndpoint(
            "8.8.8.8:53".to_owned()
        )))
    );

    let addr: std::net::IpAddr = "198.51.100.7".parse().expect("ip");
    let outcomes = [
        (
            plugin_ip::quality::providers::ripestat::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                org: Some("Parent Registry Block".to_owned()),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::ipinfo::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                asn: Some(64500),
                org: Some("Downstream ISP".to_owned()),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::ipapi::SPEC,
            Err(plugin_ip::quality::parse::ProviderFailure::Unexpected(
                "query failed for 198.51.100.7".to_owned(),
            )),
        ),
    ];
    let agg = plugin_ip::quality::measure::aggregate(addr, &outcomes, None, Vec::new());
    assert_eq!(agg.asn, Some(64500));
    assert_eq!(agg.org.as_deref(), Some("Downstream ISP"));
    assert_eq!(agg.notes[0].1, "query failed for 198.51.*.*");

    // Verify dual-ISP detection and per-source geolocation preservation (no consensus filtering):
    // ipinfo reports US / San Jose while ipapi reports HK / Hong Kong; both appear verbatim.
    let dual_isp_outcomes = [
        (
            plugin_ip::quality::providers::ipinfo::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                geo_country: Some("US".to_owned()),
                city: Some("San Jose".to_owned()),
                region: Some("California".to_owned()),
                timezone: Some("America/Los_Angeles".to_owned()),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::ipapi::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                geo_country: Some("HK".to_owned()),
                city: Some("Hong Kong".to_owned()),
                region: Some("Central and Western".to_owned()),
                timezone: Some("Asia/Hong_Kong".to_owned()),
                asn_usage: Some(UsageType::Residential),
                company_usage: Some(UsageType::Residential),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::dbip::SPEC,
            Err(plugin_ip::quality::parse::ProviderFailure::RateLimited),
        ),
    ];
    let dual_agg =
        plugin_ip::quality::measure::aggregate(addr, &dual_isp_outcomes, None, Vec::new());
    assert_eq!(dual_agg.geolocation.len(), 3);
    assert_eq!(dual_agg.geolocation[0].source, "IPinfo");
    assert_eq!(dual_agg.geolocation[0].country.as_deref(), Some("US"));
    assert_eq!(dual_agg.geolocation[0].city.as_deref(), Some("San Jose"));
    assert_eq!(dual_agg.geolocation[1].source, "DB-IP");
    assert_eq!(dual_agg.geolocation[1].issue, Some(GeoIssue::RateLimited));
    assert_eq!(dual_agg.geolocation[2].source, "ipapi.is");
    assert_eq!(dual_agg.geolocation[2].country.as_deref(), Some("HK"));
    assert_eq!(dual_agg.geolocation[2].city.as_deref(), Some("Hong Kong"));
    assert_eq!(dual_agg.asn_usage, Some(UsageType::Residential));
    assert_eq!(dual_agg.company_usage, Some(UsageType::Residential));
    assert_eq!(dual_agg.dual_isp, Some(true));
}

struct BroadcastSubAssignedHttp;

impl HttpClient for BroadcastSubAssignedHttp {
    fn send<'a>(&'a self, req: &'a HttpRequest) -> HttpFuture<'a> {
        Box::pin(async move {
            let is_v6 = req.url.contains("2001:db8::7");
            let body = if req.url.contains("/ripestat-rir/") {
                if is_v6 {
                    concat!(
                        r#"{"status":"ok","data":{"located_resources":[{"#,
                        r#""resource":"2001:db8::/29","location":"DE"}]}}"#
                    )
                    .to_owned()
                } else {
                    concat!(
                        r#"{"status":"ok","data":{"located_resources":[{"#,
                        r#""resource":"198.51.100.0/22","location":"DE"}]}}"#
                    )
                    .to_owned()
                }
            } else if req.url.contains("/ripestat/") {
                if is_v6 {
                    concat!(
                        r#"{"status":"ok","data":{"authorities":["ripe"],"records":[["#,
                        r#"{"key":"inet6num","value":"2001:db8::/32"},"#,
                        r#"{"key":"netname","value":"DE-EXAMPLE-V6"},"#,
                        r#"{"key":"country","value":"SE"},"#,
                        r#"{"key":"status","value":"ASSIGNED"}]]}}"#
                    )
                    .to_owned()
                } else {
                    concat!(
                        r#"{"status":"ok","data":{"authorities":["ripe"],"records":[["#,
                        r#"{"key":"inetnum","value":"198.51.100.0/24"},"#,
                        r#"{"key":"netname","value":"DE-EXAMPLE-V4"},"#,
                        r#"{"key":"country","value":"SE"},"#,
                        r#"{"key":"status","value":"ASSIGNED PA"}]]}}"#
                    )
                    .to_owned()
                }
            } else if req.url.contains("/ipapi/") {
                concat!(
                    r#"{"ip":"198.51.100.7","is_bogon":false,"#,
                    r#""company":"Example LIR GmbH","asn":"AS64510 Example LIR GmbH","#,
                    r#""city":"Stockholm","region":"Stockholm","country":"Sweden","#,
                    r#""timezone":"Europe/Berlin","docs":"https://ipapi.is/free-tier.html"}"#
                )
                .to_owned()
            } else if req.url.contains("/scamalytics/") {
                r#"<pre>{"score":"0","risk":"low"}</pre>"#.to_owned()
            } else if req.url.contains("/proxycheck/") {
                concat!(
                    r#"{"status":"ok","target":{"asn":"AS64510","isocode":"SE","#,
                    r#""proxy":"yes","type":"VPN","risk":66}}"#
                )
                .to_owned()
            } else if req.url.contains("/greynoise/") {
                return Ok(HttpResponse {
                    status: 404,
                    final_url: req.url.clone(),
                    headers: Vec::new(),
                    body: b"{}".to_vec(),
                });
            } else if req.url.contains("/shodan/") {
                r#"{"ports":[22],"tags":[],"vulns":[]}"#.to_owned()
            } else if req.url.contains("/ipinfo/") {
                concat!(
                    r#"{"country":"SE","city":"Stockholm","region":"Stockholm","#,
                    r#""timezone":"Europe/Stockholm","org":"AS64510 Example LIR GmbH"}"#
                )
                .to_owned()
            } else if req.url.contains("/cloudflare/") {
                let ip_str = if is_v6 { "2001:db8::7" } else { "198.51.100.7" };
                format!("ip={ip_str}\nloc=SE\n")
            } else if req.url.contains("/dbip/") {
                r#"{"countryCode":"SE","city":"Stockholm","stateProv":"Stockholm"}"#.to_owned()
            } else {
                concat!(
                    r#"{"success":true,"country_code":"SE","city":"Stockholm","#,
                    r#""region":"Stockholm County","timezone":{"id":"Europe/Stockholm"},"#,
                    r#""connection":{"asn":64510,"org":"Example LIR GmbH"}}"#
                )
                .to_owned()
            };
            Ok(HttpResponse {
                status: 200,
                final_url: req.url.clone(),
                headers: Vec::new(),
                body: body.into_bytes(),
            })
        })
    }
}

#[tokio::test]
async fn lir_sub_assigned_whois_country_keeps_top_level_rir_allocation_country() {
    let cancel = CancellationToken::new();
    let (ctx, _channels) = Context::new(
        Arc::new(dual_stack_host()),
        Arc::new(BTreeMap::new()),
        Arc::new(BTreeMap::new()),
        Instant::now() + Duration::from_secs(60),
        PathBuf::from("/run/work"),
        cancel,
    );
    let ctx = ctx
        .with_http(Arc::new(BroadcastSubAssignedHttp))
        .with_net(Arc::new(MockNet));
    let plugin = Quality {
        dnsbl: false,
        mail: false,
        base_url: Some("http://127.0.0.1:18081".to_owned()),
        dns_server: None,
        smtp_server: None,
    };
    let out = plugin.run(&ctx).await.expect("quality succeeds");

    let v4 = out.ipv4.expect("ipv4 report");
    assert_eq!(v4.rir.as_deref(), Some("RIPE"));
    assert_eq!(v4.registered_country.as_deref(), Some("DE"));
    assert_eq!(v4.geolocation.len(), 5);
    assert!(
        v4.geolocation
            .iter()
            .all(|g| g.country.as_deref() == Some("SE"))
    );

    let v6 = out.ipv6.expect("ipv6 report");
    assert_eq!(v6.rir.as_deref(), Some("RIPE"));
    assert_eq!(v6.registered_country.as_deref(), Some("DE"));
    assert_eq!(v6.geolocation.len(), 5);
    assert!(
        v6.geolocation
            .iter()
            .all(|g| g.country.as_deref() == Some("SE"))
    );
}

#[test]
fn geolocation_lists_five_independent_sources_in_order_and_excludes_proxycheck() {
    let addr: std::net::IpAddr = "2001:db8::10".parse().expect("v6");
    let outcomes = [
        (
            plugin_ip::quality::providers::proxycheck::SPEC,
            Ok(
                plugin_ip::quality::providers::proxycheck::parse(&HttpResponse {
                    status: 200,
                    final_url: "https://proxycheck.example/v2/2001:db8::10".to_owned(),
                    headers: Vec::new(),
                    body: concat!(
                        r#"{"status":"ok","2001:db8::10":{"asn":"AS64512","#,
                        r#""isocode":"GB","city":"London (Kings Cross)","#,
                        r#""proxy":"no","type":"Business","risk":0}}"#
                    )
                    .as_bytes()
                    .to_vec(),
                })
                .expect("proxycheck"),
            ),
        ),
        (
            plugin_ip::quality::providers::ipapi::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                geo_country: Some("GB".to_owned()),
                city: Some("London".to_owned()),
                region: Some("England".to_owned()),
                timezone: Some("Europe/London".to_owned()),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::dbip::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                geo_country: Some("GB".to_owned()),
                city: Some("London (Kings Cross)".to_owned()),
                region: Some("England".to_owned()),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::ipinfo::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                geo_country: Some("DE".to_owned()),
                city: Some("Frankfurt am Main".to_owned()),
                region: Some("Hesse".to_owned()),
                timezone: Some("Europe/Berlin".to_owned()),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::cloudflare::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                geo_country: Some("DE".to_owned()),
                ..Default::default()
            }),
        ),
        (
            plugin_ip::quality::providers::ipwhois::SPEC,
            Ok(plugin_ip::quality::parse::ProviderData {
                geo_country: Some("DE".to_owned()),
                city: Some("Berlin".to_owned()),
                region: Some("Land Berlin".to_owned()),
                timezone: Some("Europe/Berlin".to_owned()),
                ..Default::default()
            }),
        ),
    ];
    let rep = plugin_ip::quality::measure::aggregate(addr, &outcomes, None, Vec::new());
    let names: Vec<&str> = rep.geolocation.iter().map(|g| g.source).collect();
    assert_eq!(
        names,
        ["IPinfo", "Cloudflare", "IPWHOIS", "DB-IP", "ipapi.is"]
    );
    assert_eq!(rep.geolocation[0].country.as_deref(), Some("DE"));
    assert_eq!(
        rep.geolocation[0].city.as_deref(),
        Some("Frankfurt am Main")
    );
    assert_eq!(rep.geolocation[1].country.as_deref(), Some("DE"));
    assert_eq!(rep.geolocation[2].country.as_deref(), Some("DE"));
    assert_eq!(rep.geolocation[3].country.as_deref(), Some("GB"));
    assert_eq!(rep.geolocation[4].country.as_deref(), Some("GB"));
}

#[test]
fn flat_unauthenticated_ipapi_derives_company_usage_and_dual_isp_from_multi_source_signals() {
    let addr: std::net::IpAddr = "198.51.100.42".parse().expect("v4");

    // 1. Dual-ISP residential broadband: flat ipapi.is (no asn.type / company.type), IPWHOIS
    //    `connection.type = isp`, Scamalytics `Connection type = fttx` (`Server = No`).
    let dual_res = plugin_ip::quality::measure::aggregate(
        addr,
        &[
            (
                plugin_ip::quality::providers::ipapi::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    asn: Some(3462),
                    org: Some("Example Fiber ISP".to_owned()),
                    ..Default::default()
                }),
            ),
            (
                plugin_ip::quality::providers::ipwhois::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    asn: Some(3462),
                    asn_usage: Some(UsageType::Residential),
                    ..Default::default()
                }),
            ),
            (
                plugin_ip::quality::providers::scamalytics::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    company_usage: Some(UsageType::Residential),
                    flags: vec![(RiskFactor::Datacenter, false)],
                    ..Default::default()
                }),
            ),
        ],
        None,
        Vec::new(),
    );
    assert_eq!(dual_res.asn_usage, Some(UsageType::Residential));
    assert_eq!(dual_res.company_usage, Some(UsageType::Residential));
    assert_eq!(dual_res.dual_isp, Some(true));

    // 2. Single-ISP VPS block hosted inside an ISP ASN: IPWHOIS reports `isp`, while Scamalytics
    //    identifies the IP block as `Server: Yes` (`Hosting`) -> `dual_isp == Some(false)`.
    let single_isp_vps = plugin_ip::quality::measure::aggregate(
        addr,
        &[
            (
                plugin_ip::quality::providers::ipwhois::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    asn: Some(22423),
                    asn_usage: Some(UsageType::Residential),
                    ..Default::default()
                }),
            ),
            (
                plugin_ip::quality::providers::scamalytics::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    company_usage: Some(UsageType::Hosting),
                    flags: vec![(RiskFactor::Datacenter, true)],
                    ..Default::default()
                }),
            ),
        ],
        None,
        Vec::new(),
    );
    assert_eq!(single_isp_vps.asn_usage, Some(UsageType::Residential));
    assert_eq!(single_isp_vps.company_usage, Some(UsageType::Hosting));
    assert_eq!(single_isp_vps.dual_isp, Some(false));

    // 3. European residential ISP where Scamalytics has `Connection type: n/a` but explicitly
    //    verifies `Datacenter: No` -> corroborated with IPWHOIS `isp`.
    let corroborated_res = plugin_ip::quality::measure::aggregate(
        addr,
        &[
            (
                plugin_ip::quality::providers::ipwhois::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    asn: Some(2856),
                    asn_usage: Some(UsageType::Residential),
                    ..Default::default()
                }),
            ),
            (
                plugin_ip::quality::providers::scamalytics::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    company_usage: None,
                    flags: vec![(RiskFactor::Datacenter, false)],
                    ..Default::default()
                }),
            ),
        ],
        None,
        Vec::new(),
    );
    assert_eq!(corroborated_res.asn_usage, Some(UsageType::Residential));
    assert_eq!(corroborated_res.company_usage, Some(UsageType::Residential));
    assert_eq!(corroborated_res.dual_isp, Some(true));

    // 4. Mobile carrier: ProxyCheck's specific `Wireless` (`Mobile`) refines IPWHOIS's coarse
    //    `isp` (`Residential`).
    let mobile = plugin_ip::quality::measure::aggregate(
        addr,
        &[
            (
                plugin_ip::quality::providers::ipwhois::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    asn_usage: Some(UsageType::Residential),
                    ..Default::default()
                }),
            ),
            (
                plugin_ip::quality::providers::proxycheck::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    asn_usage: Some(UsageType::Mobile),
                    ..Default::default()
                }),
            ),
            (
                plugin_ip::quality::providers::scamalytics::SPEC,
                Ok(plugin_ip::quality::parse::ProviderData {
                    company_usage: Some(UsageType::Mobile),
                    ..Default::default()
                }),
            ),
        ],
        None,
        Vec::new(),
    );
    assert_eq!(mobile.asn_usage, Some(UsageType::Mobile));
    assert_eq!(mobile.company_usage, Some(UsageType::Mobile));
    assert_eq!(mobile.dual_isp, Some(false));
}
