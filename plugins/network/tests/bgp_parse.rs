//! Unit tests for `network.bgp`'s pure RIPEstat JSON parsers and ASN utilities.

use plugin_network::bgp::RpkiStatus;
use plugin_network::bgp::asns;
use plugin_network::bgp::parse;

#[test]
fn bgp_state_picks_most_specific_prefix_and_collapses_prepends() {
    let raw = include_bytes!("fixtures/bgp/bgp_state_sample.json");
    let parsed = parse::parse_bgp_state(raw).expect("sample bgp-state parses");

    assert!(parsed.announced);
    assert_eq!(parsed.prefix.as_deref(), Some("203.0.113.0/24"));
    assert_eq!(parsed.prefix_len, Some(24));
    assert_eq!(parsed.origin_asn, Some(64500));
    assert_eq!(parsed.total_peers, 5);
    assert_eq!(parsed.distinct_paths, 5);

    // Direct upstreams before AS64500: AS4809 (3 peers), AS2914 (1 peer), AS9929 (1 peer).
    assert_eq!(parsed.upstreams[0].asn, 4809);
    assert_eq!(parsed.upstreams[0].peers, 3);

    // Prepended path [1299, 9929, 9929, 64500] collapses to [1299, 9929, 64500] in `asns` while
    // keeping `asns_raw` intact for dashed span rendering.
    let prepended = parsed
        .paths
        .iter()
        .find(|p| p.asns == [1299, 9929, 64500])
        .expect("prepended path present");
    assert_eq!(prepended.asns_raw, vec![1299, 9929, 9929, 64500]);
    assert_eq!(prepended.peers, 1);

    // AS_SET `[64500]` at the end of `[2914, [64500]]` flattens cleanly.
    assert!(parsed.paths.iter().any(|p| p.asns == [2914, 64500]));
    assert_eq!(parsed.paths.iter().filter(|p| p.is_best).count(), 1);

    let zero_in_set = parse::parse_bgp_state(
        concat!(
            r#"{"status":"ok","data":{"bgp_state":[{"#,
            r#""target_prefix":"203.0.113.0/24","path":[2914,[0,64500]]}]}}"#
        )
        .as_bytes(),
    )
    .expect("AS_SET with leading 0 parses");
    assert_eq!(zero_in_set.origin_asn, Some(64500));
    assert_eq!(zero_in_set.paths[0].asns, [2914, 64500]);
}

#[test]
fn unannounced_prefix_returns_clean_empty_state() {
    let body = br#"{"status":"ok","data":{"resource":"198.51.100.9/32","bgp_state":[]}}"#;
    let parsed = parse::parse_bgp_state(body).expect("empty bgp_state parses");
    assert!(!parsed.announced);
    assert_eq!(parsed.prefix, None);
    assert_eq!(parsed.prefix_base, None);
    assert_eq!(parsed.prefix_len, None);
    assert_eq!(parsed.total_peers, 0);
    assert!(parsed.paths.is_empty());

    assert_eq!(
        parse::parse_cidr(" 198.51.100.77/24 "),
        Some(("198.51.100.0".parse().expect("v4"), 24)),
        "host bits beyond prefix length must be masked"
    );
}

