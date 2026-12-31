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

release=$("$repo/scripts/pi-firmware.sh" "$work/firmware")
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$repo" log -1 --format=%ct)}
cargo build --release --locked -p crazy-cli --manifest-path "$repo/Cargo.toml"
crazy=$repo/target/release/crazy
"$crazy" new "$work/pi3b" --board pi3 --hostname crazyos >/dev/null
cd "$work/pi3b"
# Init builds with the repository's toolchain, the example service with the default one.
(cd "$repo" && rustup target add aarch64-unknown-linux-musl >/dev/null)
rustup target add aarch64-unknown-linux-musl >/dev/null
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
fw_tag=$(git -C "$work/firmware" describe --tags)
cat > "$out/notes.md" <<NOTES
### Raspberry Pi 3B image

Flash \`crazyos_${version}_pi3b.img.xz\` and add your access token as described in
[Raspberry Pi](https://github.com/jmnser/crazy/blob/v${version}/docs/raspberry-pi.md). It runs
the \`hello\` example service on port 8081.

The image contains the Raspberry Pi firmware $fw_tag under its
[licence](https://github.com/raspberrypi/firmware/blob/$fw_tag/boot/LICENCE.broadcom) and Linux
$release under the GPL-2.0, built from [this source]($(cat "$work/firmware/kernel-source")). Both
licence texts are on the image's boot partition.
NOTES
