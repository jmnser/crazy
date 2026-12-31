//! The supplicant side of the WPA2-Personal 4-way and group key handshakes (IEEE 802.11-2020
//! 12.7.6 and 12.7.7), for CCMP with key descriptor version 2 (HMAC-SHA1 MIC, AES key wrap).

use aes_kw::KeyInit as _;
use hmac::{Hmac, Mac as _};
use sha1::Sha1;

/// The RSN element this station sends: RSN version 1, CCMP group and pairwise cipher, PSK.
pub(crate) const RSN_IE: [u8; 22] = [
    0x30, 20, 1, 0, 0x00, 0x0f, 0xac, 4, 1, 0, 0x00, 0x0f, 0xac, 4, 1, 0, 0x00, 0x0f, 0xac, 2, 0, 0,
];

const KEY_DESC_VERSION: u16 = 2;
const PAIRWISE: u16 = 1 << 3;
const INSTALL: u16 = 1 << 6;
const ACK: u16 = 1 << 7;
const MIC: u16 = 1 << 8;
const SECURE: u16 = 1 << 9;
const ENCRYPTED: u16 = 1 << 12;

/// Offsets in an EAPOL-Key frame, counted from the start of the EAPOL header.
const KEY_INFO: usize = 5;
const REPLAY: usize = 9;
const NONCE: usize = 17;
const RSC: usize = 65;
const MIC_AT: usize = 81;
const DATA_LEN: usize = 97;
const DATA: usize = 99;

/// A key to install in the driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupKey {
    /// Key index, 1 to 3.
    pub idx: u8,
    /// The CCMP temporal key.
    pub key: Vec<u8>,
    /// The receive sequence counter the key starts at, little endian.
    pub rsc: [u8; 6],
}

/// What the station does after a frame from the access point.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Reply {
    /// EAPOL frame to send back.
    pub frame: Vec<u8>,
    /// Pairwise CCMP key to install, after the frame is sent.
    pub pairwise: Option<[u8; 16]>,
    /// Group key to install.
    pub group: Option<GroupKey>,
    /// Whether this completes the 4-way handshake.
    pub complete: bool,
}

/// Pairwise transient key: key confirmation key, key encryption key and temporal key.
#[derive(Clone)]
struct Ptk([u8; 48]);

impl Ptk {
    fn kck(&self) -> &[u8] {
        &self.0[..16]
    }

    fn kek(&self) -> &[u8] {
        &self.0[16..32]
    }

    fn tk(&self) -> [u8; 16] {
        let mut tk = [0u8; 16];
        tk.copy_from_slice(&self.0[32..]);
        tk
    }
}

/// Handshake state for one association.
pub(crate) struct Supplicant {
    pmk: [u8; 32],
    own: [u8; 6],
    anonce: Option<[u8; 32]>,
    snonce: [u8; 32],
    /// PTK derived from message 1, confirmed by a valid message 3.
    candidate: Option<Ptk>,
    ptk: Option<Ptk>,
    replay: Option<u64>,
    installed_tk: Option<[u8; 16]>,
    installed_gtk: Option<Vec<u8>>,
}

impl Supplicant {
    /// Starts a handshake for station address `own` with the pairwise master key `pmk`.
    pub(crate) fn new(pmk: [u8; 32], own: [u8; 6]) -> Self {
        Self {
            pmk,
            own,
            anonce: None,
            snonce: [0; 32],
            candidate: None,
            ptk: None,
            replay: None,
            installed_tk: None,
            installed_gtk: None,
        }
    }

