#!/usr/bin/env bash
# Fetches the Raspberry Pi 3 boot files of a pinned firmware release into <dir>: boot/ with the
# firmware, the 64-bit kernel, the device tree and the licences they ship under, and
# modules/<release>/ with modules.dep plus the given module paths. It prints the kernel release
# and writes the URL of the kernel's source to <dir>/kernel-source.
#
# Usage: scripts/pi-firmware.sh <dir> [module path relative to modules/<release>...]
set -euo pipefail

tag=1.20260915
dir=$1
shift
git -c advice.detachedHead=false clone -q --depth 1 --branch "$tag" --filter=blob:none --sparse \
    https://github.com/raspberrypi/firmware "$dir"
release=$(git -C "$dir" ls-tree --name-only HEAD modules/ | grep -- '-v8+$' | head -1 | xargs basename)
paths=(/extra/git_hash /boot/LICENCE.broadcom /boot/COPYING.linux /boot/bootcode.bin
    /boot/start.elf /boot/fixup.dat /boot/kernel8.img /boot/bcm2710-rpi-3-b.dtb
    "/modules/$release/modules.dep" "/modules/$release/modules.builtin")
for module in "$@"; do paths+=("/modules/$release/$module"); done
git -C "$dir" sparse-checkout set --no-cone "${paths[@]}"
echo "https://github.com/raspberrypi/linux/tree/$(cat "$dir/extra/git_hash")" > "$dir/kernel-source"
echo "$release"
