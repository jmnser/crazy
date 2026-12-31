//! A minimal SNTP client (RFC 4330) that sets the clock once the network is up.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::{UdpSocket, lookup_host};
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use crate::state::State;

/// Seconds between the NTP epoch (1900) and the Unix epoch (1970).
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

/// Seconds between syncs.
const SYNC_INTERVAL_SECS: u64 = 3600;
/// Longest wait between retries after failed rounds.
const MAX_RETRY_SECS: u64 = 600;

/// Sets the clock from `servers` and re-syncs every hour. Failed rounds are retried after 30 s,
/// doubling up to 10 minutes, so an offline network does not flood the log. Never returns.
pub(crate) async fn run(servers: Vec<String>, state: Arc<State>) {
    if servers.is_empty() {
        return;
    }
    state.wait_for_network().await;
    let mut retry = 30;
    loop {
        let mut synced = false;
        for server in &servers {
            match query(server).await {
                Ok(now) => {
                    set_clock(now);
                    state.set_clock_synced();
                    synced = true;
                    break;
                }
                Err(e) => warn!("NTP {server}: {e}"),
            }
        }
        if synced {
            retry = 30;
            sleep(Duration::from_secs(SYNC_INTERVAL_SECS)).await;
        } else {
            warn!("no NTP server answered, retrying in {retry} s");
            sleep(Duration::from_secs(retry)).await;
            retry = (retry * 2).min(MAX_RETRY_SECS);
        }
    }
}

async fn query(server: &str) -> Result<Duration, String> {
    let addr = lookup_host((server, 123))
        .await
        .map_err(|e| format!("resolve: {e}"))?
        .find(std::net::SocketAddr::is_ipv4)
        .ok_or("no IPv4 address")?;
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| e.to_string())?;
    let sent = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let request = request_packet(sent);
    socket
        .send_to(&request, addr)
        .await
        .map_err(|e| e.to_string())?;
    let mut buf = [0u8; 48];
    let (n, from) = timeout(Duration::from_secs(5), socket.recv_from(&mut buf))
        .await
        .map_err(|_| "timeout")?
        .map_err(|e| e.to_string())?;
    if from != addr || n < 48 {
        return Err("unexpected reply".to_owned());
    }
    let received = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    parse_reply(&buf, &request[40..48], (received.saturating_sub(sent)) / 2)
}

/// Builds a client request. The transmit timestamp doubles as a nonce that the server echoes.
fn request_packet(now: Duration) -> [u8; 48] {
    let mut packet = [0u8; 48];
    packet[0] = 0x23; // LI 0, version 4, mode 3 (client)
    packet[40..48].copy_from_slice(&to_ntp(now));
    packet
}

/// Returns the current time from a server reply, corrected by half the round trip.
fn parse_reply(reply: &[u8; 48], nonce: &[u8], half_rtt: Duration) -> Result<Duration, String> {
    let mode = reply[0] & 0x7;
    let stratum = reply[1];
    if mode != 4 || stratum == 0 || stratum > 15 {
        return Err(format!("bad reply (mode {mode}, stratum {stratum})"));
    }
    if &reply[24..32] != nonce {
        return Err("reply does not echo our request".to_owned());
    }
    let mut ts = [0u8; 8];
    ts.copy_from_slice(&reply[40..48]);
    from_ntp(ts)
        .map(|t| t + half_rtt)
        .ok_or_else(|| "timestamp before 1970".to_owned())
}

fn to_ntp(unix: Duration) -> [u8; 8] {
    let secs = (unix.as_secs() + NTP_UNIX_OFFSET) & 0xffff_ffff;
    let frac = (u64::from(unix.subsec_nanos()) << 32) / 1_000_000_000;
    ((secs << 32) | frac).to_be_bytes()
}

fn from_ntp(ts: [u8; 8]) -> Option<Duration> {
    let raw = u64::from_be_bytes(ts);
    let secs = (raw >> 32).checked_sub(NTP_UNIX_OFFSET)?;
    let nanos = ((raw & 0xffff_ffff) * 1_000_000_000) >> 32;
    Some(Duration::from_secs(secs) + Duration::from_nanos(nanos))
}

fn set_clock(now: Duration) {
    let ts = nix::sys::time::TimeSpec::from(now);
    match nix::time::clock_settime(nix::time::ClockId::CLOCK_REALTIME, ts) {
        Ok(()) => info!("clock set by NTP"),
        Err(e) => warn!("set clock: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_reply() {
        let sent = Duration::from_secs(1_800_000_123);
        let request = request_packet(sent);
        let mut reply = [0u8; 48];
        reply[0] = 0x24;
        reply[1] = 2;
        reply[24..32].copy_from_slice(&request[40..48]);
        reply[40..48].copy_from_slice(&to_ntp(Duration::from_secs(1_800_000_223)));
        let now = parse_reply(&reply, &request[40..48], Duration::from_millis(10)).unwrap();
        assert_eq!(now.as_secs(), 1_800_000_223);

        reply[24] ^= 1;
        assert!(parse_reply(&reply, &request[40..48], Duration::ZERO).is_err());
    }

    #[test]
    fn ntp_timestamps_round_trip() {
        let t = Duration::new(1_700_000_000, 500_000_000);
        let back = from_ntp(to_ntp(t)).unwrap();
        assert!(back.abs_diff(t) < Duration::from_micros(1));
    }
}