    /// Handles an EAPOL frame from access point `aa`. `nonce` returns a fresh random nonce and
    /// is called once per 4-way handshake. Returns `Ok(None)` for frames that need no answer, and
    /// an error for invalid ones.
    pub(crate) fn handle(
        &mut self,
        aa: [u8; 6],
        frame: &[u8],
        nonce: impl FnOnce() -> Result<[u8; 32], String>,
    ) -> Result<Option<Reply>, String> {
        if frame.len() < DATA || frame[1] != 3 || frame[4] != 2 {
            return Ok(None);
        }
        let body_len = usize::from(u16::from_be_bytes([frame[2], frame[3]]));
        let frame = frame
            .get(..4 + body_len)
            .filter(|f| f.len() >= DATA)
            .ok_or("truncated EAPOL frame")?;
        let info = u16::from_be_bytes([frame[KEY_INFO], frame[KEY_INFO + 1]]);
        if info & 7 != KEY_DESC_VERSION {
            return Err(format!("unsupported key descriptor version {}", info & 7));
        }
        let counter = u64::from_be_bytes(field(frame, REPLAY));
        if self.replay.is_some_and(|last| counter <= last) {
            return Ok(None);
        }
        let data_len = usize::from(u16::from_be_bytes([frame[DATA_LEN], frame[DATA_LEN + 1]]));
        let data = frame
            .get(DATA..DATA + data_len)
            .ok_or("truncated key data")?;

        if info & PAIRWISE != 0 && info & ACK != 0 && info & MIC == 0 {
            // Message 1: derive a PTK candidate and answer with message 2.
            let anonce: [u8; 32] = field(frame, NONCE);
            // A retransmitted message 1 keeps the nonce, a new handshake gets a new one.
            if self.anonce != Some(anonce) {
                self.snonce = nonce()?;
                self.anonce = Some(anonce);
            }
            let ptk = derive_ptk(&self.pmk, aa, self.own, &anonce, &self.snonce);
            let reply = key_frame(PAIRWISE | MIC, counter, &self.snonce, &RSN_IE, ptk.kck());
            self.candidate = Some(ptk);
            return Ok(Some(Reply {
                frame: reply,
                ..Reply::default()
            }));
        }

        if info & PAIRWISE != 0 && info & (ACK | MIC | INSTALL) == ACK | MIC | INSTALL {
            // Message 3: confirm the candidate, take the group key, answer with message 4.
            let ptk = self.candidate.clone().ok_or("message 3 before message 1")?;
            if Some(field(frame, NONCE)) != self.anonce {
                return Err("message 3 with a different ANonce".to_owned());
            }
            verify_mic(frame, ptk.kck())?;
            if info & ENCRYPTED == 0 {
                return Err("message 3 without encrypted key data".to_owned());
            }
            let plain = unwrap(ptk.kek(), data)?;
            let group = gtk(&plain, field(frame, RSC))?;
            self.replay = Some(counter);
            let reply = key_frame(PAIRWISE | MIC | SECURE, counter, &[0; 32], &[], ptk.kck());
            let tk = ptk.tk();
            let pairwise = (self.installed_tk != Some(tk)).then_some(tk);
            self.installed_tk = Some(tk);
            self.ptk = Some(ptk);
            return Ok(Some(Reply {
                frame: reply,
                pairwise,
                group: self.new_group_key(group),
                complete: true,
            }));
        }

        if info & PAIRWISE == 0 && info & (ACK | MIC | SECURE) == ACK | MIC | SECURE {
            // Group key message 1: take the new group key, answer with message 2.
            let ptk = self
                .ptk
                .clone()
                .ok_or("group key message before the 4-way handshake")?;
            verify_mic(frame, ptk.kck())?;
            let plain = unwrap(ptk.kek(), data)?;
            let group = gtk(&plain, field(frame, RSC))?;
            self.replay = Some(counter);
            let reply = key_frame(MIC | SECURE, counter, &[0; 32], &[], ptk.kck());
            return Ok(Some(Reply {
                frame: reply,
                group: self.new_group_key(group),
                ..Reply::default()
            }));
        }
        Ok(None)
    }

    /// Returns the group key unless it is already installed: reinstalling a key resets its
    /// replay counter.
    fn new_group_key(&mut self, group: GroupKey) -> Option<GroupKey> {
        if self.installed_gtk.as_ref() == Some(&group.key) {
            return None;
        }
        self.installed_gtk = Some(group.key.clone());
        Some(group)
    }
}

fn field<const N: usize>(frame: &[u8], at: usize) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(&frame[at..at + N]);
    out
}

fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).unwrap_or_else(|_| unreachable!());
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// The PRF of IEEE 802.11-2020 12.7.1.2, filling `out`.
fn prf(key: &[u8], label: &[u8], data: &[u8], out: &mut [u8]) {
    for (i, chunk) in (0u8..).zip(out.chunks_mut(20)) {
        let block = hmac_sha1(key, &[label, &[0], data, &[i]]);
        chunk.copy_from_slice(&block[..chunk.len()]);
    }
}

fn derive_ptk(pmk: &[u8], aa: [u8; 6], spa: [u8; 6], anonce: &[u8], snonce: &[u8]) -> Ptk {
    let (mac_lo, mac_hi) = if aa < spa { (aa, spa) } else { (spa, aa) };
    let (nonce_lo, nonce_hi) = if anonce < snonce {
        (anonce, snonce)
    } else {
        (snonce, anonce)
    };
    let data = [&mac_lo[..], &mac_hi, nonce_lo, nonce_hi].concat();
    let mut ptk = [0u8; 48];
    prf(pmk, b"Pairwise key expansion", &data, &mut ptk);
    Ptk(ptk)
}

