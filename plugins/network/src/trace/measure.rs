//! The measurement, as the original project traced: over IPv4, then over IPv6 when the host has
//! it, the cache servers and then the list's targets, one after another, each with a classic
//! ICMP trace of 3 probes a hop and 30 hops at most. The result is published after each target,
//! so that a timeout or an interrupt keeps what was traced.

use std::borrow::Cow;
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use bench_api::Context;
use bench_api::IpFamily;
use bench_api::Step;
use bench_api::Stop;
use bench_tool::job;
use bench_tool::job::Job;
use bench_tool::job::RunError;
use bench_tool::job::User;

use super::exchanges::Exchanges;
use super::parse;
use super::result::ExchangeList;
use super::result::Failure;
use super::result::Output;
use super::result::Route;
use super::result::Settings;
use super::result::Target;
use super::result::TcpTrace;
use super::result::TraceError;
use super::result::Traced;
use super::result::Unavailable;

/// How long a trace may take: 30 hops of 3 probes, which NextTrace sends a hop at a time and
/// waits a second for, with the lookups of each hop's network and place.
pub const LIMIT: Duration = Duration::from_secs(60);

/// The arguments of one trace of `host` over `family`: a classic traceroute (`--traceroute`) with
/// ICMP, 3 probes a hop (`-q 3`), 30 hops at most (`-m 30`), a second for each probe (`--timeout
/// 1000`), its result in JSON (`-j`), without colours (`-C`), with English names (`-g en`) and
/// without the upload of its map (`-M`). Without `geo`, NextTrace looks up no hop's network and
/// place (`-d disable-geoip`).
#[must_use]
pub fn args(host: &str, family: IpFamily, geo: bool) -> Vec<OsString> {
    let family = match family {
        IpFamily::Ipv4 => "-4",
        IpFamily::Ipv6 => "-6",
    };
    let mut args = vec![
        "--traceroute",
        "-j",
        "-M",
        "-C",
        "-g",
        "en",
        "-q",
        "3",
        "-m",
        "30",
        "--timeout",
        "1000",
    ];
    if !geo {
        args.extend(["-d", "disable-geoip"]);
    }
    args.push(family);
    args.push(host);
    args.into_iter().map(OsString::from).collect()
}

/// One trace by `program`: [`args`], as the unprivileged user from `/`, since the targets are third
/// parties, and never quoted in the log, since NextTrace's JSON names the host's own address.
#[must_use]
pub fn job(program: &Path, host: &str, family: IpFamily, geo: bool) -> Job {
    let mut job = Job::new(program, args(host, family, geo), LIMIT);
    job.dir = Some("/".into());
    job.quotable = false;
    job.user = Some(User::NOBODY);
    job
}

/// Like [`job`], injecting `NEXTTRACE_API_V4_TOKEN` into [`Job::envs`] when `geo` is `true` and
/// `api_v4_token` is non-empty after normalization.
#[must_use]
pub fn job_with_token(
    program: &Path,
    host: &str,
    family: IpFamily,
    geo: bool,
    api_v4_token: Option<&str>,
) -> Job {
    let mut out = job(program, host, family, geo);
    attach_token(&mut out, geo, api_v4_token);
    out
}