#[test]
fn rpki_and_holder_parsers_cover_expected_variants() {
    assert_eq!(
        parse::parse_rpki(br#"{"data":{"status":"valid"}}"#),
        Some(RpkiStatus::Valid)
    );
    assert_eq!(
        parse::parse_rpki(br#"{"data":{"status":"invalid_asn"}}"#),
        Some(RpkiStatus::Invalid)
    );
    assert_eq!(
        parse::parse_rpki(br#"{"data":{"status":"unknown"}}"#),
        Some(RpkiStatus::NotFound)
    );

    assert_eq!(
        parse::parse_as_overview(br#"{"data":{"holder":"CLOUDFLARENET - Cloudflare, Inc."}}"#)
            .as_deref(),
        Some("Cloudflare")
    );
    assert_eq!(asns::clean_holder("HETZNER-AS, DE"), "HETZNER-AS");
    assert_eq!(
        asns::clean_holder("SAKURA-BB - SAKURA Internet Co., Ltd., JP"),
        "SAKURA Internet"
    );
    assert_eq!(
        asns::clean_holder("MEJIRONETWORK Mejiro Network Limited"),
        "Mejiro Network"
    );
    assert_eq!(asns::clean_holder("AS-CHOOPA Choopa, LLC"), "Choopa");
    assert_eq!(
        asns::trunc_to_tier1(&[65001, 3356, 174, 64500]),
        vec![3356, 174, 64500]
    );
    assert_eq!(
        asns::trunc_to_tier1(&[65001, 3356, 1299, 6939]),
        vec![3356, 1299, 6939]
    );
    assert_eq!(
        asns::trunc_to_tier1(&[3356, 1299, 6939, 6939, 6939]),
        vec![3356, 1299, 6939, 6939, 6939],
        "prepended Tier-1 origin keeps full Tier-1 chain from collector side"
    );
    assert_eq!(
        asns::trunc_to_tier1(&[65001, 3356, 3356, 174, 64500]),
        vec![3356, 3356, 174, 64500],
        "prepended outermost Tier-1 retains its full prepend run"
    );
    assert_eq!(
        asns::trunc_to_tier1(&[65001, 65001, 9002, 64500]),
        vec![9002, 64500],
        "non-Tier-1 path drops entire prepended collector run"
    );
    assert_eq!(
        asns::trunc_to_tier1(&[24482, 906]),
        vec![24482, 906],
        "direct 1-hop non-Tier-1 peer adjacent to origin is preserved"
    );
}

#[test]
fn retains_rare_multi_layer_upstreams_when_primary_tier1_has_over_128_collector_peers() {
    let mut routes = Vec::new();
    // 150 distinct collector-side peers behind AS6939 (exceeding MAX_PATHS = 128 on their own).
    for peer in 64700..64850 {
        routes.push(format!(
            "{{\"target_prefix\":\"2001:db8:f57d::/40\",\"path\":[{peer},6939,64500]}}"
        ));
    }
    routes.push("{\"target_prefix\":\"2001:db8:f57d::/40\",\"path\":[6461,1299,64500]}".to_owned());
    routes.push(
        "{\"target_prefix\":\"2001:db8:f57d::/40\",\
         \"path\":[3257,64520,64520,64500,64500,64500,64500]}"
            .to_owned(),
    );
    routes.push(
        "{\"target_prefix\":\"2001:db8:f57d::/40\",\
         \"path\":[65200,174,64521,64520,64500,64500,64500,64500]}"
            .to_owned(),
    );
    let joined = routes.join(",");
    let body = format!(
        "{{\"status\":\"ok\",\"data\":{{\"resource\":\"2001:db8:f57d::/40\",\
         \"bgp_state\":[{joined}]}}}}"
    );

    let parsed = parse::parse_bgp_state(body.as_bytes()).expect("parses 153 routes");
    assert_eq!(parsed.paths.len(), parse::MAX_PATHS);
    assert!(
        parsed.paths.iter().any(|p| p.asns == [3257, 64520, 64500]),
        "retains 2-hop backup upstream path despite >128 AS6939 collector variants"
    );
    assert!(
        parsed
            .paths
            .iter()
            .any(|p| p.asns == [65200, 174, 64521, 64520, 64500]),
        "retains 3-hop multi-layer backup chain despite >128 AS6939 collector variants"
    );
    assert_eq!(
        plugin_network::bgp::asns::clean_holder("Cloudflare\tInc."),
        "Cloudflare"
    );
    assert_eq!(
        plugin_network::bgp::asns::clean_holder("HETZNER-AS, DE\u{200e}"),
        "HETZNER-AS"
    );
    assert_eq!(
        plugin_network::bgp::asns::clean_holder("GOOD-AS - \x1b[31m\u{202e}"),
        "GOOD-AS"
    );
}

#[test]
fn asn_neighbours_and_peeringdb_ixps_parse_and_deduplicate_ports() {
    use plugin_network::bgp::NeighbourCounts;
    use plugin_network::bgp::PeeringDbProfile;

    let neigh = parse::parse_asn_neighbours(
        concat!(
            r#"{"status":"ok","data":{"neighbour_counts":{"#,
            r#""left":3,"right":12,"unique":45,"uncertain":30}}}"#
        )
        .as_bytes(),
    );
    assert_eq!(
        neigh,
        Some(NeighbourCounts {
            upstreams: 3,
            peers: 30,
            downstreams: 12,
            total: 45,
        })
    );

    let pdb_body = concat!(
        r#"{"data":[{"asn":64500,"info_type":"Content","fac_count":4,"netixlan_set":["#,
        r#"{"ix_id":17,"name":"HKIX: Main","speed":100000,"ipaddr4":"198.51.100.1","#,
        r#""ipaddr6":null,"operational":true},"#,
        r#"{"ix_id":17,"name":"HKIX: Main","speed":100000,"ipaddr4":"198.51.100.2","#,
        r#""ipaddr6":"2001:db8:17::1","operational":true},"#,
        r#"{"ix_id":26,"name":"AMS-IX: AMS-IX Peering LAN","speed":10000,"#,
        r#""ipaddr4":"198.51.100.9","ipaddr6":"","operational":true},"#,
        r#"{"ix_id":99,"name":"DownIX: Main","speed":100000,"ipaddr4":"198.51.100.5","#,
        r#""ipaddr6":null,"operational":false}] }]}"#
    )
    .as_bytes();
    let profile = parse::parse_peeringdb(200, pdb_body);
    let PeeringDbProfile::Registered {
        network_type,
        facilities,
        ixps,
    } = profile
    else {
        panic!("expected Registered profile, got {profile:?}");
    };
    assert_eq!(network_type.as_deref(), Some("Content"));
    assert_eq!(facilities, Some(4));
    assert_eq!(ixps.len(), 2);
    assert_eq!(ixps[0].name, "HKIX");
    assert_eq!(ixps[0].speed_mbps, 200_000);
    assert!(ixps[0].ipv4 && ixps[0].ipv6);
    assert_eq!(ixps[1].name, "AMS-IX");
    assert_eq!(ixps[1].speed_mbps, 10_000);
    assert!(ixps[1].ipv4 && !ixps[1].ipv6);

    assert_eq!(
        parse::parse_peeringdb(404, b"{}"),
        PeeringDbProfile::NotRegistered
    );
    assert_eq!(
        parse::parse_peeringdb(429, b"{}"),
        PeeringDbProfile::RateLimited
    );
}