/// Builds an EAPOL-Key frame from the station, with its MIC.
fn key_frame(info: u16, replay: u64, nonce: &[u8; 32], data: &[u8], kck: &[u8]) -> Vec<u8> {
    let data_len = u16::try_from(data.len()).unwrap_or(u16::MAX);
    let body_len = u16::try_from(DATA - 4 + data.len()).unwrap_or(u16::MAX);
    let mut frame = vec![0u8; DATA];
    frame[0] = 1; // 802.1X-2001, which every access point accepts.
    frame[1] = 3; // EAPOL-Key.
    frame[2..4].copy_from_slice(&body_len.to_be_bytes());
    frame[4] = 2; // RSN key descriptor.
    frame[KEY_INFO..KEY_INFO + 2].copy_from_slice(&(info | KEY_DESC_VERSION).to_be_bytes());
    frame[REPLAY..REPLAY + 8].copy_from_slice(&replay.to_be_bytes());
    frame[NONCE..NONCE + 32].copy_from_slice(nonce);
    frame[DATA_LEN..DATA].copy_from_slice(&data_len.to_be_bytes());
    frame.extend_from_slice(data);
    let mic = hmac_sha1(kck, &[&frame]);
    frame[MIC_AT..MIC_AT + 16].copy_from_slice(&mic[..16]);
    frame
}

fn verify_mic(frame: &[u8], kck: &[u8]) -> Result<(), String> {
    let mut zeroed = frame.to_vec();
    zeroed[MIC_AT..MIC_AT + 16].fill(0);
    let mut mac = Hmac::<Sha1>::new_from_slice(kck).map_err(|e| e.to_string())?;
    mac.update(&zeroed);
    mac.verify_truncated_left(&frame[MIC_AT..MIC_AT + 16])
        .map_err(|_| "bad MIC, check the Wi-Fi passphrase".to_owned())
}

fn unwrap(kek: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    let kw = aes_kw::KwAes128::new_from_slice(kek).map_err(|e| e.to_string())?;
    let mut out = vec![0u8; data.len().saturating_sub(aes_kw::IV_LEN)];
    let len = kw
        .unwrap_key(data, &mut out)
        .map_err(|e| format!("unwrap key data: {e}"))?
        .len();
    out.truncate(len);
    Ok(out)
}

