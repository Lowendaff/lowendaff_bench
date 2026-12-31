//! Compile-time plugin registry, in the default run order. Each plugin is registered with its
//! variant of the result enum, and the reporter names it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use bench_api::Plugin;
use bench_api::RELEASE_ARCHES;
use bench_api::Requirements;
use bench_api::ToolForm;
use bench_api::ToolSpec;

use crate::locale;
use crate::orchestrator::Planned;
use crate::results::Measured;
use crate::results::Report;

/// Builds a plugin from its config table, ready to run.
type Build = Box<dyn Fn(Option<&serde_json::Value>) -> Result<Planned<Measured>, String>>;

/// Every plugin, in the default run order.
#[must_use]
pub fn all() -> Vec<Entry> {
    vec![
        // Disk health: SMART through smartctl, on dedicated servers only. Before disk performance,
        // so that the disks are idle and fio's writes are not counted.
        entry::<plugin_disk::health::Smartctl>(Measured::DiskHealth),
        // Memory performance in chapters: sysbench, STREAM, multichase's latency and the NUMA
        // matrix, before fio's writes.
        entry::<plugin_memory::sysbench::Sysbench>(Measured::MemorySysbench),
        entry::<plugin_memory::stream::Stream>(Measured::MemoryStream),
        entry::<plugin_memory::latency::Latency>(Measured::MemoryLatency),
        entry::<plugin_memory::numa::Numa>(Measured::MemoryNuma),
        // Disk performance: fio with YABS's method, on every platform.
        entry::<plugin_disk::fio::Fio>(Measured::DiskFio),
        // Network speed: iperf3 with YABS's method, after fio and before CPU benchmarks, as YABS
        // orders them.
        entry::<plugin_network::iperf3::Iperf3>(Measured::NetworkIperf3),
        // China carrier speed: native multi-stream CAICT GlobalSpeed HTTP/1.1 download and upload
        // across mainland China carriers.
        entry::<plugin_network::taier::Taier>(Measured::NetworkTaier),
        // Cloudflare speed: native multi-worker HTTPS throughput, idle/loaded latency, bufferbloat
        // and stability grades, and STUN UDP packet-loss probing against speed.cloudflare.com.
        entry::<plugin_network::cloudflare::Cloudflare>(Measured::NetworkCloudflare),
        // NAT behavior: pure-Rust UDP RFC 5780 STUN mapping, filtering, port-preservation, and
        // hairpin discovery across verified dual-IP STUN servers.
        entry::<plugin_network::nat::Nat>(Measured::NetworkNat),
        // Apple CDN speed: native Dual DoH endpoint discovery, IP-pinned RTT, and 1T/NT transfer
        // rounds against mensura.cdn-apple.com.
        entry::<plugin_network::inetspeed::Inetspeed>(Measured::NetworkInetspeed),
        // TCP handshake latency: unprivileged dual-stack TCP RTT, jitter, P95, and packet-loss
        // probing across mainland China, China premium backbones, and global hubs.
        entry::<plugin_network::tcping::Tcping>(Measured::NetworkTcping),
        // Route tracing: after network speed, so that its probes do not share the link with
        // iperf3's streams.
        entry::<plugin_network::trace::Trace>(Measured::NetworkTrace),
        // BGP paths: lightweight RIPEstat route-state and RPKI queries for the host's public
        // prefixes, right after route tracing inside the Network chapter.
        entry::<plugin_network::bgp::Bgp>(Measured::NetworkBgp),
        // IP reputation: lightweight intelligence, DNSBL and port-25 probes, after network checks
        // and before streaming media unlock.
        entry::<plugin_ip::quality::Quality>(Measured::IpQuality),
        // Media unlock: lightweight direct HTTPS probes across global and regional OTT platforms.
        entry::<plugin_ip::media::Media>(Measured::IpMedia),
        // Unified CPU benchmark (`cpu.bench`): runs sysbench, 7-Zip, UnixBench, HPL, PassMark,
        // Geekbench 7 (and optional y-cruncher / Prime95) last, as UnixBench's file tests and
        // Geekbench's temporary swap and long runtime must not disturb disk or network tests.
        entry::<plugin_cpu::bench::CpuBench>(Measured::cpu_bench),
    ]
}

/// One registered plugin.
pub struct Entry {
    /// The plugin's id.
    pub id: &'static str,
    /// The reporter's name for the plugin; `None` when it has none.
    pub title: Option<&'static str>,
    /// What the plugin needs.
    pub requires: Requirements,
    /// The limit of one run.
    pub timeout: Duration,
    build: Build,
}

impl Entry {
    /// Builds the plugin from its config table, ready to run; `None` uses its defaults.
    pub fn build(&self, config: Option<&serde_json::Value>) -> Result<Planned<Measured>, String> {
        (self.build)(config)
    }
}

/// The entry of a plugin, whose report `wrap` turns into its variant of the result enum.
#[must_use]
pub fn entry<P: Plugin>(wrap: fn(Report<P::Output, P::Failure>) -> Measured) -> Entry {
    let descriptor = P::DESCRIPTOR;
    let title = locale::catalog_for(locale::Language::En).item_name(descriptor.id);
    let build = move |config: Option<&serde_json::Value>| {
        let plugin: P = match config {
            None => P::default(),
            Some(value) => serde_json::from_value(value.clone()).map_err(|err| err.to_string())?,
        };
        let mut planned = Planned::new(plugin, wrap);
        planned.title = title;
        Ok(planned)
    };
    Entry {
        id: descriptor.id,
        title,
        requires: descriptor.requires,
        timeout: descriptor.timeout,
        build: Box::new(build),
    }
}

