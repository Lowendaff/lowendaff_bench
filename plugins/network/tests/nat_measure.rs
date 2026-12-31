//! Unit and measurement tests for `network.nat` (`Nat`, RFC 5780 classification, dual-IP server
//! validation, multi-server fallback, and UDP-blocked degradation).

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use bench_api::CancellationToken;
use bench_api::Context;
use bench_api::DnsAnswer;
use bench_api::IpFamily;
use bench_api::NatStunOutcome;
use bench_api::NatStunRaw;
use bench_api::NatStunSpec;
use bench_api::Net;
use bench_api::NetClient;
use bench_api::NetError;
use bench_api::NetFuture;
use bench_api::Plugin;
use bench_api::SmtpBanner;
use bench_api::Stop;
use bench_host::network::Address;
use bench_host::network::Family;
use bench_host::network::Network;
use bench_host::network::Reach;
use bench_host::profile::HostProfile;
use plugin_network::nat;
use plugin_network::nat::Failure;
use plugin_network::nat::FilteringBehavior;
use plugin_network::nat::Hairpin;
use plugin_network::nat::MappingBehavior;
use plugin_network::nat::Nat;
use plugin_network::nat::NatType;
use plugin_network::nat::Output;
use plugin_network::nat::PortPreservation;
use plugin_network::nat::Settings;
use tokio::time::Instant;

fn addr(a: u8, b: u8, c: u8, d: u8, port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port)
}

fn sample_raw() -> NatStunRaw {
    NatStunRaw {
        primary_server: addr(198, 51, 100, 10, 3478),
        other_server: addr(198, 51, 100, 11, 3479),
        local_addr: addr(10, 0, 0, 5, 42000),
        mapped_test1: addr(203, 0, 113, 7, 42000),
        mapped_test2: Some(addr(203, 0, 113, 7, 42000)),
        mapped_test3: Some(addr(203, 0, 113, 7, 42000)),
        rtt_micros: 18_500,
        filter_change_ip_and_port: false,
        filter_change_port: false,
        hairpin: Some(false),
    }
}

#[test]
fn classify_covers_open_internet_firewall_cone_variants_and_symmetric_nat() {
    let settings = Settings::default();

    // 1. Direct public IP + endpoint-independent filtering -> OpenInternet.
    let open = nat::parse::classify(
        settings.clone(),
        "stun.example.net:3478".to_owned(),
        &NatStunRaw {
            local_addr: addr(203, 0, 113, 7, 42000),
            mapped_test1: addr(203, 0, 113, 7, 42000),
            mapped_test2: None,
            mapped_test3: None,
            filter_change_ip_and_port: true,
            filter_change_port: true,
            hairpin: None,
            ..sample_raw()
        },
    );
    assert_eq!(open.nat_type, NatType::OpenInternet);
    assert_eq!(open.mapping, MappingBehavior::Direct);
    assert_eq!(open.filtering, FilteringBehavior::EndpointIndependent);
    assert_eq!(open.port_preservation, PortPreservation::Direct);
    assert_eq!(open.hairpin, Hairpin::NotApplicable);

    // 2. Direct public IP + stateful UDP firewall -> SymmetricUdpFirewall.
    let fw = nat::parse::classify(
        settings.clone(),
        "stun.example.net:3478".to_owned(),
        &NatStunRaw {
            local_addr: addr(203, 0, 113, 7, 42000),
            mapped_test1: addr(203, 0, 113, 7, 42000),
            filter_change_ip_and_port: false,
            filter_change_port: false,
            hairpin: None,
            ..sample_raw()
        },
    );
    assert_eq!(fw.nat_type, NatType::SymmetricUdpFirewall);

    // 3. 1:1 Cloud NAT (Full Cone + Port Preserved + Hairpin Supported).
    let full_cone = nat::parse::classify(
        settings.clone(),
        "stun.example.net:3478".to_owned(),
        &NatStunRaw {
            filter_change_ip_and_port: true,
            filter_change_port: true,
            hairpin: Some(true),
            ..sample_raw()
        },
    );
    assert_eq!(full_cone.nat_type, NatType::FullCone);
    assert_eq!(full_cone.mapping, MappingBehavior::EndpointIndependent);
    assert_eq!(full_cone.port_preservation, PortPreservation::Preserved);
    assert_eq!(full_cone.hairpin, Hairpin::Supported);

    // 4. Restricted Cone (Address-Dependent Filtering).
    let restricted = nat::parse::classify(
        settings.clone(),
        "stun.example.net:3478".to_owned(),
        &NatStunRaw {
            filter_change_ip_and_port: false,
            filter_change_port: true,
            ..sample_raw()
        },
    );
    assert_eq!(restricted.nat_type, NatType::RestrictedCone);
    assert_eq!(restricted.filtering, FilteringBehavior::AddressDependent);

    // 5. Port-Restricted Cone (default sample_raw).
    let port_restricted = nat::parse::classify(
        settings.clone(),
        "stun.example.net:3478".to_owned(),
        &sample_raw(),
    );
    assert_eq!(port_restricted.nat_type, NatType::PortRestrictedCone);

    // 6. Symmetric NAT (Address-Dependent Mapping vs Address-and-Port-Dependent Mapping).
    let sym_addr = nat::parse::classify(
        settings.clone(),
        "stun.example.net:3478".to_owned(),
        &NatStunRaw {
            mapped_test1: addr(203, 0, 113, 7, 50001),
            mapped_test2: Some(addr(203, 0, 113, 7, 50002)),
            mapped_test3: Some(addr(203, 0, 113, 7, 50002)),
            ..sample_raw()
        },
    );
    assert_eq!(sym_addr.nat_type, NatType::Symmetric);
    assert_eq!(sym_addr.mapping, MappingBehavior::AddressDependent);
    assert_eq!(sym_addr.port_preservation, PortPreservation::Changed);

    let sym_port = nat::parse::classify(
        settings,
        "stun.example.net:3478".to_owned(),
        &NatStunRaw {
            mapped_test1: addr(203, 0, 113, 7, 50001),
            mapped_test2: Some(addr(203, 0, 113, 7, 50002)),
            mapped_test3: Some(addr(203, 0, 113, 7, 50003)),
            ..sample_raw()
        },
    );
    assert_eq!(sym_port.nat_type, NatType::Symmetric);
    assert_eq!(sym_port.mapping, MappingBehavior::AddressAndPortDependent);
}

