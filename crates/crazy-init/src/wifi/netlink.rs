//! A minimal generic netlink client: resolves a family, sends requests that need an
//! acknowledgement and runs dumps.

use std::io::{self, Read as _};
use std::time::Duration;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP: u16 = 0x300;
const GENL_ID_CTRL: u16 = 16;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
/// `nlmsghdr` plus `genlmsghdr`.
const HEADER_LEN: usize = 16 + 4;

/// Netlink attributes of one request.
#[derive(Debug, Default)]
pub(crate) struct Attrs(Vec<u8>);

impl Attrs {
    /// Appends an attribute with raw bytes.
    pub(crate) fn bytes(mut self, kind: u16, data: &[u8]) -> Self {
        let len = u16::try_from(4 + data.len()).unwrap_or(u16::MAX);
        self.0.extend_from_slice(&len.to_ne_bytes());
        self.0.extend_from_slice(&kind.to_ne_bytes());
        self.0.extend_from_slice(data);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        self
    }

    /// Appends a `u8` attribute.
    pub(crate) fn u8(self, kind: u16, value: u8) -> Self {
        self.bytes(kind, &[value])
    }

    /// Appends a native-endian `u32` attribute.
    pub(crate) fn u32(self, kind: u16, value: u32) -> Self {
        self.bytes(kind, &value.to_ne_bytes())
    }

    /// Appends a flag attribute, which has no payload.
    pub(crate) fn flag(self, kind: u16) -> Self {
        self.bytes(kind, &[])
    }

    /// The encoded attributes, for nesting them in another attribute.
    #[cfg(test)]
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// A generic netlink socket bound to one family.
pub(crate) struct Genl {
    sock: socket2::Socket,
    family: u16,
    seq: u32,
}

impl Genl {
    /// Opens a socket and resolves the family `name`, such as `nl80211`.
    pub(crate) fn open(name: &str) -> io::Result<Self> {
        let sock = socket2::Socket::new(
            socket2::Domain::from(libc::AF_NETLINK),
            socket2::Type::RAW,
            Some(socket2::Protocol::from(libc::NETLINK_GENERIC)),
        )?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut genl = Self {
            sock,
            family: GENL_ID_CTRL,
            seq: 0,
        };
        let mut family_name = name.as_bytes().to_vec();
        family_name.push(0);
        let replies = genl.transact(
            NLM_F_ACK,
            CTRL_CMD_GETFAMILY,
            &Attrs::default().bytes(CTRL_ATTR_FAMILY_NAME, &family_name),
        )?;
        genl.family = replies
            .iter()
            .flat_map(|payload| attrs(payload))
            .find(|(kind, data)| *kind == CTRL_ATTR_FAMILY_ID && data.len() == 2)
            .map(|(_, data)| u16::from_ne_bytes([data[0], data[1]]))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no {name} family")))?;
        Ok(genl)
    }

    /// Sends command `cmd` and waits for the kernel's acknowledgement.
    pub(crate) fn request(&mut self, cmd: u8, attrs: &Attrs) -> io::Result<()> {
        self.transact(NLM_F_ACK, cmd, attrs).map(drop)
    }

    /// Sends dump command `cmd` and returns the attribute payloads of all replies.
    pub(crate) fn dump(&mut self, cmd: u8, attrs: &Attrs) -> io::Result<Vec<Vec<u8>>> {
        self.transact(NLM_F_DUMP, cmd, attrs)
    }

