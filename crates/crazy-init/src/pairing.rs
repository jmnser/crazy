//! Pairing for a device without an access token. Init prints a one-time code on its consoles,
//! and `crazy pair` sends the code with the SHA-256 of a new token. Only someone who can see a
//! console can set the token, and the token itself does not cross the network.

use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::state::{State, lock};

/// Code characters, without the easily confused 0, O, 1 and I. Eight of them give 40 bits.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;
/// Longest wait between attempts after wrong codes. The wait doubles from one second, so
/// guessing 40 bits takes far longer than any device stays unpaired.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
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

/// The pairing code of this boot and the wrong attempts against it. The code never changes,
/// so nobody can make the one on the console stale.
#[derive(Debug)]
pub(crate) struct Code {
    value: String,
    failures: u32,
    next_attempt: Instant,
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
            failures: 0,
            next_attempt: Instant::now(),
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

/// Sets the token hash if `code` is the current pairing code.
pub(crate) fn pair(state: &State, code: &str, token_sha256: &str) -> Result<(), PairError> {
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
    if now < current.next_attempt {
        return Err(PairError::TooSoon);
    }
    if !current.matches(code) {
        current.failures = current.failures.saturating_add(1);
        let backoff = Duration::from_secs(1 << (current.failures - 1).min(6)).min(MAX_BACKOFF);
        current.next_attempt = now + backoff;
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
        if let Ok(mut screen) = std::fs::OpenOptions::new().write(true).open("/dev/tty1") {
            let _ = writeln!(screen, "{line}");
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

        assert_eq!(pair(&state, &code(), "abc"), Err(PairError::BadHash));
        let first = code();
        assert_eq!(pair(&state, "WRONG-CODE", &hash), Err(PairError::WrongCode));
        // Until the wait ends, even the right code is refused unchecked.
        assert_eq!(pair(&state, &first, &hash), Err(PairError::TooSoon));
        assert_eq!(code(), first, "wrong codes do not change the code");
        lock(&state.pairing).as_mut().unwrap().next_attempt = Instant::now();
        assert_eq!(pair(&state, &first, &hash.to_ascii_uppercase()), Ok(()));
        assert_eq!(state.token_sha256(), hash);
        assert_eq!(std::fs::read_to_string(&store).unwrap(), hash);
        assert_eq!(pair(&state, &first, &hash), Err(PairError::Paired));
    }
}