/// Finds the GTK key data encapsulation (IEEE 802.11-2020 12.7.2) in decrypted key data.
fn gtk(data: &[u8], rsc: [u8; 8]) -> Result<GroupKey, String> {
    let mut rest = data;
    while let [kind, len, tail @ ..] = rest {
        let len = usize::from(*len);
        if *kind == 0xdd && len == 0 {
            break; // Padding.
        }
        let body = tail.get(..len).ok_or("truncated key data element")?;
        if *kind == 0xdd && len >= 6 && body[..4] == [0x00, 0x0f, 0xac, 1] {
            let idx = body[4] & 3;
            if idx == 0 || body.len() != 6 + 16 {
                return Err("invalid group key".to_owned());
            }
            let mut seq = [0u8; 6];
            seq.copy_from_slice(&rsc[..6]);
            return Ok(GroupKey {
                idx,
                key: body[6..].to_vec(),
                rsc: seq,
            });
        }
        rest = &tail[len..];
    }
    Err("no group key in message".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AA: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const SPA: [u8; 6] = [2, 0, 0, 0, 0, 2];

    #[test]
    fn prf_matches_ieee_test_vector() {
        // IEEE 802.11-2020 J.3.2, test case 1.
        let mut out = [0u8; 64];
        prf(&[0x0b; 20], b"prefix", b"Hi There", &mut out);
        assert_eq!(
            hex::encode(out),
            "bcd4c650b30b9684951829e0d75f9d54b862175ed9f00606e17d8da35402ffee\
             75df78c3d31e0f889f012120c0862beb67753e7439ae242edb8373698356cf5a"
        );
    }

    /// Builds a frame from the access point, as an authenticator would.
    fn ap_frame(info: u16, replay: u64, nonce: &[u8; 32], data: &[u8], kck: &[u8]) -> Vec<u8> {
        let mut frame = key_frame(info | ACK, replay, nonce, data, kck);
        if info & MIC == 0 {
            frame[MIC_AT..MIC_AT + 16].fill(0);
        }
        frame
    }

    fn wrapped_gtk(kek: &[u8], idx: u8, gtk: &[u8]) -> Vec<u8> {
        let mut plain = vec![
            0xdd,
            6 + u8::try_from(gtk.len()).unwrap(),
            0,
            0x0f,
            0xac,
            1,
            idx,
            0,
        ];
        plain.extend_from_slice(gtk);
        plain.extend_from_slice(&[0xdd, 0]);
        plain.resize(plain.len().next_multiple_of(8), 0);
        let kw = aes_kw::KwAes128::new_from_slice(kek).unwrap();
        let mut out = vec![0u8; plain.len() + 8];
        kw.wrap_key(&plain, &mut out).unwrap();
        out
    }

    fn no_nonce() -> Result<[u8; 32], String> {
        Err("unexpected nonce request".to_owned())
    }

    #[test]
    fn ignores_malformed_frames() {
        let mut sta = Supplicant::new([7; 32], SPA);
        for body_len in [0u16, 94, 95, 200] {
            let mut frame = ap_frame(PAIRWISE, 1, &[1; 32], &[], &[]);
            frame[2..4].copy_from_slice(&body_len.to_be_bytes());
            let _ = sta.handle(AA, &frame, || Ok([9; 32]));
        }
        let mut long_data = ap_frame(PAIRWISE, 1, &[1; 32], &[], &[]);
        long_data[DATA_LEN..DATA].copy_from_slice(&500u16.to_be_bytes());
        assert!(sta.handle(AA, &long_data, || Ok([9; 32])).is_err());
        assert_eq!(sta.handle(AA, &[1, 3, 0], no_nonce), Ok(None));
    }

    #[test]
    fn completes_handshakes() {
        let pmk = [7u8; 32];
        let anonce = [1u8; 32];
        let mut sta = Supplicant::new(pmk, SPA);

        let msg2 = sta
            .handle(
                AA,
                &ap_frame(PAIRWISE, 1, &anonce, &[], &[]),
                || Ok([9; 32]),
            )
            .unwrap()
            .unwrap();
        assert_eq!(&msg2.frame[NONCE..NONCE + 32], &[9; 32]);
        assert_eq!(&msg2.frame[DATA..], &RSN_IE);
        let ptk = derive_ptk(&pmk, AA, SPA, &anonce, &[9; 32]);
        verify_mic(&msg2.frame, ptk.kck()).unwrap();

        let gtk = [5u8; 16];
        let msg3 = ap_frame(
            PAIRWISE | MIC | INSTALL | SECURE | ENCRYPTED,
            2,
            &anonce,
            &wrapped_gtk(ptk.kek(), 1, &gtk),
            ptk.kck(),
        );
        let msg4 = sta.handle(AA, &msg3, no_nonce).unwrap().unwrap();
        assert!(msg4.complete);
        assert_eq!(msg4.pairwise, Some(ptk.tk()));
        assert_eq!(
            msg4.group.as_ref().map(|g| (g.idx, &g.key[..])),
            Some((1, &gtk[..]))
        );
        verify_mic(&msg4.frame, ptk.kck()).unwrap();

        // A replayed message 3 is dropped. A retransmitted one with a new counter is answered
        // without reinstalling the keys.
        assert_eq!(sta.handle(AA, &msg3, no_nonce).unwrap(), None);
        let mut again = msg3.clone();
        again[REPLAY + 7] = 3;
        let mic = hmac_sha1(
            ptk.kck(),
            &[&{
                let mut z = again.clone();
                z[MIC_AT..MIC_AT + 16].fill(0);
                z
            }],
        );
        again[MIC_AT..MIC_AT + 16].copy_from_slice(&mic[..16]);
        let reply = sta.handle(AA, &again, no_nonce).unwrap().unwrap();
        assert_eq!((reply.pairwise, reply.group), (None, None));

        let new_gtk = [6u8; 16];
        let group1 = ap_frame(
            MIC | SECURE | ENCRYPTED,
            4,
            &[0; 32],
            &wrapped_gtk(ptk.kek(), 2, &new_gtk),
            ptk.kck(),
        );
        let group2 = sta.handle(AA, &group1, no_nonce).unwrap().unwrap();
        assert_eq!(
            group2.group.map(|g| (g.idx, g.key)),
            Some((2, new_gtk.to_vec()))
        );
        verify_mic(&group2.frame, ptk.kck()).unwrap();
    }

    #[test]
    fn rejects_wrong_passphrase() {
        let anonce = [1u8; 32];
        let mut sta = Supplicant::new([8u8; 32], SPA);
        sta.handle(
            AA,
            &ap_frame(PAIRWISE, 1, &anonce, &[], &[]),
            || Ok([9; 32]),
        )
        .unwrap();
        let ptk = derive_ptk(&[7u8; 32], AA, SPA, &anonce, &[9; 32]);
        let msg3 = ap_frame(
            PAIRWISE | MIC | INSTALL | SECURE | ENCRYPTED,
            2,
            &anonce,
            &wrapped_gtk(ptk.kek(), 1, &[5; 16]),
            ptk.kck(),
        );
        assert!(sta.handle(AA, &msg3, no_nonce).is_err());
    }
}
