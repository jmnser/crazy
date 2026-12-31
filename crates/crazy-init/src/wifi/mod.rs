//! Joins a WPA2-Personal network with nl80211 and runs the key handshakes itself, so no
//! external supplicant is needed.
//!
//! The driver associates on `NL80211_CMD_CONNECT`. EAPOL frames go over a packet socket, and
//! the derived keys are installed with `NL80211_CMD_NEW_KEY`. A lost carrier starts over.

mod handshake;
mod netlink;

use std::io;
use std::time::{Duration, Instant};

use crazy_core::config::Wifi;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use self::handshake::{GroupKey, RSN_IE, Reply, Supplicant};
use self::netlink::{Attrs, Genl};
use crate::sys::{self, EapolSocket};

const CMD_NEW_KEY: u8 = 11;
const CMD_SET_STATION: u8 = 18;
const CMD_GET_SCAN: u8 = 32;
const CMD_CONNECT: u8 = 46;
const CMD_DISCONNECT: u8 = 48;
const ATTR_IFINDEX: u16 = 3;
const ATTR_MAC: u16 = 6;
const ATTR_KEY_DATA: u16 = 7;
const ATTR_KEY_IDX: u16 = 8;
const ATTR_KEY_CIPHER: u16 = 9;
const ATTR_KEY_SEQ: u16 = 10;
const ATTR_IE: u16 = 42;
const ATTR_BSS: u16 = 47;
const ATTR_SSID: u16 = 52;
const ATTR_AUTH_TYPE: u16 = 53;
const ATTR_KEY_TYPE: u16 = 55;
const ATTR_STA_FLAGS2: u16 = 67;
const ATTR_CONTROL_PORT: u16 = 68;
const ATTR_PRIVACY: u16 = 70;
const ATTR_CIPHER_SUITES_PAIRWISE: u16 = 73;
const ATTR_CIPHER_SUITE_GROUP: u16 = 74;
const ATTR_WPA_VERSIONS: u16 = 75;
const ATTR_AKM_SUITES: u16 = 76;
const KEYTYPE_GROUP: u32 = 0;
const KEYTYPE_PAIRWISE: u32 = 1;
const WPA_VERSION_2: u32 = 2;
const AUTHTYPE_OPEN_SYSTEM: u32 = 0;
const CIPHER_CCMP: u32 = 0x000f_ac04;
const AKM_PSK: u32 = 0x000f_ac02;
const STA_FLAG_AUTHORIZED: u32 = 1;
const BSS_BSSID: u16 = 1;
const BSS_STATUS: u16 = 9;
const BSS_STATUS_ASSOCIATED: u32 = 1;

/// How long association and the 4-way handshake may take.
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Minimum time between BSS lookups while the access point is unknown.
const LOOKUP_INTERVAL_UNKNOWN: Duration = Duration::from_millis(100);
/// Minimum time between BSS lookups for EAPOL frames from other senders than the access point.
const LOOKUP_INTERVAL_KNOWN: Duration = Duration::from_secs(1);
/// How long the carrier may be lost before init joins again.
const CARRIER_GRACE: Duration = Duration::from_secs(5);

/// Starts joining `wifi` in a background thread. The receiver is `true` while the station is
/// connected and has its keys.
pub(crate) fn spawn(wifi: Wifi) -> watch::Receiver<bool> {
    let (ready, rx) = watch::channel(false);
    let spawned = std::thread::Builder::new()
        .name("wifi".to_owned())
        .spawn(move || run(&wifi, &ready));
    if let Err(e) = spawned {
        warn!("start Wi-Fi thread: {e}");
    }
    rx
}