#[test]
fn server_entry_and_rfc5780_pair_validation_reject_private_and_single_ip_servers() {
    assert_eq!(Nat::DESCRIPTOR.id, "network.nat");
    assert_eq!(Nat::DESCRIPTOR.requires.net, Net::Ipv4);
    assert_eq!(
        nat::DEFAULT_SERVERS,
        [
            "stun.1und1.de:3478",
            "stunserver2025.stunprotocol.org:3478",
            "stun.hoiio.com:3478",
            "stun.mixvoip.com:3478",
        ]
    );
    for raw in nat::DEFAULT_SERVERS {
        assert!(
            nat::parse::parse_server_entry(raw, nat::DEFAULT_STUN_PORT).is_ok(),
            "built-in STUN server {raw} must validate"
        );
    }

    let loopback = nat::parse::parse_server_entry("127.0.0.1:18088", 3478).expect("loopback ok");
    assert!(loopback.allow_local);
    assert_eq!(loopback.port, 18088);

    let public = nat::parse::parse_server_entry("stun.1und1.de", 3478).expect("domain ok");
    assert!(!public.allow_local);
    assert_eq!(public.port, 3478);

    for bad in [
        "",
        "localhost",
        "10.10.0.62:3478",
        "192.168.1.1",
        "stun.local",
        "stun.example.com:0",
    ] {
        assert!(
            nat::parse::parse_server_entry(bad, 3478).is_err(),
            "must reject {bad}"
        );
    }

    // Same IP on alternate port is NOT valid RFC 5780.
    let same_ip = NatStunRaw {
        other_server: addr(198, 51, 100, 10, 3479),
        ..sample_raw()
    };
    assert!(!nat::parse::is_valid_rfc5780_pair(&same_ip, false));

    // RFC 1918 private OTHER-ADDRESS (like stun.freeswitch.org returning 10.10.0.62) is rejected.
    let private_other = NatStunRaw {
        other_server: addr(10, 10, 0, 62, 3479),
        ..sample_raw()
    };
    assert!(!nat::parse::is_valid_rfc5780_pair(&private_other, false));

    // Behind-NAT probe whose secondary STUN IP failed both Mapping Tests II and III is rejected.
    let dead_other = NatStunRaw {
        mapped_test2: None,
        mapped_test3: None,
        ..sample_raw()
    };
    assert!(!nat::parse::is_valid_rfc5780_pair(&dead_other, false));
}

struct ScriptedNatNet {
    calls: Mutex<Vec<String>>,
    outcomes: Mutex<Vec<Result<NatStunOutcome, NetError>>>,
}

impl NetClient for ScriptedNatNet {
    fn dns_a<'a>(
        &'a self,
        _qname: &'a str,
        _server: Option<SocketAddr>,
        _timeout: Duration,
    ) -> NetFuture<'a, DnsAnswer> {
        Box::pin(async { Err(NetError::NoResolver) })
    }

    fn smtp_banner<'a>(
        &'a self,
        _family: IpFamily,
        _host: &'a str,
        _port: u16,
        _timeout: Duration,
    ) -> NetFuture<'a, SmtpBanner> {
        Box::pin(async { Err(NetError::NoAddress) })
    }

    fn nat_stun<'a>(
        &'a self,
        spec: &'a NatStunSpec,
        _cancel: &'a CancellationToken,
    ) -> NetFuture<'a, NatStunOutcome> {
        let host = format!("{}:{}", spec.host, spec.port);
        self.calls.lock().expect("calls mutex").push(host);
        let outcome = self.outcomes.lock().expect("outcomes mutex").remove(0);
        Box::pin(async move { outcome })
    }
}

