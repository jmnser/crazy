# Architecture

## Boot sequence

```mermaid
flowchart TD
    fw(["Firmware reads config.txt or tryboot.txt"]):::primary
    k("Kernel and initramfs of slot a/ or b/"):::secondary
    mounts("Mount /proc, /sys, /dev, /run, /tmp"):::secondary
    mods("Load kernel modules"):::secondary
    disk("Find boot disk by MBR signature, mount /boot and /perm"):::secondary
    state("Read boot state: normal, trial or roll back"):::tertiary
    run("Start watchdog, DHCP, NTP, services, HTTP API"):::secondary
    fw --> k --> mounts --> mods --> disk --> state --> run

    classDef primary fill:#6750A4,stroke:#6750A4,color:#FFFFFF
    classDef secondary fill:#E8DEF8,stroke:#625B71,color:#1D192B
    classDef tertiary fill:#FFD8E4,stroke:#7D5260,color:#31111D
```

The root file system is the initramfs. It lives in RAM, holds init, the services, their
config and the kernel modules they need, and is typically a few MB. Nothing on the SD card is
needed to run, so a damaged persistent partition never stops the system from booting.

The kernel command line of each slot carries `crazy.slot=<a|b>` and `crazy.disk=<signature>`.
Init uses the signature to find the boot disk without udev or `/dev/disk/by-*` links.

## Disk layout

| Partition | File system | Contents |
|-----------|-------------|----------|
| 1 | FAT32, label `CRAZYBOOT` | Firmware, `config.txt`, `tryboot.txt`, `crazy/state.toml`, slots `a/` and `b/` |
| 2 | ext4, label `crazyperm` | `/perm/<service>` directories |

Each slot holds `kernel.img`, `initrd.img`, `cmdline.txt`, its `config.txt` template and,
on a Pi, the device trees and overlays that match its kernel. The firmware selects a slot with
`os_prefix`.

## Services

Init starts each service with an empty environment plus `PATH`, `HOME` (its `/perm`
directory) and `CRAZY_SERVICE`, in its own session. It captures stdout and stderr into a
256 KiB buffer per service and copies them to the console. A service that exits is restarted
after 1 s, doubling to at most 60 s. A run of 30 s or more resets the delay.

Services run as uid and gid 1000 unless configured otherwise. Capabilities listed in
`crazy.toml` are kept as ambient capabilities. Without any, the service also gets
`no_new_privs`.

## Security model

* The management API requires a 256-bit random token. The first build or `crazy token` creates
  it in `.crazy/token`, and the image stores only its SHA-256.
* An image built with `--no-token`, such as a release image, locks the API until it gets a
  token. Either `crazy pair` sends the hash of a token with the one-time code the device prints
  on its consoles, or the device finds a `token.txt` on the boot partition. It stores the
  token's SHA-256 in `/perm`. Pairing needs someone who sees a console, so nobody else on the
  network can claim the device unless they intercept its traffic. After a wrong code that client
  waits before its next attempt, up to a minute. Clients in one IPv6 /64, and clients
  beyond the 256 the device tracks, share a wait, so a host on the network can block pairing
  while it keeps guessing. `token.txt` always works. Anyone with access to the card can reset the
  token with `token.txt`, as they can replace the whole image.
* The API is plain HTTP. Use it on a trusted network or behind a VPN.
* Updates are checked against the SHA-256 the client sends and replace the inactive slot only
  after the check passes.
