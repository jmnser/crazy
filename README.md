<p align="center"><img src="docs/logo.svg" alt="crazyOS" width="560"></p>

# crazyOS

crazyOS turns a Raspberry Pi into a single-purpose appliance that runs your Rust programs and
nothing else. There is no shell, no package manager and no distribution to maintain: the whole
system is a Linux kernel, one init process written in Rust, and your services.

```mermaid
flowchart LR
    dev(["crazy build / crazy update"]):::primary
    subgraph device["Raspberry Pi"]
        direction TB
        init("crazy-init (PID 1)"):::secondary
        svc1("your service"):::tertiary
        svc2("your service"):::tertiary
        api("HTTP API :80"):::secondary
        init --> svc1 & svc2
        init --- api
    end
    dev -- "image or OTA update" --> api

    classDef primary fill:#6750A4,stroke:#6750A4,color:#FFFFFF
    classDef secondary fill:#E8DEF8,stroke:#625B71,color:#1D192B
    classDef tertiary fill:#FFD8E4,stroke:#7D5260,color:#31111D
    style device fill:#FEF7FF,stroke:#CAC4D0,color:#1D1B20
```

## Features

* **Rust services as the normal case.** List a Cargo package, a Git repository or a prebuilt
  binary in `crazy.toml`, and it is built for the board and supervised.
* **Cross-compiles without a C toolchain.** Static musl binaries are linked with `rust-lld`.
* **A/B updates with automatic rollback.** Updates go to the inactive slot and boot once as a
  trial. The device commits the slot only after all services stay healthy, and rolls back
  otherwise. On boards with firmware `tryboot`, a new kernel that fails to boot also falls back
  to the old slot on the next reset.
* **Kernel A/B too.** Each slot carries its own kernel, device trees and initramfs.
* **Least privilege by default.** Services run as an unprivileged user and keep only the Linux
  capabilities they list, for example `CAP_NET_BIND_SERVICE`.
* **Persistent storage per service.** Each service gets `/perm/<name>` on an ext4 partition.
* **No access token in the image.** The device only stores the SHA-256 of its access token.
* **Wi-Fi without a supplicant.** Init joins WPA2-Personal networks itself, for example on a
  Zero 2 W, which has no Ethernet.
* **Hardware watchdog and boot-time clock floor.** Once init runs, a hung system resets
  itself, and boards without a real-time clock never start in 1970.
* **Observability.** A status page, logs per service, a JSON API and Prometheus metrics.
* **Fast local loop.** `crazy run` boots an image in QEMU, including A/B updates and rollback.
* **Reproducible builds.** The initramfs and update archives have fixed timestamps, and the
  version honours `SOURCE_DATE_EPOCH`.

## Quick start

Install the musl targets and the tool, either a static binary from the
[latest release](https://github.com/jmnser/crazy/releases/latest) or from source:

```sh
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo install --locked --git https://github.com/jmnser/crazy crazy-cli
```

A released binary builds the init of its own release tag. A build from source uses `main`.

Create an appliance, then build and boot it in QEMU:

```sh
crazy new demo && cd demo
crazy run
```

In a second terminal, query it and push an update:

```sh
crazy status
crazy update
```

For a Raspberry Pi, see [docs/raspberry-pi.md](docs/raspberry-pi.md).

## Boards

| Board | `board =` | Rollback of a broken kernel | Status |
|-------|-----------|-----------------------------|--------|
| Raspberry Pi 3 B/B+/A+, Zero 2 W | `pi3` | No, see [updates](docs/updates.md) | Real Pi kernel tested in QEMU `raspi3b`, untested on hardware |
| Raspberry Pi 4, 400, CM4 | `pi4` | Yes (`tryboot`) | Untested on hardware |
| Raspberry Pi 5 | `pi5` | Yes (`tryboot`) | Untested on hardware |
| QEMU x86_64 | `qemu-x86-64` | Yes (emulated) | Tested in CI |
| QEMU arm64 | `qemu-aarch64` | Yes (emulated) | Builds, boot untested |

## Documentation

* [Architecture](docs/architecture.md): boot sequence, disk layout, security model.
* [Updates and rollback](docs/updates.md)
* [`crazy.toml` reference](docs/configuration.md)
* [Kernel and firmware](docs/kernel.md)
* [Raspberry Pi](docs/raspberry-pi.md)
* [HTTP API](docs/api.md)

## Development

The workspace has four crates:

| Crate | Purpose |
|-------|---------|
| [`crazy-core`](crates/crazy-core) | Shared types: runtime config, boards, A/B state machine, API |
| [`crazy-image`](crates/crazy-image) | MBR, FAT32, cpio and initramfs writers |
| [`crazy-init`](crates/crazy-init) | PID 1 on the device |
| [`crazy-cli`](crates/crazy-cli) | The `crazy` tool |

CI runs formatting, Clippy (pedantic, warnings denied), tests, docs, `cargo-deny`,
`cargo-machete`, `typos`, cross builds of init, and boot, update and rollback tests in QEMU,
on x86_64 and on an emulated Raspberry Pi 3B with the real Pi kernel. CI
calls [`scripts/ci.sh`](scripts/ci.sh), so the same checks run locally:

```sh
scripts/ci.sh            # all jobs
scripts/ci.sh fmt clippy # selected jobs
```

## License

MIT or Apache-2.0, at your option.