/// The arguments of one TCP SYN large-packet trace of `host` to `port` with `packet_size` bytes
/// (IP and TCP headers included) over `family`.
#[must_use]
pub fn tcp_args(
    host: &str,
    family: IpFamily,
    geo: bool,
    port: u16,
    packet_size: u16,
) -> Vec<OsString> {
    let family_flag = match family {
        IpFamily::Ipv4 => "-4",
        IpFamily::Ipv6 => "-6",
    };
    let port_str = port.to_string();
    let size_str = packet_size.to_string();
    let mut out: Vec<OsString> = [
        "--traceroute",
        "-j",
        "-M",
        "-C",
        "-g",
        "en",
        "-q",
        "3",
        "-m",
        "30",
        "--timeout",
        "1000",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    if !geo {
        out.push(OsString::from("-d"));
        out.push(OsString::from("disable-geoip"));
    }
    out.push(OsString::from("-T"));
    out.push(OsString::from("-p"));
    out.push(OsString::from(port_str));
    out.push(OsString::from("--psize"));
    out.push(OsString::from(size_str));
    out.push(OsString::from(family_flag));
    out.push(OsString::from(host));
    out
}

/// One TCP SYN large-packet trace by `program`: [`tcp_args`], run as `nobody` from `/` without
/// quoting raw JSON output in logs.
#[must_use]
pub fn tcp_job(
    program: &Path,
    host: &str,
    family: IpFamily,
    geo: bool,
    port: u16,
    packet_size: u16,
) -> Job {
    let mut job = Job::new(
        program,
        tcp_args(host, family, geo, port, packet_size),
        LIMIT,
    );
    job.dir = Some("/".into());
    job.quotable = false;
    job.user = Some(User::NOBODY);
    job
}

/// Like [`tcp_job`], injecting `NEXTTRACE_API_V4_TOKEN` into [`Job::envs`] when `geo` is `true`
/// and `api_v4_token` is non-empty after normalization.
#[must_use]
pub fn tcp_job_with_token(
    program: &Path,
    host: &str,
    family: IpFamily,
    geo: bool,
    port: u16,
    packet_size: u16,
    api_v4_token: Option<&str>,
) -> Job {
    let mut out = tcp_job(program, host, family, geo, port, packet_size);
    attach_token(&mut out, geo, api_v4_token);
    out
}

fn attach_token(job: &mut Job, geo: bool, api_v4_token: Option<&str>) {
    if geo
        && let Some(raw) = api_v4_token
        && let Some(token) = super::normalize_api_v4_token(raw)
    {
        job.envs.push((
            OsString::from(super::API_V4_TOKEN_ENV),
            OsString::from(token),
        ));
    }
}

/// A target to trace over one family: its name, or why the cache server's lookup gave none, plus
/// an optional TCP port when the target list names one for that family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// Which target.
    pub target: Target,
    /// The DNS name or address to trace, or why there is none.
    pub host: Result<String, Unavailable>,
    /// Destination TCP port for a large-packet trace after the ICMP trace, if configured.
    pub tcp_port: Option<u16>,
}

/// What to trace, over each family, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The targets to trace over IPv4.
    pub ipv4: Vec<Planned>,
    /// The targets to trace over IPv6.
    pub ipv6: Vec<Planned>,
}

/// What the result names besides the routes, plus optional child authentication not kept in
/// [`Output`].
#[derive(Clone, PartialEq, Eq)]
pub struct About {
    /// What the configuration chose.
    pub settings: Settings,
    /// Optional NextTrace API v4 token injected into child runs when `settings.geo` is `true`.
    pub api_v4_token: Option<String>,
    /// The ids asked for that no target has.
    pub unknown: Vec<String>,
    /// How the list of exchange ports served.
    pub exchanges: ExchangeList,
}

impl fmt::Debug for About {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("About")
            .field("settings", &self.settings)
            .field(
                "api_v4_token",
                &self.api_v4_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("unknown", &self.unknown)
            .field("exchanges", &self.exchanges)
            .finish()
    }
}

