//! Tonaria relay server: one UDP socket, on-demand rooms, fan-out relay.
//!
//! Pure registry logic lives in [`room`]; this file only wires tokio I/O.
//! Cursor coordinates are sensitive telemetry and are never logged.

mod auth;
mod relay;
mod room;

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Process start, for monotonic packet timestamps.
static START: OnceLock<Instant> = OnceLock::new();

/// Monotonic milliseconds since process start.
fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Parse `--bind ADDR` (default `0.0.0.0:9000`).
fn parse_bind(args: &[String]) -> Result<SocketAddr, String> {
    let mut bind: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--bind" {
            bind = Some(
                iter.next()
                    .ok_or("--bind requires an address argument")?
                    .clone(),
            );
        } else {
            return Err(format!("unknown argument: {arg}"));
        }
    }
    let addr = bind.unwrap_or_else(|| "0.0.0.0:9000".to_string());
    addr.parse::<SocketAddr>()
        .map_err(|err| format!("invalid --bind address '{addr}': {err}"))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bind = parse_bind(&std::env::args().skip(1).collect::<Vec<_>>())?;
    let socket = tokio::net::UdpSocket::bind(bind).await?;
    eprintln!("tonaria-server listening on {bind}");

    let mut registry = room::Registry::new();
    let mut sweep = tokio::time::interval(Duration::from_secs(5));
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut buf = [0u8; 2048];

    loop {
        tokio::select! {
            received = socket.recv_from(&mut buf) => match received {
                Ok((len, from)) => {
                    let actions = registry.handle_packet(from, &buf[..len], now_ms());
                    relay::dispatch(&socket, actions).await;
                }
                Err(err) => eprintln!("udp recv error: {err}"),
            },
            _ = sweep.tick() => {
                let actions = registry.sweep(now_ms());
                relay::dispatch(&socket, actions).await;
                if registry.peer_count() > 0 {
                    eprintln!(
                        "rooms={} peers={}",
                        registry.room_count(),
                        registry.peer_count()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bind_defaults() {
        let addr = parse_bind(&[]).expect("default bind");
        assert_eq!(addr.to_string(), "0.0.0.0:9000");
    }

    #[test]
    fn parse_bind_explicit() {
        let addr = parse_bind(&["--bind".to_string(), "127.0.0.1:1234".to_string()])
            .expect("explicit bind");
        assert_eq!(addr.port(), 1234);
    }

    #[test]
    fn parse_bind_rejects_bad_input() {
        assert!(parse_bind(&["--bind".to_string()]).is_err());
        assert!(parse_bind(&["--nope".to_string()]).is_err());
        assert!(parse_bind(&["--bind".to_string(), "not-an-address".to_string()]).is_err());
    }

    #[test]
    fn now_ms_is_monotonic() {
        let first = now_ms();
        let second = now_ms();
        assert!(second >= first);
    }
}