fn ipv4_host() -> HostProfile {
    HostProfile {
        network: Network {
            ipv4: Family {
                targets: vec![("1.1.1.1:443".parse().expect("target"), Reach::Connected)],
                address: Address::Found {
                    address: "203.0.113.7".parse().expect("ipv4"),
                    source: "Cloudflare",
                },
            },
            ipv6: Family::default(),
        },
        ..HostProfile::default()
    }
}

fn make_ctx(host: HostProfile, net: Arc<dyn NetClient>) -> Context<Output> {
    let (ctx, _channels) = Context::new(
        Arc::new(host),
        Arc::new(BTreeMap::new()),
        Arc::new(BTreeMap::new()),
        Instant::now() + Duration::from_secs(30),
        PathBuf::from("."),
        CancellationToken::new(),
    );
    ctx.with_net(net)
}

#[tokio::test]
async fn falls_back_past_single_ip_stun_server_and_reports_udp_blocked_when_all_time_out() {
    let dead_secondary = NatStunRaw {
        mapped_test2: None,
        mapped_test3: None,
        ..sample_raw()
    };
    let net = Arc::new(ScriptedNatNet {
        calls: Mutex::new(Vec::new()),
        outcomes: Mutex::new(vec![
            Ok(NatStunOutcome::UnsupportedServer),
            Ok(NatStunOutcome::Probed(dead_secondary)),
            Ok(NatStunOutcome::Probed(sample_raw())),
        ]),
    });
    let ctx = make_ctx(ipv4_host(), net.clone());
    let plugin = Nat {
        servers: vec![
            "stun1.example.net:3478".to_owned(),
            "stun2.example.net:3478".to_owned(),
            "stun3.example.net:3478".to_owned(),
        ],
        ..Nat::default()
    };
    let out = plugin.run(&ctx).await.expect("third server succeeds");
    assert_eq!(out.server.as_deref(), Some("stun3.example.net:3478"));
    assert_eq!(out.nat_type, NatType::PortRestrictedCone);
    assert_eq!(
        *net.calls.lock().expect("calls"),
        vec![
            "stun1.example.net:3478".to_owned(),
            "stun2.example.net:3478".to_owned(),
            "stun3.example.net:3478".to_owned(),
        ]
    );

    // When every server times out over UDP on an IPv4-connected host, reports UdpBlocked cleanly
    // with Hairpin::Unknown (not Hairpin::NotApplicable).
    let blocked_net = Arc::new(ScriptedNatNet {
        calls: Mutex::new(Vec::new()),
        outcomes: Mutex::new(vec![
            Ok(NatStunOutcome::Unreachable),
            Ok(NatStunOutcome::Unreachable),
            Ok(NatStunOutcome::Unreachable),
        ]),
    });
    let blocked_ctx = make_ctx(ipv4_host(), blocked_net);
    let blocked_out = plugin
        .run(&blocked_ctx)
        .await
        .expect("UDP block is a valid classification");
    assert_eq!(blocked_out.nat_type, NatType::UdpBlocked);
    assert_eq!(blocked_out.hairpin, Hairpin::Unknown);
    assert_eq!(blocked_out.hairpin.code(), "unknown");
    assert_eq!(blocked_out.server, None);

    // Structured failure variants preserve typed reasons without hardcoded English prose.
    let no_addr_ctx = make_ctx(
        ipv4_host(),
        Arc::new(ScriptedNatNet {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(vec![Err(NetError::NoAddress)]),
        }),
    );
    let single_plugin = Nat {
        servers: vec!["v6only.example.net:3478".to_owned()],
        ..Nat::default()
    };
    assert_eq!(
        single_plugin.run(&no_addr_ctx).await,
        Err(Stop::Failed(Failure::NoIpv4Address {
            server: "v6only.example.net".to_owned(),
        }))
    );

    let no_resolver_ctx = make_ctx(
        ipv4_host(),
        Arc::new(ScriptedNatNet {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(vec![Err(NetError::NoResolver)]),
        }),
    );
    assert_eq!(
        single_plugin.run(&no_resolver_ctx).await,
        Err(Stop::Failed(Failure::NoResolver))
    );

    let empty_ctx = make_ctx(
        ipv4_host(),
        Arc::new(ScriptedNatNet {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(Vec::new()),
        }),
    );
    assert_eq!(
        nat::measure::measure(&empty_ctx, Settings::default(), &[]).await,
        Err(Stop::Failed(Failure::NoServers))
    );

    // Offline host skips with NoIpv4.
    let offline_ctx = make_ctx(
        HostProfile::default(),
        Arc::new(ScriptedNatNet {
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(Vec::new()),
        }),
    );
    assert_eq!(
        Nat::default().run(&offline_ctx).await,
        Err(Stop::Skipped(Failure::NoIpv4))
    );
}
