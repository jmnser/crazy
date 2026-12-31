//! IPv4 networking: interface setup and a DHCP client.
//!
//! Replies are received on a UDP socket bound to the interface. Requests set the broadcast flag,
//! so servers answer to 255.255.255.255 before the interface has an address.

use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use dhcproto::v4::{DhcpOption, Flags, Message, MessageType, Opcode, OptionCode};
use dhcproto::{Decodable, Decoder, Encodable};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use tracing::{info, warn};

use crate::state::State;

/// A DHCP lease.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lease {
    addr: Ipv4Addr,
    netmask: Ipv4Addr,
    router: Option<Ipv4Addr>,
    dns: Vec<Ipv4Addr>,
    server: Ipv4Addr,
    duration: Duration,
}

/// Brings up loopback. The kernel assigns 127.0.0.1 itself.
pub(crate) fn loopback_up() {
    if let Err(e) = crate::sys::link_up("lo") {
        warn!("bring up lo: {e}");
    }
}

/// Configures `iface` with DHCP and keeps renewing the lease. Never returns.
///
/// With `link`, DHCP waits while it is `false`, such as before Wi-Fi has its keys.
pub(crate) async fn run_dhcp(
    iface: String,
    mut link: Option<watch::Receiver<bool>>,
    state: Arc<State>,
) {
    let mac = loop {
        if let Some(mac) = read_mac(&iface) {
            break mac;
        }
        sleep(Duration::from_secs(1)).await;
    };
    if let Err(e) = crate::sys::link_up(&iface) {
        warn!("bring up {iface}: {e}");
    }
    let socket = loop {
        match bind(&iface) {
            Ok(s) => break s,
            Err(e) => {
                warn!("{iface}: DHCP socket: {e}");
                sleep(Duration::from_secs(5)).await;
            }
        }
    };

    let mut lease: Option<(Lease, Instant)> = None;
    let mut retry = Duration::from_secs(2);
    loop {
        if let Some(link) = &mut link
            && !*link.borrow()
        {
            if link.wait_for(|up| *up).await.is_err() {
                warn!("{iface}: link state lost");
                return;
            }
            retry = Duration::from_secs(2);
        }
        let current = lease.as_ref().filter(|(l, at)| at.elapsed() < l.duration);
        let result = match current {
            Some((l, _)) => {
                request(&socket, &mac, &state.hostname, l.addr, Some(l.server), true).await
            }
            None => acquire(&socket, &mac, &state.hostname).await,
        };
        match result {
            Ok(new) => {
                if lease.as_ref().map(|(l, _)| l) != Some(&new) {
                    apply(&iface, &new, &state);
                }
                let renew = (new.duration / 2).max(Duration::from_secs(30));
                lease = Some((new, Instant::now()));
                retry = Duration::from_secs(2);
                sleep(renew).await;
            }
            Err(e) => {
                warn!("{iface}: DHCP: {e}");
                if current.is_none() {
                    lease = None;
                }
                sleep(retry).await;
                retry = (retry * 2).min(Duration::from_secs(60));
            }
        }
    }
}

/// Reads the MAC address of `iface`.
pub(crate) fn read_mac(iface: &str) -> Option<Vec<u8>> {
    let text = fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    let mac: Option<Vec<u8>> = text
        .trim()
        .split(':')
        .map(|b| u8::from_str_radix(b, 16).ok())
        .collect();
    mac.filter(|m| m.len() == 6)
}

fn bind(iface: &str) -> std::io::Result<UdpSocket> {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    sock.set_reuse_address(true)?;
    sock.set_broadcast(true)?;
    sock.bind_device(Some(iface.as_bytes()))?;
    sock.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 68)).into())?;
    sock.set_nonblocking(true)?;
    UdpSocket::from_std(sock.into())
}

async fn acquire(socket: &UdpSocket, mac: &[u8], hostname: &str) -> Result<Lease, String> {
    let xid = xid();
    let mut discover = message(mac, xid, MessageType::Discover, hostname);
    discover
        .opts_mut()
        .insert(DhcpOption::ParameterRequestList(vec![
            OptionCode::SubnetMask,
            OptionCode::Router,
            OptionCode::DomainNameServer,
        ]));
    let offer = exchange(socket, &discover, xid, MessageType::Offer).await?;
    let server = server_id(&offer).ok_or("offer without server identifier")?;
    request(socket, mac, hostname, offer.yiaddr(), Some(server), false).await
}

async fn request(
    socket: &UdpSocket,
    mac: &[u8],
    hostname: &str,
    addr: Ipv4Addr,
    server: Option<Ipv4Addr>,
    renewing: bool,
) -> Result<Lease, String> {
    let xid = xid();
    let mut req = message(mac, xid, MessageType::Request, hostname);
    if renewing {
        // RFC 2131 4.3.2: a renewing client puts its address in ciaddr, not in option 50.
        req.set_ciaddr(addr);
    } else {
        req.opts_mut().insert(DhcpOption::RequestedIpAddress(addr));
        if let Some(server) = server {
            req.opts_mut().insert(DhcpOption::ServerIdentifier(server));
        }
    }
    req.opts_mut().insert(DhcpOption::ParameterRequestList(vec![
        OptionCode::SubnetMask,
        OptionCode::Router,
        OptionCode::DomainNameServer,
    ]));
    let ack = exchange(socket, &req, xid, MessageType::Ack).await?;
    parse_lease(&ack)
}

