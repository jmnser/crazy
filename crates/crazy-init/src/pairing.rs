//! Pairing for a device without an access token. Init prints a one-time code on its consoles,
//! and `crazy pair` sends the code with the SHA-256 of a new token. Only someone who can see a
//! console can set the token, and the token itself does not cross the network.

use std::collections::HashMap;
use std::io::Write as _;
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::state::{State, lock};

/// Code characters, without the easily confused 0, O, 1 and I. Eight of them give 40 bits.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;
/// Longest wait between a client's attempts after wrong codes. The wait doubles from one
/// second, so guessing 40 bits takes far longer than any device stays unpaired.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Clients whose wrong attempts are remembered. Clients beyond it share one more entry and its
/// wait, so many addresses cannot guess faster.
const MAX_CLIENTS: usize = 256;
/// How often the code is printed again, for consoles attached after boot.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(60);

/// Why a pairing request was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PairError {
    /// The device already has a token.
    Paired,
    WrongCode,
    /// An attempt came before the wait after a wrong code ended.
    TooSoon,
    /// `token_sha256` is not 64 hex digits.
    BadHash,
}

/// The pairing code of this boot and the wrong attempts against it, per client. The code never
/// changes, so nobody can make the one on the console stale. A host that shares the owner's
/// wait, through the overflow entry or the same IPv6 /64, can block pairing while it keeps
/// guessing; `token.txt` always works.
#[derive(Debug)]
pub(crate) struct Code {
    value: String,
    clients: HashMap<IpAddr, Attempts>,
}

#[derive(Debug, Clone, Copy)]
struct Attempts {
    failures: u32,
    next: Instant,
}

impl Code {
    /// Draws a code from the kernel's random pool. `None` if that fails, which disables pairing
    /// rather than risk a guessable code.
    pub(crate) fn new() -> Option<Self> {
        let mut bytes = [0u8; CODE_LEN];
        if let Err(e) = getrandom::fill(&mut bytes) {
            warn!("no pairing code: {e}");
            return None;
        }
        let code = bytes
            .iter()
            .map(|b| char::from(ALPHABET[usize::from(b % 32)]))
            .collect();
        Some(Self {
            value: code,
            clients: HashMap::new(),
        })
    }

    /// The code as printed, such as `K7QM-3XPA`.
    fn display(&self) -> String {
        format!("{}-{}", &self.value[..4], &self.value[4..])
    }

    /// Compares in constant time, ignoring case, dashes and spaces.
    fn matches(&self, given: &str) -> bool {
        let given: Vec<u8> = given
            .bytes()
            .filter(|b| !matches!(b, b'-' | b' '))
            .map(|b| b.to_ascii_uppercase())
            .collect();
        given.len() == self.value.len()
            && given
                .iter()
                .zip(self.value.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    }
}

/// Sets the token hash if `code`, sent by `client`, is the current pairing code.
pub(crate) fn pair(
    state: &State,
    client: IpAddr,
    code: &str,
    token_sha256: &str,
) -> Result<(), PairError> {
    let mut token = state.token_sha256_mut();
    if !token.is_empty() {
        return Err(PairError::Paired);
    }
    if token_sha256.len() != 64 || !token_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PairError::BadHash);
    }
    let mut pairing = lock(&state.pairing);
    let Some(current) = pairing.as_mut() else {
        return Err(PairError::WrongCode);
    };
    let now = Instant::now();
    // A client is forgotten once it has made no mistake for ten maximum waits.
    current
        .clients
        .retain(|_, a| now < a.next + 10 * MAX_BACKOFF);
    let mut client = client_key(client);
    if current.clients.len() >= MAX_CLIENTS && !current.clients.contains_key(&client) {
        client = IpAddr::from([0, 0, 0, 0]);
    }
    if current.clients.get(&client).is_some_and(|a| now < a.next) {
        return Err(PairError::TooSoon);
    }
    if !current.matches(code) {
        let attempts = current.clients.entry(client).or_insert(Attempts {
            failures: 0,
            next: now,
        });
        attempts.failures = attempts.failures.saturating_add(1);
        attempts.next =
            now + Duration::from_secs(1 << (attempts.failures - 1).min(6)).min(MAX_BACKOFF);
        return Err(PairError::WrongCode);
    }
    let hash = token_sha256.to_ascii_lowercase();
    let stored = (state.token_store.as_ref())
        .map(|store| crate::system::write_synced(store, hash.as_bytes()));
    match stored {
        Some(Ok(())) => info!("paired, the access token is stored"),
        Some(Err(e)) => warn!("store the access token: {e}, it holds for this boot only"),
        None => warn!("paired without a persistent partition, the token holds for this boot only"),
    }
    *token = hash;
    *pairing = None;
    Ok(())
}