/// Traces each target of `plan` with `program`, IPv4's first, and names each hop at an address of
/// `exchanges` with its exchange. `run` runs a job: the shared runner, or a recording in tests.
pub async fn measure<F, Fut>(
    ctx: &Context<Output>,
    program: &Path,
    plan: Plan,
    about: About,
    exchanges: &Exchanges,
    run: F,
) -> Result<Output, Stop<Failure>>
where
    F: Fn(Job) -> Fut,
    Fut: Future<Output = Result<job::Output, RunError>>,
{
    if plan.ipv4.is_empty() && plan.ipv6.is_empty() {
        return Err(Stop::Skipped(Failure::NoFamily));
    }
    let geo = about.settings.geo;
    let tcp_enabled = about.settings.tcp;
    let packet_size = about.settings.large_packets;
    let token = about
        .api_v4_token
        .as_deref()
        .and_then(super::normalize_api_v4_token);
    let token_ref = token.as_deref();
    let mut output = Output {
        settings: about.settings,
        unknown: about.unknown,
        exchanges: about.exchanges,
        ipv4: Vec::new(),
        ipv6: Vec::new(),
    };
    ctx.publish(&output);
    for (family, planned) in [(IpFamily::Ipv4, plan.ipv4), (IpFamily::Ipv6, plan.ipv6)] {
        for Planned {
            target,
            host,
            tcp_port,
        } in planned
        {
            let route = match &host {
                Err(unavailable) => Route::Unavailable(unavailable.clone()),
                Ok(host) => {
                    ctx.progress(Step::Trace {
                        target: name_of(&target),
                        ipv6: family == IpFamily::Ipv6,
                    });
                    match run(job_with_token(program, host, family, geo, token_ref)).await {
                        Ok(finished) => route_of(&finished, exchanges, token_ref),
                        Err(RunError::Fault(fault)) => Route::Failed(TraceError::Fault(fault)),
                        Err(RunError::Cancelled) => return Err(Stop::Failed(Failure::Cancelled)),
                    }
                }
            };
            let tcp = if tcp_enabled && let (Ok(host), Some(port)) = (&host, tcp_port) {
                ctx.progress(Step::Trace {
                    target: Cow::Owned(format!("{} (TCP)", name_of(&target))),
                    ipv6: family == IpFamily::Ipv6,
                });
                let tcp_route = match run(tcp_job_with_token(
                    program,
                    host,
                    family,
                    geo,
                    port,
                    packet_size,
                    token_ref,
                ))
                .await
                {
                    Ok(finished) => route_of(&finished, exchanges, token_ref),
                    Err(RunError::Fault(fault)) => Route::Failed(TraceError::Fault(fault)),
                    Err(RunError::Cancelled) => return Err(Stop::Failed(Failure::Cancelled)),
                };
                Some(TcpTrace {
                    port,
                    packet_size,
                    route: tcp_route,
                })
            } else {
                None
            };
            let traced = Traced {
                target,
                host: host.ok(),
                route,
                tcp,
            };
            match family {
                IpFamily::Ipv4 => output.ipv4.push(traced),
                IpFamily::Ipv6 => output.ipv6.push(traced),
            }
            ctx.publish(&output);
        }
    }
    let traced = output.ipv4.iter().chain(&output.ipv6).any(|traced| {
        matches!(traced.route, Route::Traced(_))
            || traced
                .tcp
                .as_ref()
                .is_some_and(|tcp| matches!(tcp.route, Route::Traced(_)))
    });
    if !traced {
        return Err(Stop::Failed(Failure::NoRoute));
    }
    Ok(output)
}

/// What a finished run of NextTrace gave: its trace, with the exchanges named, or its error.
fn route_of(finished: &job::Output, exchanges: &Exchanges, token: Option<&str>) -> Route {
    if let Some(mut trace) = parse::trace(&finished.text) {
        for hop in &mut trace.hops {
            for answer in &mut hop.answers {
                answer.exchange = exchanges.get(&answer.address).cloned();
            }
        }
        return Route::Traced(trace);
    }
    let error = match (finished.code, parse::error(&finished.text)) {
        (Some(0), _) => TraceError::Nothing,
        (_, Some(error)) => TraceError::Error(redact_token(error, token)),
        // Its output names the host's own address, so no line of it is kept.
        (Some(code), None) => TraceError::Fault(job::Fault::Exit { code, last: None }),
        (None, None) => TraceError::Fault(job::Fault::Signal { last: None }),
    };
    Route::Failed(error)
}

fn redact_token(error: String, token: Option<&str>) -> String {
    match token {
        Some(secret) if !secret.is_empty() && error.contains(secret) => {
            error.replace(secret, "[REDACTED]")
        }
        _ => error,
    }
}

/// A target's name for the progress log.
fn name_of(target: &Target) -> Cow<'static, str> {
    match target {
        Target::YouTube => Cow::Borrowed("YouTube"),
        Target::Netflix(_) => Cow::Borrowed("Netflix"),
        Target::Listed { name, .. } => Cow::Owned(name.clone()),
    }
}