fn message(mac: &[u8], xid: u32, kind: MessageType, hostname: &str) -> Message {
    let mut msg = Message::default();
    msg.set_opcode(Opcode::BootRequest)
        .set_xid(xid)
        .set_flags(Flags::default().set_broadcast())
        .set_chaddr(mac);
    msg.opts_mut().insert(DhcpOption::MessageType(kind));
    if !hostname.is_empty() {
        msg.opts_mut()
            .insert(DhcpOption::Hostname(hostname.to_owned()));
    }
    msg
}

/// Sends `msg` up to four times and waits for a reply of type `want` with the same `xid`.
async fn exchange(
    socket: &UdpSocket,
    msg: &Message,
    xid: u32,
    want: MessageType,
) -> Result<Message, String> {
    let bytes = msg.to_vec().map_err(|e| e.to_string())?;
    let dest = SocketAddrV4::new(Ipv4Addr::BROADCAST, 67);
    let mut buf = vec![0u8; 1500];
    for attempt in 0..4u32 {
        socket
            .send_to(&bytes, dest)
            .await
            .map_err(|e| format!("send: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(2 << attempt);
        while let Ok(received) =
            timeout(deadline - Instant::now(), socket.recv_from(&mut buf)).await
        {
            let (n, _) = received.map_err(|e| format!("receive: {e}"))?;
            let Ok(reply) = Message::decode(&mut Decoder::new(&buf[..n])) else {
                continue;
            };
            if reply.xid() != xid || reply.opcode() != Opcode::BootReply {
                continue;
            }
            match reply.opts().msg_type() {
                Some(t) if t == want => return Ok(reply),
                Some(MessageType::Nak) => return Err("server sent NAK".to_owned()),
                _ => {}
            }
        }
    }
    Err(format!("no {want:?} from any server"))
}

fn server_id(msg: &Message) -> Option<Ipv4Addr> {
    match msg.opts().get(OptionCode::ServerIdentifier) {
        Some(DhcpOption::ServerIdentifier(ip)) => Some(*ip),
        _ => None,
    }
}

fn parse_lease(ack: &Message) -> Result<Lease, String> {
    let opts = ack.opts();
    let netmask = match opts.get(OptionCode::SubnetMask) {
        Some(DhcpOption::SubnetMask(m)) => *m,
        _ => Ipv4Addr::new(255, 255, 255, 0),
    };
    let router = match opts.get(OptionCode::Router) {
        Some(DhcpOption::Router(r)) => r.first().copied(),
        _ => None,
    };
    let dns = match opts.get(OptionCode::DomainNameServer) {
        Some(DhcpOption::DomainNameServer(d)) => d.clone(),
        _ => Vec::new(),
    };
    let duration = match opts.get(OptionCode::AddressLeaseTime) {
        Some(DhcpOption::AddressLeaseTime(secs)) => Duration::from_secs(u64::from(*secs)),
        _ => Duration::from_secs(3600),
    };
    let server = server_id(ack).unwrap_or(ack.siaddr());
    if ack.yiaddr().is_unspecified() {
        return Err("ACK without an address".to_owned());
    }
    Ok(Lease {
        addr: ack.yiaddr(),
        netmask,
        router,
        dns,
        server,
        duration,
    })
}

fn apply(iface: &str, lease: &Lease, state: &State) {
    let prefix = u32::from(lease.netmask).leading_ones();
    info!(
        "{iface}: {}/{prefix} via {:?}, DNS {:?}",
        lease.addr, lease.router, lease.dns
    );
    if let Err(e) = crate::sys::set_ipv4(iface, lease.addr, lease.netmask) {
        warn!("{iface}: set address: {e}");
        return;
    }
    if let Some(router) = lease.router
        && let Err(e) = crate::sys::add_default_route(iface, router)
    {
        warn!("{iface}: add default route: {e}");
    }
    if !lease.dns.is_empty() {
        let conf = lease.dns.iter().fold(String::new(), |mut out, d| {
            let _ = writeln!(out, "nameserver {d}");
            out
        });
        if let Err(e) = fs::write("/run/resolv.conf", conf) {
            warn!("write /run/resolv.conf: {e}");
        }
    }
    state.set_address(iface, format!("{}/{prefix}", lease.addr));
}

fn xid() -> u32 {
    let mut buf = [0u8; 4];
    // A predictable xid only weakens spoofing protection, so a failed read is not fatal.
    let _ = fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf));
    u32::from_ne_bytes(buf) ^ std::process::id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ack() {
        let mut ack = Message::default();
        ack.set_opcode(Opcode::BootReply)
            .set_yiaddr(Ipv4Addr::new(10, 0, 2, 15));
        let opts = ack.opts_mut();
        opts.insert(DhcpOption::MessageType(MessageType::Ack));
        opts.insert(DhcpOption::SubnetMask(Ipv4Addr::new(255, 255, 255, 0)));
        opts.insert(DhcpOption::Router(vec![Ipv4Addr::new(10, 0, 2, 2)]));
        opts.insert(DhcpOption::DomainNameServer(vec![Ipv4Addr::new(
            10, 0, 2, 3,
        )]));
        opts.insert(DhcpOption::ServerIdentifier(Ipv4Addr::new(10, 0, 2, 2)));
        opts.insert(DhcpOption::AddressLeaseTime(86400));
        let bytes = ack.to_vec().unwrap();
        let decoded = Message::decode(&mut Decoder::new(&bytes)).unwrap();
        let lease = parse_lease(&decoded).unwrap();
        assert_eq!(lease.addr, Ipv4Addr::new(10, 0, 2, 15));
        assert_eq!(lease.router, Some(Ipv4Addr::new(10, 0, 2, 2)));
        assert_eq!(lease.duration, Duration::from_hours(24));
    }
}