/// The key a client's attempts count against: an IPv4 address, or the /64 network of an IPv6
/// address, which one host can fill with addresses.
fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or_else(
            || IpAddr::from((v6.to_bits() >> 64 << 64).to_be_bytes()),
            IpAddr::V4,
        ),
        IpAddr::V4(_) => ip,
    }
}

/// Prints the pairing code with the command that uses it until the device is paired. Init logs
/// to the last `console=` only, so the line also goes to the screen.
pub(crate) async fn announce(state: Arc<State>) {
    loop {
        let Some(code) = lock(&state.pairing).as_ref().map(Code::display) else {
            return;
        };
        let mut address = state
            .addresses()
            .first()
            .and_then(|a| a.split('/').next().map(str::to_owned))
            .unwrap_or_else(|| state.hostname.clone());
        let port = state.config.http.listen.port();
        if port != 80 {
            address = format!("{address}:{port}");
        }
        let line = format!("pairing code {code}, pair with: crazy pair -a {address} {code}");
        info!("{line}");
        // Non-blocking, so a screen stopped with Ctrl-S or Scroll Lock cannot stall init.
        let screen = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open("/dev/tty1");
        if let Ok(mut screen) = screen {
            let _ = screen.write(format!("{line}\n").as_bytes());
        }
        tokio::time::sleep(ANNOUNCE_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_random_and_forgiving_to_type() {
        let code = Code::new().unwrap();
        assert_eq!(code.value.len(), CODE_LEN);
        assert!(code.value.bytes().all(|b| ALPHABET.contains(&b)));
        assert_ne!(code.value, Code::new().unwrap().value);
        assert!(code.matches(&code.display().to_ascii_lowercase()));
        assert!(code.matches(&code.value));
        assert!(!code.matches(&code.value[1..]));
        assert!(!code.matches(""));
    }

    #[test]
    fn groups_ipv6_clients_by_network() {
        let host = |s: &str| client_key(s.parse().unwrap());
        assert_eq!(host("2001:db8::1"), host("2001:db8::ffff:2"));
        assert_ne!(host("2001:db8::1"), host("2001:db8:0:1::1"));
        assert_eq!(host("::ffff:10.0.0.2"), host("10.0.0.2"));
    }

    #[test]
    fn pairs_once_with_the_right_code() {
        let config = crazy_core::config::RuntimeConfig::parse(
            r#"
            board = "pi3"
            hostname = "crazy"
            version = "1"
            http = { listen = "[::]:80", token_sha256 = "" }
            "#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("token.sha256");
        let state = State::new(
            config,
            crate::logbuf::shared(1024),
            Vec::new(),
            crate::state::BootInfo::default(),
            Some(store.clone()),
        );
        let hash = "ab".repeat(32);
        let code = || lock(&state.pairing).as_ref().unwrap().value.clone();

        let first = code();
        let (owner, other) = (IpAddr::from([10, 0, 0, 2]), IpAddr::from([10, 0, 0, 3]));
        assert_eq!(pair(&state, other, &first, "abc"), Err(PairError::BadHash));
        assert_eq!(
            pair(&state, other, "WRONG-CODE", &hash),
            Err(PairError::WrongCode)
        );
        // Until its wait ends, that client is refused unchecked, even with the right code.
        assert_eq!(pair(&state, other, &first, &hash), Err(PairError::TooSoon));
        assert_eq!(code(), first, "wrong codes do not change the code");
        assert_eq!(
            pair(&state, owner, &first, &hash.to_ascii_uppercase()),
            Ok(())
        );
        assert_eq!(state.token_sha256(), hash);
        assert_eq!(std::fs::read_to_string(&store).unwrap(), hash);
        assert_eq!(pair(&state, owner, &first, &hash), Err(PairError::Paired));
    }
}
