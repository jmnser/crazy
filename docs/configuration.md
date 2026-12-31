# `crazy.toml` reference

Paths are relative to the directory of `crazy.toml`. `crazy new` writes a working example.

```toml
hostname = "kitchen"          # Host name, also sent with DHCP.
board = "pi3"                 # pi3, pi4, pi5, qemu-x86-64 or qemu-aarch64.
address = "kitchen.lan"       # Optional. Where `crazy update` finds the device.
commit_after_secs = 30        # Wait before the first health check of a trial slot.
trial_deadline_secs = 300     # A trial slot not committed by then is rolled back.
watchdog = true               # Arm the hardware watchdog.

[image]
size = "2G"                   # Whole image. The persistent partition fills the rest.
boot_size = "256M"            # Boot partition, holds both slots.
persistent = true             # Create the ext4 partition (needs mkfs.ext4 on the host).

[kernel]
image = "firmware/boot/kernel8.img"
firmware_dir = "firmware/boot"            # Pi only. See kernel.md.
modules_dir = "kernel/lib/modules/6.12.0" # Optional. Must end in the kernel release.
modules = ["brcmfmac"]                    # Loaded at boot, dependencies included.
lib_firmware_dir = "lib-firmware"        # Optional. Copied to /lib/firmware, for brcmfmac.
cmdline = "quiet"                         # Extra kernel arguments.
config_txt = "dtoverlay=disable-bt"       # Extra lines for the Pi's config.txt.

[network]
dhcp = ["eth0"]               # Interfaces configured with DHCP.
ntp = ["pool.ntp.org"]        # Empty list disables NTP.

[network.wifi]                # Optional. A WPA2-Personal network with CCMP (AES).
ssid = "home"
interface = "wlan0"           # Default wlan0. Must also be listed in network.dhcp.

[sysctl]                      # Optional. Written to /proc/sys after the modules are loaded.
"net.ipv4.ip_forward" = "1"
"net.ipv6.conf.all.forwarding" = "1"

[http]
listen = "0.0.0.0:80"

[init]                        # Optional. Defaults to the latest crazy-init from GitHub.
git = "https://github.com/jmnser/crazy"
rev = "v0.1.0"

[[service]]
name = "sensor"
path = "services/sensor"      # A Cargo package. Or: git = "...", rev = "...". Or: binary = "...".
bin = "sensor"                # Optional. Defaults to the service name.
package = "sensor"            # Optional. For workspaces.
args = ["--interval", "10"]
env = { RUST_LOG = "info" }
restart = "always"            # always, on-failure or never.
uid = 1000                    # Default 1000. 0 runs as root.
gid = 1000
capabilities = ["CAP_NET_BIND_SERVICE"]
wait_for_network = true       # Start once DHCP has an address.
wait_for_clock = true         # Start once NTP has set the clock.
```

Init writes the `sysctl` values once, in key order, after loading the modules and before the
network and the services start. Values are strings. Keys separate their parts with `.`, or with
`/` when a part contains a dot, such as `net/ipv4/conf/eth0.10/rp_filter`. `crazy build` rejects
invalid keys, two keys for the same parameter, and empty values or values with control
characters. Keys of interfaces that appear later, such as `net.ipv4.conf.wlan0.*`, fail with a
warning.

`crazy build` resolves a `git` source to its commit with the `git` program and caches the build
in `.crazy/git-target`, keeping only the newest commit per binary. If that fails, or `rev` is not
a branch, a tag or a full commit hash, the build is not cached.

The access token lives in `.crazy/token`. `CRAZY_TOKEN` overrides it. With `--address` and
`CRAZY_TOKEN`, `crazy status`, `logs` and `reboot` need no `crazy.toml`.

The Wi-Fi passphrase lives in `.crazy/wifi-passphrase`, and `CRAZY_WIFI_PASSPHRASE` overrides
it. A 64-digit hex key works instead of a passphrase. The image stores only the key derived
from the passphrase and the SSID, but that key grants the same access to the network, so treat
images and update archives of Wi-Fi appliances as secret.