/// The contract checks every registry must pass; the binary crate runs them as one test.
/// Messages are for developers, so they are English.
#[must_use]
pub fn validate(entries: &[Entry]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut ids = BTreeSet::new();
    let mut tools: BTreeMap<&str, ToolSpec> = BTreeMap::new();
    let mut names: BTreeMap<&str, &str> = BTreeMap::new();
    for entry in entries {
        let id = entry.id;
        if !valid_id(id) {
            problems.push(format!(
                "{id}: id must be lowercase dotted segments of [a-z0-9-]"
            ));
        }
        if !ids.insert(id) {
            problems.push(format!("{id}: duplicate id"));
        }
        if entry.title.is_none_or(str::is_empty) {
            problems.push(format!("{id}: the reporter has no name for it"));
        }
        if entry.timeout.is_zero() {
            problems.push(format!("{id}: timeout must be positive"));
        }
        // The report and its summary tell the plugins apart by their names.
        if let Some(name) = entry.title {
            match names.get(name) {
                // A duplicate registration, which the duplicate-id check reports.
                Some(other) if *other == id => {}
                Some(other) => problems.push(format!("{id}: shares its name with {other}")),
                None => {
                    names.insert(name, id);
                }
            }
        }
        if let Err(err) = entry.build(Some(&serde_json::json!({}))) {
            problems.push(format!(
                "{id}: empty config table must build (missing #[serde(default)]?): {err}"
            ));
        }
        if entry
            .build(Some(&serde_json::json!({ "__unknown_field__": true })))
            .is_ok()
        {
            problems.push(format!(
                "{id}: config accepts unknown fields (missing #[serde(deny_unknown_fields)]?)"
            ));
        }
        for tool in entry.requires.tools {
            check_tool(id, tool, &mut problems);
            match tools.get(tool.name) {
                Some(seen) if seen != tool => {
                    problems.push(format!(
                        "{id}: tool {} differs from another plugin's declaration",
                        tool.name
                    ));
                }
                Some(_) => {}
                None => {
                    tools.insert(tool.name, *tool);
                }
            }
        }
    }
    problems
}

fn check_tool(owner: &str, tool: &ToolSpec, problems: &mut Vec<String>) {
    let name = tool.name;
    if name.is_empty() || tool.version.is_empty() {
        problems.push(format!("{owner}: tool name and version must be set"));
    }
    if tool.all_arches {
        for arch in RELEASE_ARCHES {
            if tool.asset_for(arch).is_none() {
                problems.push(format!("{owner}: tool {name} has no {arch} build"));
            }
        }
    } else if tool.assets.is_empty() {
        problems.push(format!("{owner}: tool {name} has no assets"));
    }
    for asset in tool.assets {
        if !RELEASE_ARCHES.contains(&asset.arch) {
            problems.push(format!(
                "{owner}: tool {name} names unsupported arch {}",
                asset.arch
            ));
        }
        if !asset.url.starts_with("https://") {
            problems.push(format!(
                "{owner}: tool {name} must be downloaded over https"
            ));
        }
        let is_hex = asset
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if asset.sha256.len() != 64 || !is_hex {
            problems.push(format!(
                "{owner}: tool {name} sha256 must be 64 lowercase hex digits"
            ));
        }
        if asset.size == 0 {
            problems.push(format!("{owner}: tool {name} size must be positive"));
        }
    }
    let check_exe = |executable: &str, problems: &mut Vec<String>| {
        let plain = !executable.is_empty()
            && executable != "."
            && executable != ".."
            && !executable.contains('/');
        if !plain {
            problems.push(format!(
                "{owner}: tool {name} must name its executable in the archive by file name"
            ));
        }
    };
    match tool.form {
        ToolForm::Executable => {}
        ToolForm::TarGz { executable }
        | ToolForm::TarGzFlat { executable }
        | ToolForm::TarXz { executable } => check_exe(executable, &mut *problems),
        ToolForm::Zip { x86_64, aarch64 } => {
            check_exe(x86_64, &mut *problems);
            check_exe(aarch64, &mut *problems);
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.split('.').all(|segment| {
            !segment.is_empty()
                && !segment.starts_with('-')
                && !segment.ends_with('-')
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

#[cfg(test)]
mod tests {

    #[test]
    fn registry_passes_the_plugin_contract() {
        assert_eq!(super::validate(&super::all()), Vec::<String>::new());
    }

    #[test]
    fn the_items_run_in_the_owners_order() {
        let ids: Vec<&str> = super::all().iter().map(|entry| entry.id).collect();
        assert_eq!(
            ids,
            [
                "disk.health",
                "memory.sysbench",
                "memory.stream",
                "memory.latency",
                "memory.numa",
                "disk.fio",
                "network.iperf3",
                "network.taier",
                "network.cloudflare",
                "network.nat",
                "network.inetspeed",
                "network.tcping",
                "network.trace",
                "network.bgp",
                "ip.quality",
                "ip.media",
                "cpu.bench",
            ]
        );
    }
}
