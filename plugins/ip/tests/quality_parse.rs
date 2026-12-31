//! Per-provider parser tests across all ten intelligence and GeoIP modules, DNSBL reverse
//! formatting and RFC 5782 open-resolver filtering, and SMTP banner classification.

use std::net::IpAddr;
use std::net::Ipv4Addr;

use bench_api::DnsAnswer;
use bench_api::HttpResponse;
use bench_api::NetError;
use bench_api::SmtpBanner;
use plugin_ip::quality::GreyNoiseClass;
use plugin_ip::quality::MailStatus;
use plugin_ip::quality::RiskFactor;
use plugin_ip::quality::RiskLevel;
use plugin_ip::quality::ScoreVerdict;
use plugin_ip::quality::UsageType;
use plugin_ip::quality::country;
use plugin_ip::quality::dnsbl;
use plugin_ip::quality::dnsbl::ZoneVerdict;
use plugin_ip::quality::mail;
use plugin_ip::quality::parse::ProviderFailure;
use plugin_ip::quality::providers::cloudflare;
use plugin_ip::quality::providers::dbip;
use plugin_ip::quality::providers::greynoise;
use plugin_ip::quality::providers::ipapi;
use plugin_ip::quality::providers::ipinfo;
use plugin_ip::quality::providers::ipwhois;
use plugin_ip::quality::providers::proxycheck;
use plugin_ip::quality::providers::ripestat;
use plugin_ip::quality::providers::scamalytics;
use plugin_ip::quality::providers::shodan;

