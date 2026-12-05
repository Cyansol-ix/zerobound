mod punch;
mod registry;
mod relay;
mod server;
mod stun;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::{Context, Result, bail};
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::relay::{
    DEFAULT_RELAY_RATE_CAP_BYTES_PER_SEC, DEFAULT_RELAY_TTL_SECS, DEFAULT_RELAY_UDP_PORT,
};
use crate::server::{SignalServerConfig, start_signal_server};
use crate::stun::{DEFAULT_STUN_PORT_A, DEFAULT_STUN_PORT_B};

const DEFAULT_WS_PORT: u16 = 8443;

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<Option<SignalServerConfig>> {
    let mut ws_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_WS_PORT);
    let mut stun_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let mut stun_ports_arg: Option<String> = None;
    let mut relay_bind =
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_RELAY_UDP_PORT);
    let mut relay_ttl_secs = DEFAULT_RELAY_TTL_SECS;
    let mut relay_rate_cap_bytes_per_sec = DEFAULT_RELAY_RATE_CAP_BYTES_PER_SEC;

    let mut iter = args.into_iter();
    let _bin = iter.next();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "--listen-ws" => {
                let val = iter
                    .next()
                    .context("--listen-ws requires a SocketAddr value (e.g. 0.0.0.0:8443)")?;
                ws_bind = val
                    .parse()
                    .with_context(|| format!("invalid --listen-ws address: {val}"))?;
            }
            "--stun-bind" => {
                let val = iter
                    .next()
                    .context("--stun-bind requires an IP address (e.g. 0.0.0.0)")?;
                stun_ip = val
                    .parse()
                    .with_context(|| format!("invalid --stun-bind IP: {val}"))?;
            }
            "--stun-ports" => {
                let val = iter
                    .next()
                    .context("--stun-ports requires two comma-separated ports or SocketAddrs (e.g. 3478,3479)")?;
                stun_ports_arg = Some(val);
            }
            "--relay-udp" => {
                let val = iter
                    .next()
                    .context("--relay-udp requires a SocketAddr value (e.g. 0.0.0.0:47991)")?;
                relay_bind = val
                    .parse()
                    .with_context(|| format!("invalid --relay-udp address: {val}"))?;
            }
            "--relay-ttl-secs" => {
                let val = iter
                    .next()
                    .context("--relay-ttl-secs requires a positive integer")?;
                relay_ttl_secs = val
                    .parse()
                    .with_context(|| format!("invalid --relay-ttl-secs: {val}"))?;
            }
            "--relay-rate-cap" => {
                let val = iter
                    .next()
                    .context("--relay-rate-cap requires bytes/sec integer")?;
                relay_rate_cap_bytes_per_sec = val
                    .parse()
                    .with_context(|| format!("invalid --relay-rate-cap: {val}"))?;
            }
            other => {
                bail!("unknown CLI argument: {other} (use --help for usage)");
            }
        }
    }

    let (stun_bind_a, stun_bind_b) = match stun_ports_arg {
        Some(raw) => parse_stun_ports(&raw, stun_ip)?,
        None => (
            SocketAddr::new(stun_ip, DEFAULT_STUN_PORT_A),
            SocketAddr::new(stun_ip, DEFAULT_STUN_PORT_B),
        ),
    };

    Ok(Some(SignalServerConfig {
        ws_bind,
        stun_bind_a,
        stun_bind_b,
        relay_bind,
        relay_ttl_secs,
        relay_rate_cap_bytes_per_sec,
    }))
}

fn parse_stun_ports(raw: &str, default_ip: IpAddr) -> Result<(SocketAddr, SocketAddr)> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 2 {
        bail!("--stun-ports expects exactly two comma-separated entries (got '{raw}')");
    }
    let a = parse_port_or_addr(parts[0], default_ip)?;
    let b = parse_port_or_addr(parts[1], default_ip)?;
    Ok((a, b))
}

fn parse_port_or_addr(entry: &str, default_ip: IpAddr) -> Result<SocketAddr> {
    if let Ok(port) = entry.parse::<u16>() {
        return Ok(SocketAddr::new(default_ip, port));
    }
    entry
        .parse::<SocketAddr>()
        .with_context(|| format!("invalid STUN endpoint '{entry}'"))
}

fn print_usage() {
    println!(
        "ZeroBound Signaling, Dual-Port RFC 5780 STUN & Zero-Decrypt Micro-Relay Server\n\n\
         USAGE:\n\
           zb-signal [OPTIONS]\n\n\
         OPTIONS:\n\
           --listen-ws <ADDR>         WebSocket signaling bind address (default: 0.0.0.0:8443)\n\
           --stun-bind <IP>           IP address for STUN ports (default: 0.0.0.0)\n\
           --stun-ports <P1,P2>       Dual RFC 5780 STUN ports or SocketAddrs (default: 3478,3479)\n\
           --relay-udp <ADDR>         Zero-decrypt UDP micro-relay bind address (default: 0.0.0.0:47991)\n\
           --relay-ttl-secs <SECS>    Relay binding TTL in seconds (default: 300)\n\
           --relay-rate-cap <BPS>     Per-session relay byte rate cap (default: 6250000)\n\
           -h, --help                 Print help information"
    );
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let Some(config) = parse_cli_args(std::env::args())? else {
        return Ok(());
    };

    let running = start_signal_server(config).await?;
    info!(
        ws = %running.ws_addr(),
        stun_a = %running.stun_addrs().0,
        stun_b = %running.stun_addrs().1,
        relay = %running.relay_addr(),
        "zb-signal ready; press Ctrl+C to shut down gracefully"
    );

    tokio::signal::ctrl_c()
        .await
        .context("failed to listen for Ctrl+C shutdown signal")?;

    info!("shutdown signal received, draining zb-signal services");
    running.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn parses_cli_flags_for_ws_stun_and_relay() {
        let cfg = parse_cli_args([
            "zb-signal".to_owned(),
            "--listen-ws".to_owned(),
            "127.0.0.1:9443".to_owned(),
            "--stun-bind".to_owned(),
            "127.0.0.1".to_owned(),
            "--stun-ports".to_owned(),
            "13478,13479".to_owned(),
            "--relay-udp".to_owned(),
            "127.0.0.1:48991".to_owned(),
        ])
        .expect("parse args")
        .expect("config");

        assert_eq!(cfg.ws_bind, "127.0.0.1:9443".parse().unwrap());
        assert_eq!(cfg.stun_bind_a, "127.0.0.1:13478".parse().unwrap());
        assert_eq!(cfg.stun_bind_b, "127.0.0.1:13479".parse().unwrap());
        assert_eq!(cfg.relay_bind, "127.0.0.1:48991".parse().unwrap());
    }
}