fn run(wifi: &Wifi, ready: &watch::Sender<bool>) {
    let iface = &wifi.interface;
    let mut pmk = [0u8; 32];
    if hex::decode_to_slice(&wifi.pmk, &mut pmk).is_err() {
        warn!("{iface}: invalid Wi-Fi key in the runtime config");
        return;
    }
    if sys::ifindex(iface).is_err() {
        info!("waiting for {iface}");
        while sys::ifindex(iface).is_err() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    let mut retry = Duration::from_secs(2);
    loop {
        match session(wifi, pmk, ready) {
            Ok(()) => retry = Duration::from_secs(2),
            Err(e) => {
                warn!("{iface}: {e}");
                std::thread::sleep(retry);
                retry = (retry * 2).min(Duration::from_secs(60));
            }
        }
        ready.send_replace(false);
    }
}

/// Joins once and stays until the connection is lost. Returns `Ok` after a connection that
/// worked, so the next attempt starts without delay.
fn session(wifi: &Wifi, pmk: [u8; 32], ready: &watch::Sender<bool>) -> Result<(), String> {
    let iface = &wifi.interface;
    // The index changes when the driver probes the device again, for example after a crash.
    let ifindex = sys::ifindex(iface).map_err(|e| format!("interface index: {e}"))?;
    sys::link_up(iface).map_err(|e| format!("bring up: {e}"))?;
    let own: [u8; 6] = crate::net::read_mac(iface)
        .and_then(|mac| mac.try_into().ok())
        .ok_or("no MAC address")?;
    let mut nl = Genl::open("nl80211").map_err(|e| format!("nl80211: {e}"))?;
    let eapol = EapolSocket::open(ifindex, Duration::from_secs(1))
        .map_err(|e| format!("EAPOL socket: {e}"))?;
    let index = u32::try_from(ifindex).unwrap_or_default();
    // A connection left over from an earlier attempt makes CONNECT fail with EALREADY.
    let _ = nl.request(CMD_DISCONNECT, &Attrs::default().u32(ATTR_IFINDEX, index));
    nl.request(CMD_CONNECT, &connect_attrs(index, &wifi.ssid))
        .map_err(|e| format!("connect to {:?}: {e}", wifi.ssid))?;

    let mut supplicant = Supplicant::new(pmk, own);
    let mut ap: Option<[u8; 6]> = None;
    let mut last_lookup: Option<Instant> = None;
    let mut handshake_warned = false;
    let mut unknown_bss_logged = false;
    let started = Instant::now();
    let mut carrier_lost: Option<Instant> = None;
    let mut buf = vec![0u8; 2048];
    loop {
        match eapol.recv(&mut buf) {
            Ok((n, from)) => {
                // EAPOL frames count only from the associated access point. A new one, after
                // a roam or a re-association, starts the handshake over.
                let interval = if ap.is_none() {
                    LOOKUP_INTERVAL_UNKNOWN
                } else {
                    LOOKUP_INTERVAL_KNOWN
                };
                if ap != Some(from) && last_lookup.is_none_or(|at| at.elapsed() >= interval) {
                    last_lookup = Some(Instant::now());
                    match associated_bss(&mut nl, index) {
                        Ok(Some(bssid)) if Some(bssid) != ap => {
                            ap = Some(bssid);
                            supplicant = Supplicant::new(pmk, own);
                        }
                        Ok(_) => {}
                        // Without the BSS list, trust the first sender of this session.
                        Err(e) if ap.is_none() => {
                            debug!("{iface}: associated BSS: {e}");
                            ap = Some(from);
                        }
                        Err(e) => debug!("{iface}: associated BSS: {e}"),
                    }
                }
                if ap != Some(from) {
                    if ap.is_none() && !unknown_bss_logged {
                        info!(
                            "{iface}: EAPOL from {from:02x?}, but no associated BSS is listed yet"
                        );
                        unknown_bss_logged = true;
                    } else {
                        debug!("{iface}: ignoring EAPOL from {from:02x?}");
                    }
                    continue;
                }
                match supplicant.handle(from, &buf[..n], random_nonce) {
                    Ok(Some(reply)) => {
                        eapol
                            .send(from, &reply.frame)
                            .map_err(|e| format!("send EAPOL: {e}"))?;
                        apply_keys(&mut nl, index, from, &reply)?;
                        if reply.complete && !*ready.borrow() {
                            info!("{iface}: joined {:?}", wifi.ssid);
                            ready.send_replace(true);
                        }
                    }
                    Ok(None) => {}
                    // Forged frames must not flood the log.
                    Err(e) if handshake_warned => debug!("{iface}: handshake: {e}"),
                    Err(e) => {
                        warn!("{iface}: handshake: {e}");
                        handshake_warned = true;
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(format!("receive EAPOL: {e}")),
        }
        let joined = *ready.borrow();
        if !joined && started.elapsed() > JOIN_TIMEOUT {
            return Err(format!("could not join {:?}", wifi.ssid));
        }
        if has_carrier(iface) {
            carrier_lost = None;
        } else if joined {
            let since = *carrier_lost.get_or_insert_with(Instant::now);
            if since.elapsed() > CARRIER_GRACE {
                warn!("{iface}: lost connection to {:?}", wifi.ssid);
                return Ok(());
            }
        }
    }
}

/// Installs the keys of a handshake reply. After the 4-way handshake, it opens the 802.1X
/// port, which the driver kept closed for everything but EAPOL since CONNECT.
fn apply_keys(nl: &mut Genl, ifindex: u32, ap: [u8; 6], reply: &Reply) -> Result<(), String> {
    if let Some(tk) = reply.pairwise {
        install(nl, ifindex, Some(ap), KEYTYPE_PAIRWISE, 0, &tk, &[])?;
    }
    if let Some(GroupKey { idx, key, rsc }) = &reply.group {
        install(nl, ifindex, None, KEYTYPE_GROUP, *idx, key, rsc)?;
    }
    if reply.complete {
        let authorized = 1u32 << STA_FLAG_AUTHORIZED;
        let flags = [authorized.to_ne_bytes(), authorized.to_ne_bytes()].concat();
        let result = nl.request(
            CMD_SET_STATION,
            &Attrs::default()
                .u32(ATTR_IFINDEX, ifindex)
                .bytes(ATTR_MAC, &ap)
                .bytes(ATTR_STA_FLAGS2, &flags),
        );
        // FullMAC drivers open the port themselves. They lack the operation, or their firmware
        // refuses it, which brcmfmac reports as EBADE.
        match result {
            Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EBADE)) => {
                debug!("authorize {ap:02x?}: {e}");
            }
            Err(e) => warn!("authorize {ap:02x?}: {e}"),
            Ok(()) => {}
        }
    }
    Ok(())
}

/// The BSSID that `cfg80211` lists as associated, with `FullMAC` and `mac80211` drivers alike.
/// `Ok(None)` while the interface is not associated.
fn associated_bss(nl: &mut Genl, ifindex: u32) -> io::Result<Option<[u8; 6]>> {
    let bss_list = nl.dump(CMD_GET_SCAN, &Attrs::default().u32(ATTR_IFINDEX, ifindex))?;
    Ok(associated_in(&bss_list))
}

/// Finds the associated BSS in the payloads of a `GET_SCAN` dump.
fn associated_in(bss_list: &[Vec<u8>]) -> Option<[u8; 6]> {
    bss_list.iter().find_map(|payload| {
        let (_, bss) = netlink::attrs(payload).find(|(kind, _)| *kind == ATTR_BSS)?;
        let associated = netlink::attrs(bss)
            .any(|(kind, data)| kind == BSS_STATUS && data == BSS_STATUS_ASSOCIATED.to_ne_bytes());
        let bssid = netlink::attrs(bss).find(|(kind, _)| *kind == BSS_BSSID)?.1;
        associated.then(|| bssid.try_into().ok()).flatten()
    })
}

fn connect_attrs(ifindex: u32, ssid: &str) -> Attrs {
    Attrs::default()
        .u32(ATTR_IFINDEX, ifindex)
        .bytes(ATTR_SSID, ssid.as_bytes())
        .u32(ATTR_AUTH_TYPE, AUTHTYPE_OPEN_SYSTEM)
        .flag(ATTR_PRIVACY)
        .flag(ATTR_CONTROL_PORT)
        .u32(ATTR_WPA_VERSIONS, WPA_VERSION_2)
        .u32(ATTR_CIPHER_SUITES_PAIRWISE, CIPHER_CCMP)
        .u32(ATTR_CIPHER_SUITE_GROUP, CIPHER_CCMP)
        .u32(ATTR_AKM_SUITES, AKM_PSK)
        .bytes(ATTR_IE, &RSN_IE)
}

/// Installs a CCMP key. Pairwise keys name the access point, group keys name none.
fn install(
    nl: &mut Genl,
    ifindex: u32,
    peer: Option<[u8; 6]>,
    kind: u32,
    idx: u8,
    key: &[u8],
    seq: &[u8],
) -> Result<(), String> {
    let mut attrs = Attrs::default()
        .u32(ATTR_IFINDEX, ifindex)
        .bytes(ATTR_KEY_DATA, key)
        .u8(ATTR_KEY_IDX, idx)
        .u32(ATTR_KEY_CIPHER, CIPHER_CCMP)
        .u32(ATTR_KEY_TYPE, kind);
    if let Some(peer) = peer {
        attrs = attrs.bytes(ATTR_MAC, &peer);
    }
    if !seq.is_empty() {
        attrs = attrs.bytes(ATTR_KEY_SEQ, seq);
    }
    nl.request(CMD_NEW_KEY, &attrs)
        .map_err(|e| format!("install key {idx}: {e}"))
}

fn has_carrier(iface: &str) -> bool {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/carrier"))
        .is_ok_and(|s| s.trim() == "1")
}

fn random_nonce() -> Result<[u8; 32], String> {
    let mut nonce = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| io::Read::read_exact(&mut f, &mut nonce))
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(nonce)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bss(bssid: &[u8], status: Option<u32>) -> Vec<u8> {
        let mut inner = Attrs::default().bytes(BSS_BSSID, bssid);
        if let Some(status) = status {
            inner = inner.u32(BSS_STATUS, status);
        }
        Attrs::default()
            .bytes(ATTR_BSS, &inner.into_bytes())
            .into_bytes()
    }

    #[test]
    fn finds_associated_bss() {
        let other = bss(&[1; 6], None);
        let authenticated = bss(&[2; 6], Some(0));
        let short = bss(&[3; 5], Some(BSS_STATUS_ASSOCIATED));
        let associated = bss(&[4; 6], Some(BSS_STATUS_ASSOCIATED));
        assert_eq!(
            associated_in(&[other.clone(), authenticated, short, associated]),
            Some([4; 6])
        );
        assert_eq!(associated_in(&[other]), None);
        assert_eq!(associated_in(&[]), None);
    }

    /// Joins a real access point. Run as root with `CRAZY_WIFI_TEST_IFACE`, `_SSID` and `_PMK`
    /// set, for example against hostapd on a `mac80211_hwsim` radio. The station stays
    /// connected for `CRAZY_WIFI_TEST_HOLD` seconds so traffic can be checked meanwhile.
    #[test]
    #[ignore = "needs root, a wireless interface and an access point"]
    fn joins_access_point() {
        let env = |name: &str| std::env::var(format!("CRAZY_WIFI_TEST_{name}")).unwrap();
        let mut joined = spawn(Wifi {
            interface: env("IFACE"),
            ssid: env("SSID"),
            pmk: env("PMK"),
        });
        let start = Instant::now();
        while !*joined.borrow_and_update() {
            assert!(start.elapsed() < JOIN_TIMEOUT, "did not join");
            std::thread::sleep(Duration::from_millis(100));
        }
        let hold = env("HOLD").parse().unwrap();
        std::thread::sleep(Duration::from_secs(hold));
        assert!(*joined.borrow(), "lost the connection");
    }
}