fn response(status: u16, headers: &[(&str, &str)], body: &str) -> HttpResponse {
    HttpResponse {
        status,
        final_url: "https://example.invalid/".to_owned(),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_ascii_lowercase(), (*v).to_owned()))
            .collect(),
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn all_nine_provider_modules_parse_scores_identities_flags_and_waf_gates() {
    // 1. ipapi.is
    let ipapi_res = response(
        200,
        &[],
        concat!(
            r#"{"ip":"198.51.100.7","rir":"APNIC","is_proxy":false,"is_vpn":true,"#,
            r#""is_tor":false,"is_datacenter":true,"is_abuser":false,"is_crawler":false,"#,
            r#""is_bogon":false,"location":{"country_code":"SG","city":"Singapore","#,
            r#""state":"Singapore","timezone":"Asia/Singapore"},"#,
            r#""company":{"name":"Example Cloud","type":"hosting","abuser_score":"0.0039 (Low)"},"#,
            r#""asn":{"asn":13335,"org":"Cloudflare, Inc.","country":"US","type":"isp"}}"#
        ),
    );
    let ipapi_data = ipapi::parse(&ipapi_res).expect("ipapi parse");
    assert_eq!(ipapi_data.asn, Some(13335));
    assert_eq!(ipapi_data.rir.as_deref(), Some("APNIC"));
    assert_eq!(ipapi_data.registered_country.as_deref(), Some("US"));
    assert_eq!(ipapi_data.geo_country.as_deref(), Some("SG"));
    assert_eq!(ipapi_data.city.as_deref(), Some("Singapore"));
    assert_eq!(ipapi_data.region.as_deref(), Some("Singapore"));
    assert_eq!(ipapi_data.timezone.as_deref(), Some("Asia/Singapore"));
    assert_eq!(ipapi_data.asn_usage, Some(UsageType::Residential));
    assert_eq!(ipapi_data.company_usage, Some(UsageType::Hosting));
    assert_eq!(
        ipapi_data.score,
        Some(ScoreVerdict::Ratio {
            text: "0.0039".to_owned(),
            level: RiskLevel::Low,
        })
    );
    assert!(ipapi_data.flags.contains(&(RiskFactor::Vpn, true)));
    assert!(ipapi_data.flags.contains(&(RiskFactor::Datacenter, true)));

    // 2. Scamalytics (normal HTML + Cloudflare Turnstile gate)
    let scam_html = response(
        200,
        &[],
        &format!(
            concat!(
                r#"<pre>{{"ip":"198.51.100.7","score":"12","risk":"low"}}</pre>"#,
                "<p>Dedicated Server</p>",
                "<tr><th>Anonymizing VPN</th><td><div class=\"risk no\">No</div></td></tr>",
                "<tr><th>Server</th><td><div class=\"risk yes\">Yes</div></td></tr>",
                "<th>Tor Exit Node</th>{pad}"
            ),
            pad = "\u{2014}".repeat(100)
        ),
    );
    let scam_data = scamalytics::parse(&scam_html).expect("scamalytics parse");
    assert_eq!(
        scam_data.score,
        Some(ScoreVerdict::Numeric {
            score: 12,
            max: 100,
            level: RiskLevel::Low,
        })
    );
    assert!(scam_data.flags.contains(&(RiskFactor::Vpn, false)));
    assert!(scam_data.flags.contains(&(RiskFactor::Datacenter, true)));
    assert_eq!(scam_data.company_usage, Some(UsageType::Hosting));

    let scam_res = response(
        200,
        &[],
        concat!(
            r#"<pre>{"ip":"198.51.100.9","score":"0","risk":"low"}</pre>"#,
            "<tr><th>Hostname</th><td>n/a</td></tr>",
            "<tr><th>ASN</th><td>7922</td></tr>",
            "<tr><th>ISP Name</th><td><a href=\"/ip/isp/x\">Example Cable</a></td></tr>",
            "<tr><th>Organization Name</th><td>Example &amp; Co.</td></tr>",
            "<tr><th>Connection type</th><td>cable</td></tr>",
            "<tr><th>Datacenter</th><td><div class=\"risk stretch no\">No</div></td></tr>",
            "<tr><th>Residential Proxy</th><td><div class=\"risk yes\">Yes</div></td></tr>"
        ),
    );
    let scam_res_data = scamalytics::parse(&scam_res).expect("scamalytics operator rows");
    assert_eq!(scam_res_data.asn, Some(7922));
    assert_eq!(scam_res_data.org.as_deref(), Some("Example & Co."));
    assert_eq!(scam_res_data.hostname, None);
    assert_eq!(scam_res_data.company_usage, Some(UsageType::Residential));
    assert!(
        scam_res_data
            .flags
            .contains(&(RiskFactor::Datacenter, false))
    );
    assert!(scam_res_data.flags.contains(&(RiskFactor::Proxy, true)));

    let scam_waf = response(403, &[("cf-mitigated", "challenge")], "");
    assert_eq!(
        scamalytics::parse(&scam_waf),
        Err(ProviderFailure::BlockedWaf)
    );

    // 3. ProxyCheck
    let pc_res = response(
        200,
        &[],
        concat!(
            r#"{"status":"ok","198.51.100.7":{"asn":"AS13335","#,
            r#""provider":"","organisation":"Cloudflare","#,
            r#""isocode":"SG","proxy":"no","vpn":"no","type":"Hosting","risk":15}}"#
        ),
    );
    let pc_data = proxycheck::parse(&pc_res).expect("proxycheck parse");
    assert_eq!(pc_data.asn, Some(13335));
    assert_eq!(pc_data.org.as_deref(), Some("Cloudflare"));
    assert_eq!(
        pc_data.geo_country, None,
        "ProxyCheck mirrors DB-IP Free and must not duplicate DB-IP's GeoIP vote"
    );
    assert_eq!(pc_data.asn_usage, Some(UsageType::Hosting));
    assert!(pc_data.flags.contains(&(RiskFactor::Vpn, false)));
    assert_eq!(
        pc_data.score,
        Some(ScoreVerdict::Numeric {
            score: 15,
            max: 100,
            level: RiskLevel::Low,
        })
    );

    // 4. RIPEstat
    let ripe_res = response(
        200,
        &[],
        concat!(
            r#"{"data":{"authorities":["arin"],"records":[[{"key":"Country","value":"US"},"#,
            r#"{"key":"OrgName","value":"Cloudflare, Inc."}]]}}"#
        ),
    );
    let ripe_data = ripestat::parse(&ripe_res).expect("ripestat parse");
    assert_eq!(ripe_data.rir.as_deref(), Some("ARIN"));
    assert_eq!(ripe_data.registered_country.as_deref(), Some("US"));
    assert_eq!(ripe_data.org.as_deref(), Some("Cloudflare, Inc."));

    // 5. GreyNoise (404 clean + 200 malicious)
    let gn_404 = response(404, &[], r#"{"message":"IP not observed"}"#);
    let gn_clean = greynoise::parse(&gn_404).expect("greynoise 404");
    assert_eq!(
        gn_clean.score,
        Some(ScoreVerdict::GreyNoise {
            riot: false,
            noise: false,
            classification: GreyNoiseClass::NotObserved,
        })
    );
    let gn_bad = response(
        200,
        &[],
        r#"{"noise":true,"riot":false,"classification":"malicious"}"#,
    );
    let gn_mal = greynoise::parse(&gn_bad).expect("greynoise 200");
    assert!(gn_mal.flags.contains(&(RiskFactor::Abuser, true)));

    // 6. Shodan InternetDB
    let shodan_res = response(
        200,
        &[],
        concat!(
            r#"{"ip":"198.51.100.7","ports":[22,443],"tags":["cloud"],"#,
            r#""vulns":[],"hostnames":["h.example"]}"#
        ),
    );
    let shodan_data = shodan::parse(&shodan_res).expect("shodan parse");
    assert_eq!(
        shodan_data.score,
        Some(ScoreVerdict::Shodan {
            ports: 2,
            vulns: 0,
            flagged: false,
        })
    );
    assert_eq!(shodan_data.hostname.as_deref(), Some("h.example"));
    assert!(shodan_data.flags.contains(&(RiskFactor::Datacenter, true)));

    // 7. IPinfo
    let info_res = response(
        200,
        &[],
        concat!(
            r#"{"ip":"198.51.100.7","hostname":"ptr.example","city":"Tokyo","region":"Tokyo","#,
            r#""timezone":"Asia/Tokyo","country":"SG","org":"AS13335 Cloudflare, Inc."}"#
        ),
    );
    let info_data = ipinfo::parse(&info_res).expect("ipinfo parse");
    assert_eq!(info_data.asn, Some(13335));
    assert_eq!(info_data.org.as_deref(), Some("Cloudflare, Inc."));
    assert_eq!(info_data.geo_country.as_deref(), Some("SG"));
    assert_eq!(info_data.city.as_deref(), Some("Tokyo"));
    assert_eq!(info_data.region.as_deref(), Some("Tokyo"));
    assert_eq!(info_data.timezone.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(info_data.hostname.as_deref(), Some("ptr.example"));

    // 8. DB-IP
    let dbip_res = response(
        200,
        &[],
        r#"{"countryCode":"SG","city":"Singapore","stateProv":"N/A"}"#,
    );
    let dbip_parsed = dbip::parse(&dbip_res).expect("dbip");
    assert_eq!(dbip_parsed.geo_country.as_deref(), Some("SG"));
    assert_eq!(dbip_parsed.city.as_deref(), Some("Singapore"));
    assert_eq!(dbip_parsed.region, None);
    assert_eq!(
        dbip::parse(&response(200, &[], r#"{"countryCode":"ZZ"}"#))
            .expect("dbip placeholder")
            .geo_country,
        None
    );
    assert!(greynoise::parse(&response(404, &[], "<html>404</html>")).is_err());
    assert!(greynoise::parse(&response(200, &[], "{}")).is_err());
    assert!(shodan::parse(&response(200, &[], "{}")).is_err());
    assert_eq!(
        shodan::parse(&response(200, &[], r#"{"detail":"Rate limit exceeded"}"#)),
        Err(plugin_ip::quality::parse::ProviderFailure::RateLimited)
    );
    let num_org = ipinfo::parse(&response(200, &[], r#"{"org":"1984 ehf"}"#)).expect("ipinfo");
    assert_eq!(num_org.asn, None);
    assert_eq!(num_org.org.as_deref(), Some("1984 ehf"));
    let bad_ratio = ipapi::parse(&response(
        200,
        &[],
        r#"{"company":{"abuser_score":"NaN"},"asn":{"abuser_score":"0.0100 (Elevated)"}}"#,
    ))
    .expect("ipapi fallback");
    assert_eq!(
        bad_ratio.score,
        Some(ScoreVerdict::Ratio {
            text: "0.0100".to_owned(),
            level: RiskLevel::Medium,
        })
    );

    // 9. IPWHOIS
    let whois_res = response(
        200,
        &[],
        concat!(
            r#"{"success":true,"country_code":"SG","city":"Singapore","region":"Central","#,
            r#""timezone":{"id":"Asia/Singapore"},"#,
            r#""connection":{"asn":13335,"org":"","isp":"Cloudflare","type":"hosting","#,
            r#""rir":"apnic"}}"#
        ),
    );
    let whois_data = ipwhois::parse(&whois_res).expect("ipwhois");
    assert_eq!(whois_data.geo_country.as_deref(), Some("SG"));
    assert_eq!(whois_data.city.as_deref(), Some("Singapore"));
    assert_eq!(whois_data.region.as_deref(), Some("Central"));
    assert_eq!(whois_data.timezone.as_deref(), Some("Asia/Singapore"));
    assert_eq!(whois_data.asn, Some(13335));
    assert_eq!(whois_data.org.as_deref(), Some("Cloudflare"));
    assert_eq!(whois_data.rir.as_deref(), Some("APNIC"));
    assert_eq!(whois_data.asn_usage, Some(UsageType::Hosting));
}

#[test]
fn dnsbl_query_names_and_rfc5782_policy_filtering_prevent_false_positives() {
    let v4: IpAddr = "198.51.100.7".parse().expect("v4");
    assert_eq!(
        dnsbl::query_name(v4, "zen.spamhaus.org"),
        "7.100.51.198.zen.spamhaus.org"
    );

    let v6: IpAddr = "2001:db8::2a".parse().expect("v6");
    assert_eq!(
        dnsbl::query_name(v6, "dnsbl.dronebl.org"),
        "a.2.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.b.d.0.1.0.0.2.dnsbl.dronebl.org"
    );

    assert_eq!(
        dnsbl::classify(&Ok(DnsAnswer::NotFound)),
        ZoneVerdict::Clean
    );
    assert_eq!(
        dnsbl::classify(&Ok(DnsAnswer::Addresses(vec![Ipv4Addr::new(127, 0, 0, 2)]))),
        ZoneVerdict::Listed
    );
    // Open-resolver refusal codes in 127.255.255.0/24 must never count as blacklist hits.
    assert_eq!(
        dnsbl::classify(&Ok(DnsAnswer::Addresses(vec![Ipv4Addr::new(
            127, 255, 255, 254
        )]))),
        ZoneVerdict::Refused
    );
    // Captive/ISP hijacked non-127.0.0.0/8 records must never count as blacklist hits.
    assert_eq!(
        dnsbl::classify(&Ok(DnsAnswer::Addresses(vec![Ipv4Addr::new(
            198, 51, 100, 1
        )]))),
        ZoneVerdict::Refused
    );
}

#[test]
fn mail_classifier_distinguishes_220_rejection_codes_blocks_and_missing_aaaa() {
    assert_eq!(
        mail::classify(&Ok(SmtpBanner { code: 220 })),
        MailStatus::Deliverable(220)
    );
    assert_eq!(
        mail::classify(&Ok(SmtpBanner { code: 554 })),
        MailStatus::Rejected(554)
    );
    assert_eq!(
        mail::classify(&Err(NetError::TimedOut)),
        MailStatus::Blocked
    );
    assert_eq!(
        mail::classify(&Err(NetError::NoAddress)),
        MailStatus::NoAddress
    );
}

#[test]
fn ripestat_whois_ignores_lir_sub_assigned_country_while_keeping_rir_allocations() {
    // Child LIR IPv4 sub-assignment (`ASSIGNED PA`) with customer-declared country `SE`:
    let sub_v4 = response(
        200,
        &[],
        concat!(
            r#"{"status":"ok","data":{"authorities":["ripe"],"records":[["#,
            r#"{"key":"inetnum","value":"198.51.100.0/24"},"#,
            r#"{"key":"netname","value":"DE-EXAMPLE-LIR"},"#,
            r#"{"key":"country","value":"SE"},"#,
            r#"{"key":"status","value":"ASSIGNED PA"}]],"#,
            r#""irr_records":[[{"key":"origin","value":"64510"}]]}}"#
        ),
    );
    let sub_v4_data = ripestat::parse(&sub_v4).expect("ripestat sub v4");
    assert_eq!(sub_v4_data.rir.as_deref(), Some("RIPE"));
    assert_eq!(sub_v4_data.asn, Some(64510));
    assert_eq!(sub_v4_data.org.as_deref(), Some("DE-EXAMPLE-LIR"));
    assert_eq!(
        sub_v4_data.registered_country, None,
        "LIR sub-assigned PA country must not be trusted as RIR registration country"
    );

    // Child LIR IPv6 sub-assignment (`inet6num` with `status: ASSIGNED`):
    let sub_v6 = response(
        200,
        &[],
        concat!(
            r#"{"status":"ok","data":{"authorities":["ripe"],"records":[["#,
            r#"{"key":"inet6num","value":"2001:db8::/32"},"#,
            r#"{"key":"netname","value":"DE-EXAMPLE-LIR-V6"},"#,
            r#"{"key":"country","value":"SE"},"#,
            r#"{"key":"status","value":"ASSIGNED"}]]}}"#
        ),
    );
    let sub_v6_data = ripestat::parse(&sub_v6).expect("ripestat sub v6");
    assert_eq!(
        sub_v6_data.registered_country, None,
        "LIR IPv6 ASSIGNED sub-block country must not be trusted as RIR registration country"
    );

    // Child APNIC LIR sub-allocation (`ALLOCATED NON-PORTABLE`):
    let apnic_sub = response(
        200,
        &[],
        concat!(
            r#"{"status":"ok","data":{"authorities":["apnic"],"records":[["#,
            r#"{"key":"inet6num","value":"2001:db8:d000::/36"},"#,
            r#"{"key":"netname","value":"EXAMPLE-SG"},"#,
            r#"{"key":"country","value":"SG"},"#,
            r#"{"key":"status","value":"ALLOCATED NON-PORTABLE"}]]}}"#
        ),
    );
    assert_eq!(
        ripestat::parse(&apnic_sub)
            .expect("apnic sub")
            .registered_country,
        None
    );

    // Direct RIR allocations (`ALLOCATED PA`, `ALLOCATED-BY-RIR`, `ASSIGNED PI`) stay valid:
    let direct = response(
        200,
        &[],
        concat!(
            r#"{"status":"ok","data":{"authorities":["ripe"],"records":[["#,
            r#"{"key":"inetnum","value":"198.51.100.0 - 198.51.103.255"},"#,
            r#"{"key":"netname","value":"DE-EXAMPLE-ALLOC"},"#,
            r#"{"key":"country","value":"DE"},"#,
            r#"{"key":"status","value":"ALLOCATED PA"}]]}}"#
        ),
    );
    let direct_data = ripestat::parse(&direct).expect("ripestat direct");
    assert_eq!(direct_data.registered_country.as_deref(), Some("DE"));

    // Official `rir-stats-country` picks the most specific prefix and ignores placeholders:
    let rir_res = response(
        200,
        &[],
        concat!(
            r#"{"status":"ok","data":{"located_resources":["#,
            r#"{"resource":"198.51.0.0/16","location":"EU"},"#,
            r#"{"resource":"198.51.0.0/18","location":"NL"},"#,
            r#"{"resource":"198.51.100.0/22","location":"DE"}]}}"#
        ),
    );
    assert_eq!(
        ripestat::parse_rir_country(&rir_res).expect("rir-stats-country"),
        Some("DE".to_owned())
    );

    // `combine` lets `rir-stats-country` win over WHOIS and survive a WHOIS error:
    let combined = ripestat::combine(Ok(sub_v4_data), Ok(Some("DE".to_owned()))).expect("combine");
    assert_eq!(combined.registered_country.as_deref(), Some("DE"));
    assert_eq!(combined.rir.as_deref(), Some("RIPE"));
    let fallback_on_whois_err =
        ripestat::combine(Err(ProviderFailure::TimedOut), Ok(Some("DE".to_owned())))
            .expect("survive whois timeout");
    assert_eq!(
        fallback_on_whois_err.registered_country.as_deref(),
        Some("DE")
    );
}

#[test]
fn ipapi_parses_flat_free_tier_payload_and_maps_english_country_names() {
    let flat = response(
        200,
        &[],
        concat!(
            r#"{"ip":"198.51.100.87","hostname":"node.example","is_bogon":false,"#,
            r#""company":"Example LIR GmbH","asn":"AS64510 Example LIR GmbH","#,
            r#""city":"Stockholm","region":"Stockholm","country":"Sweden","#,
            r#""timezone":"Europe/Berlin","docs":"https://ipapi.is/free-tier.html?ref=api"}"#
        ),
    );
    let parsed = ipapi::parse(&flat).expect("ipapi flat free tier");
    assert_eq!(parsed.asn, Some(64510));
    assert_eq!(parsed.org.as_deref(), Some("Example LIR GmbH"));
    assert_eq!(parsed.registered_country, None);
    assert_eq!(parsed.geo_country.as_deref(), Some("SE"));
    assert_eq!(parsed.city.as_deref(), Some("Stockholm"));
    assert_eq!(parsed.region.as_deref(), Some("Stockholm"));
    assert_eq!(parsed.timezone.as_deref(), Some("Europe/Berlin"));
    assert_eq!(parsed.score, None);
    assert_eq!(parsed.flags, vec![(RiskFactor::Bogon, false)]);

    let aliases = [
        ("The Netherlands", "NL"),
        ("United States", "US"),
        ("United Kingdom", "GB"),
        ("South Korea", "KR"),
        ("Taiwan", "TW"),
        ("Hong Kong", "HK"),
        ("Czechia", "CZ"),
        ("Vietnam", "VN"),
        ("Russia", "RU"),
        ("Turkey", "TR"),
    ];
    for (name, code) in aliases {
        let body = format!(r#"{{"ip":"198.51.100.1","country":"{name}"}}"#);
        let d = ipapi::parse(&response(200, &[], &body)).expect("alias parse");
        assert_eq!(
            d.geo_country.as_deref(),
            Some(code),
            "expected {name} -> {code}"
        );
    }

    for pair in country::NAMES.windows(2) {
        assert!(
            pair[0].0 < pair[1].0,
            "country::NAMES out of order: {:?} >= {:?}",
            pair[0].0,
            pair[1].0
        );
        assert_eq!(pair[0].1.len(), 2);
        assert!(pair[0].1.bytes().all(|b| b.is_ascii_uppercase()));
    }
    assert_eq!(country::from_name("T\u{00fc}rkiye").as_deref(), Some("TR"));
    assert_eq!(
        country::from_name("C\u{00f4}te d\u{2019}Ivoire").as_deref(),
        Some("CI")
    );
    assert_eq!(country::from_name("Cura\u{00e7}ao").as_deref(), Some("CW"));
}

#[test]
fn cloudflare_trace_extracts_loc_only_when_reflected_ip_matches_target() {
    let target_v6: IpAddr = "2001:db8::7".parse().expect("v6");
    let ok_res = response(
        200,
        &[],
        "fl=933f87\nh=[2606:4700:4700::1111]\nip=2001:db8::7\ncol=FRA\nloc=DE\n",
    );
    let ok_data = cloudflare::parse(&ok_res, target_v6).expect("trace parse");
    assert_eq!(ok_data.geo_country.as_deref(), Some("DE"));

    // Canonical vs expanded representation of the same IPv6 still matches via IpAddr equality.
    let padded_res = response(
        200,
        &[],
        "ip=2001:0db8:0000:0000:0000:0000:0000:0007\nloc=de\n",
    );
    let padded_data = cloudflare::parse(&padded_res, target_v6).expect("padded v6");
    assert_eq!(padded_data.geo_country.as_deref(), Some("DE"));

    // Mismatched reflected IP (e.g. rotated NAT egress) abstains cleanly without error note.
    let mismatch_res = response(200, &[], "ip=2001:db8::99\nloc=GB\n");
    let mismatch_data = cloudflare::parse(&mismatch_res, target_v6).expect("mismatch abstains");
    assert_eq!(mismatch_data.geo_country, None);

    // Tor / unknown placeholders (`T1`, `XX`) abstain cleanly.
    for code in ["T1", "XX"] {
        let placeholder = response(200, &[], &format!("ip=2001:db8::7\nloc={code}\n"));
        let data = cloudflare::parse(&placeholder, target_v6).expect("placeholder abstains");
        assert_eq!(data.geo_country, None);
    }

    // Missing `ip=` or `loc=` returns Unexpected.
    assert!(matches!(
        cloudflare::parse(&response(200, &[], "loc=DE\n"), target_v6),
        Err(ProviderFailure::Unexpected(_))
    ));
    assert!(matches!(
        cloudflare::parse(&response(200, &[], "ip=2001:db8::7\n"), target_v6),
        Err(ProviderFailure::Unexpected(_))
    ));
}
