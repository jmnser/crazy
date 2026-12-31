#!/usr/bin/env bash
# Builds the demo image for the Raspberry Pi 3B that releases ship, without an access token, as
# <out>/crazyos_<version>_pi3b.img.xz, and the release notes for it as <out>/notes.md.
#
# Usage: scripts/release-image.sh <out> <version>
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
out=$(mkdir -p "$1" && cd "$1" && pwd)
version=$2
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

rm -f "$out"/*.img.xz
# Init and the example service both build with the repository's pinned toolchain.
RUSTUP_TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"/\1/p' "$repo/rust-toolchain.toml")
: "${RUSTUP_TOOLCHAIN:?no channel in rust-toolchain.toml}"
export RUSTUP_TOOLCHAIN
# Init then logs the release version, as the CLI does.
export CRAZY_VERSION=$version
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$repo" log -1 --format=%ct)}
rustup target add aarch64-unknown-linux-musl >/dev/null
release=$("$repo/scripts/pi-firmware.sh" "$work/firmware")
kernel_source=$(cat "$work/firmware/kernel-source")
fw_tag=$(git -C "$work/firmware" describe --tags)

# Everything in firmware/boot goes onto the boot partition, next to the firmware's licences.
{
    echo "# Third-party software in crazy-init"
    echo
    echo "crazy-init links these statically, each under the licence named."
    echo
    echo "* [Rust standard library](https://github.com/rust-lang/rust): MIT OR Apache-2.0"
    echo "* [musl](https://musl.libc.org): MIT"
    (cd "$repo" && cargo tree --locked -p crazy-init --target aarch64-unknown-linux-musl \
        -e normal,no-proc-macro --prefix none --format '{p}|{l}|{r}') |
        sed 's/ (\*)$//' | grep -v ' (/' | sort -u |
        while IFS='|' read -r crate licence url; do echo "* [$crate]($url): $licence"; done
} > "$work/firmware/boot/THIRD-PARTY.md"
cargo build --release --locked -p crazy-cli --manifest-path "$repo/Cargo.toml"
crazy=$repo/target/release/crazy
"$crazy" new "$work/pi3b" --board pi3 --hostname crazyos >/dev/null
cd "$work/pi3b"
cat > crazy.toml <<TOML
hostname = "crazyos"
board = "pi3"

[image]
size = "1G"

[kernel]
image = "$work/firmware/boot/kernel8.img"
firmware_dir = "$work/firmware/boot"
modules_dir = "$work/firmware/modules/$release"

[init]
path = "$repo"

[[service]]
name = "hello"
path = "services/hello"
args = ["--port", "8081"]
wait_for_network = true
TOML
"$crazy" build --no-token
xz -T0 -9 -c crazy.img > "$out/crazyos_${version}_pi3b.img.xz"
cat > "$out/notes.md" <<NOTES
### Raspberry Pi 3B image

Flash \`crazyos_${version}_pi3b.img.xz\` and add your access token as described in
[Raspberry Pi](https://github.com/jmnser/crazy/blob/v${version}/docs/raspberry-pi.md). It runs
the \`hello\` example service on port 8081.

The image contains the Raspberry Pi firmware $fw_tag under its
[licence](https://github.com/raspberrypi/firmware/blob/$fw_tag/boot/LICENCE.broadcom) and Linux
$release under the GPL-2.0, built from [this source]($kernel_source). Both licence texts
and the third-party notices of crazy-init are on the image's boot partition.
NOTES
