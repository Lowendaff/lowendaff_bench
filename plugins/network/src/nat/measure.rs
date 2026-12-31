//! Multi-server fallback orchestration for `network.nat`.

use std::borrow::Cow;
use std::time::Duration;

use bench_api::Context;
use bench_api::NatStunOutcome;
use bench_api::NatStunSpec;
use bench_api::NetError;
use bench_api::Step;
use bench_api::Stop;

use super::parse;
use super::parse::CandidateServer;
use super::result::Failure;
use super::result::Output;
use super::result::Settings;

/// Executes RFC 5780 STUN NAT discovery across `candidates`, stopping at the first server that
/// advertises a valid dual-IP, dual-port `OTHER-ADDRESS` and completes the probe.
pub async fn measure(
    ctx: &Context<Output>,
    settings: Settings,
    candidates: &[CandidateServer],
) -> Result<Output, Stop<Failure>> {
    if ctx.cancel_token().is_cancelled() {
        return Err(Stop::Failed(Failure::Cancelled));
    }
    if !ctx.host().network.ipv4.reachable() {
        return Err(Stop::Skipped(Failure::NoIpv4));
    }

    let timeout = Duration::from_millis(u64::from(settings.timeout_ms.max(50)));
    let retries = settings.retries.clamp(1, 4);

    let mut saw_udp_timeout = false;
    let mut saw_unsupported = false;
    let mut last_transport: Option<String> = None;

    for server in candidates {
        if ctx.cancel_token().is_cancelled() {
            return Err(Stop::Failed(Failure::Cancelled));
        }
        let label = server.label();
        ctx.progress(Step::Nat {
            server: Cow::Owned(label.clone()),
        });
        let spec = NatStunSpec {
            host: server.host.clone(),
            port: server.port,
            allow_local: server.allow_local,
            timeout,
            retries,
        };
        match ctx.nat_stun(&spec).await {
            Ok(NatStunOutcome::Probed(raw)) => {
                if !parse::is_valid_rfc5780_pair(&raw, server.allow_local) {
                    saw_unsupported = true;
                    continue;
                }
                let out = parse::classify(settings, label, &raw);
                ctx.publish(&out);
                return Ok(out);
            }
            Ok(NatStunOutcome::UnsupportedServer) => {
                saw_unsupported = true;
            }
            Ok(NatStunOutcome::Unreachable) | Err(NetError::TimedOut) => {
                saw_udp_timeout = true;
            }
            Err(NetError::Cancelled) => return Err(Stop::Failed(Failure::Cancelled)),
            Err(NetError::NoAddress) => {
                last_transport = Some(format!("{} has no IPv4 address", server.host));
            }
            Err(NetError::NoResolver) => {
                last_transport = Some("no DNS resolver available".to_owned());
            }
            Err(NetError::Transport(why)) => {
                last_transport = Some(why);
            }
        }
    }

    if saw_unsupported && !saw_udp_timeout {
        return Err(Stop::Failed(Failure::NoRfc5780Server));
    }
    if saw_udp_timeout {
        let out = parse::udp_blocked(settings);
        ctx.publish(&out);
        return Ok(out);
    }
    Err(Stop::Failed(Failure::Transport(
        last_transport.unwrap_or_else(|| "no STUN server configured".to_owned()),
    )))
}