    /// Sends a request and returns the attribute payloads of all replies before the
    /// acknowledgement or the end of the dump.
    fn transact(&mut self, flags: u16, cmd: u8, attrs: &Attrs) -> io::Result<Vec<Vec<u8>>> {
        self.seq = self.seq.wrapping_add(1);
        let len = u32::try_from(HEADER_LEN + attrs.0.len())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut msg = Vec::with_capacity(HEADER_LEN + attrs.0.len());
        msg.extend_from_slice(&len.to_ne_bytes());
        msg.extend_from_slice(&self.family.to_ne_bytes());
        msg.extend_from_slice(&(NLM_F_REQUEST | flags).to_ne_bytes());
        msg.extend_from_slice(&self.seq.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.extend_from_slice(&[cmd, 1, 0, 0]);
        msg.extend_from_slice(&attrs.0);
        // Without a destination address, netlink sends to the kernel.
        self.sock.send(&msg)?;

        let mut replies = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = (&self.sock).read(&mut buf)?;
            if let Some(result) = parse_replies(&buf[..n], self.seq, &mut replies) {
                return result.map(|()| replies);
            }
        }
    }
}

/// Collects the payloads of the replies to request `seq` in one datagram. Returns the outcome
/// once the acknowledgement or the end of a dump arrives, both of which carry an errno.
fn parse_replies(mut rest: &[u8], seq: u32, replies: &mut Vec<Vec<u8>>) -> Option<io::Result<()>> {
    while rest.len() >= 16 {
        let len = u32::from_ne_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        let kind = u16::from_ne_bytes([rest[4], rest[5]]);
        let msg_seq = u32::from_ne_bytes([rest[8], rest[9], rest[10], rest[11]]);
        if len < 16 || len > rest.len() {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad netlink message",
            )));
        }
        let body = &rest[16..len];
        rest = &rest[len.next_multiple_of(4).min(rest.len())..];
        if msg_seq != seq {
            continue;
        }
        if kind == NLMSG_ERROR || kind == NLMSG_DONE {
            let code = body
                .get(..4)
                .map_or(0, |b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
            return Some(if code < 0 {
                Err(io::Error::from_raw_os_error(-code))
            } else {
                Ok(())
            });
        }
        if let Some(payload) = body.get(4..) {
            replies.push(payload.to_vec());
        }
    }
    None
}

/// Iterates over the attributes in `buf` as `(type, payload)`.
pub(crate) fn attrs(mut buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let len = usize::from(u16::from_ne_bytes([*buf.first()?, *buf.get(1)?]));
        let kind = u16::from_ne_bytes([*buf.get(2)?, *buf.get(3)?]) & 0x3fff;
        let data = buf.get(4..len)?;
        buf = buf.get(len.next_multiple_of(4)..).unwrap_or_default();
        Some((kind, data))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: u16, seq: u32, body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(16 + body.len()).unwrap();
        let mut msg = [&len.to_ne_bytes()[..], &kind.to_ne_bytes(), &[0, 0]].concat();
        msg.extend_from_slice(&seq.to_ne_bytes());
        msg.extend_from_slice(&[0; 4]);
        msg.extend_from_slice(body);
        msg.resize(msg.len().next_multiple_of(4), 0);
        msg
    }

    #[test]
    fn parses_replies() {
        let mut replies = Vec::new();
        let reply = message(30, 7, &[1, 0, 0, 0, 9, 9]);
        let other = message(30, 6, &[1, 0, 0, 0, 8]);
        let done = message(NLMSG_DONE, 7, &0i32.to_ne_bytes());
        let datagram = [reply, other, done].concat();
        assert!(matches!(
            parse_replies(&datagram, 7, &mut replies),
            Some(Ok(()))
        ));
        assert_eq!(replies, [vec![9, 9]]);

        let failed = message(NLMSG_DONE, 7, &(-95i32).to_ne_bytes());
        let err = parse_replies(&failed, 7, &mut replies)
            .unwrap()
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(95));
        assert!(parse_replies(&message(30, 7, &[1, 0, 0, 0]), 7, &mut replies).is_none());
    }

    #[test]
    fn attributes_round_trip() {
        let encoded = Attrs::default()
            .u8(1, 7)
            .flag(2)
            .bytes(3, b"hello")
            .u32(4, 9);
        assert_eq!(encoded.0.len() % 4, 0);
        let parsed: Vec<_> = attrs(&encoded.0).collect();
        assert_eq!(
            parsed,
            [
                (1, &[7][..]),
                (2, &[][..]),
                (3, &b"hello"[..]),
                (4, &9u32.to_ne_bytes()[..])
            ]
        );
    }
}
