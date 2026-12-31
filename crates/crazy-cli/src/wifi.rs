//! The Wi-Fi key that goes into the image.

use std::fs;

use anyhow::{Context as _, Result, bail};
use crazy_core::config::Wifi;

use crate::config::Config;

/// Environment variable that holds the Wi-Fi passphrase. It overrides the passphrase file.
const PASSPHRASE_ENV: &str = "CRAZY_WIFI_PASSPHRASE";

/// The runtime Wi-Fi settings, with the key derived from the passphrase.
pub(crate) fn runtime(config: &Config) -> Result<Option<Wifi>> {
    let Some(wifi) = &config.network.wifi else {
        return Ok(None);
    };
    let pmk = pmk(&passphrase(config)?, &wifi.ssid)?;
    Ok(Some(Wifi {
        interface: wifi.interface.clone(),
        ssid: wifi.ssid.clone(),
        pmk: hex::encode(pmk),
    }))
}

/// Reads the passphrase from `CRAZY_WIFI_PASSPHRASE` or `.crazy/wifi-passphrase`. It stays out
/// of `crazy.toml`, which is usually committed.
pub(crate) fn passphrase(config: &Config) -> Result<String> {
    if let Ok(passphrase) = std::env::var(PASSPHRASE_ENV) {
        return Ok(passphrase);
    }
    let path = config.state_dir().join("wifi-passphrase");
    let text = fs::read_to_string(&path).with_context(|| {
        format!(
            "network.wifi needs the passphrase in {} or {PASSPHRASE_ENV}",
            path.display()
        )
    })?;
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

/// Derives the pairwise master key (IEEE 802.11-2020 J.4): PBKDF2-HMAC-SHA1 of an 8 to 63
/// character passphrase, or the key itself when given as 64 hex digits.
fn pmk(passphrase: &str, ssid: &str) -> Result<[u8; 32]> {
    let mut key = [0u8; 32];
    if passphrase.len() == 64 && passphrase.bytes().all(|b| b.is_ascii_hexdigit()) {
        hex::decode_to_slice(passphrase, &mut key)?;
        return Ok(key);
    }
    if !(8..=63).contains(&passphrase.len()) || !passphrase.bytes().all(|b| (32..127).contains(&b))
    {
        bail!("the Wi-Fi passphrase must be 8 to 63 printable ASCII characters");
    }
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(passphrase.as_bytes(), ssid.as_bytes(), 4096, &mut key);
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_pmk() {
        // IEEE 802.11-2020 J.4.2, test vector 1.
        assert_eq!(
            hex::encode(pmk("password", "IEEE").unwrap()),
            "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e"
        );
        let raw = "00".repeat(31) + "ff";
        assert_eq!(pmk(&raw, "x").unwrap()[31], 0xff);
        assert!(pmk("short", "IEEE").is_err());
    }
}
