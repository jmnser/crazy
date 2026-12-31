#!/usr/bin/env bash
# Boots a pi3 image with the real Raspberry Pi kernel in QEMU's raspi3b machine, pushes a good
# and a broken update, and checks commit, rollback and both file systems. The image is built
# without a token, which the device takes from token.txt on the boot partition, as releases do.
#
# The loop below stands in for the Pi firmware, which QEMU does not run: it boots the slot that
# config.txt names. QEMU has no smsc95xx, so the guest uses a USB CDC Ethernet device (usb0).
# Needs qemu-system-aarch64, mtools, dosfstools, e2fsprogs, util-linux (sfdisk) and jq.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
port=${CRAZY_E2E_PORT:-18091}
loop_pid=
# Only processes this script started are stopped: the loop and the QEMU it records.
cleanup() {
    touch "$work/stop"
    [[ -f $work/qemu.pid ]] && kill "$(cat "$work/qemu.pid")" 2>/dev/null || true
    [[ -n $loop_pid ]] && wait "$loop_pid" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

fw=$work/firmware
release=$("$repo/scripts/pi-firmware.sh" "$fw" kernel/drivers/net/usb/cdc_ether.ko.xz)

# QEMU before 11 resets raspi3b as soon as the watchdog is armed instead of counting down.
watchdog=true
qemu_major=$(qemu-system-aarch64 --version | sed -n 's/.*version \([0-9]*\).*/\1/p')
[[ ${CRAZY_E2E_NO_WATCHDOG:-} == 1 || $qemu_major -lt 11 ]] && watchdog=false

cargo build --release --locked -p crazy-cli --manifest-path "$repo/Cargo.toml"
crazy=$repo/target/release/crazy
"$crazy" new "$work/pi3" --board pi3 >/dev/null
cd "$work/pi3"
cat > crazy.toml <<EOF
hostname = "pi3"
board = "pi3"
commit_after_secs = 5
trial_deadline_secs = 60
watchdog = $watchdog

[image]
size = "1G"

[kernel]
image = "$fw/boot/kernel8.img"
firmware_dir = "$fw/boot"
modules_dir = "$fw/modules/$release"
modules = ["cdc_ether"]

[network]
dhcp = ["usb0"]

[init]
path = "$repo"

[[service]]
name = "hello"
path = "services/hello"
args = ["--port", "8081"]
wait_for_network = true
EOF
"$crazy" build --no-token

sd=$work/sd.img
cp crazy.img "$sd"

part() { sfdisk -J "$sd" | jq -r ".partitiontable.partitions[$1] | \"\(.start) \(.size)\""; }
read -r boot_start _ < <(part 0)
"$crazy" token > "$work/token.txt"
mcopy -i "$sd@@$((boot_start * 512))" "$work/token.txt" ::/token.txt
firmware_loop() {
    local p="$sd@@$((boot_start * 512))" slot
    for boot in $(seq 10); do
        [[ -e $work/stop ]] && return
        slot=$(mtype -i "$p" ::/config.txt | sed -n 's|^os_prefix=\(.\)/$|\1|p' | tail -1)
        for f in kernel.img initrd.img cmdline.txt bcm2710-rpi-3-b.dtb; do
            mcopy -o -i "$p" "::/$slot/$f" "$work/boot-$f"
        done
        gzip -dc < "$work/boot-kernel.img" > "$work/Image"
        echo "firmware: boot $boot from slot $slot"
        # Without the firmware the UARTs have no clock, so the kernel logs through earlycon.
        qemu-system-aarch64 -M raspi3b -m 1G -kernel "$work/Image" -dtb "$work/boot-bcm2710-rpi-3-b.dtb" \
            -initrd "$work/boot-initrd.img" \
            -append "$(cat "$work/boot-cmdline.txt") earlycon=pl011,0x3f201000 keep_bootcon" \
            -drive "file=$sd,if=sd,format=raw" -usb -device usb-net,netdev=net0 \
            -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:$port-:80" -nographic -no-reboot \
            < /dev/null > "$work/console-$boot.log" 2>&1 &
        echo $! > "$work/qemu.pid"
        # Cleanup may have run between the check above and the start.
        [[ -e $work/stop ]] && kill "$(cat "$work/qemu.pid")"
        wait "$(cat "$work/qemu.pid")" || true
        rm -f "$work/qemu.pid"
    done
}
firmware_loop &
loop_pid=$!

status() { "$crazy" status -a "localhost:$port" > "$work/status"; cat "$work/status"; }
expect() { grep -q "$1" "$work/status" || { cat "$work"/console-*.log; exit 1; }; }
for _ in $(seq 120); do status > /dev/null 2>&1 && grep -q 'hello .*running' "$work/status" && break; sleep 2; done
expect 'hello .*running'

"$crazy" update -a "localhost:$port"
status || true
expect '^slot b '

sed -i 's/"--port", "8081"/"--port", "443"/' crazy.toml
if "$crazy" update -a "localhost:$port"; then echo "broken update was committed"; exit 1; fi
status || true
expect 'slot a failed its last trial boot'

# Stop first, so the loop cannot boot again once the guest is off.
touch "$work/stop"
curl -fsS -X POST -H "Authorization: Bearer $("$crazy" token)" "localhost:$port/api/poweroff"
wait "$loop_pid"
loop_pid=
read -r start size < <(part 0)
dd if="$sd" of="$work/boot.part" bs=512 skip="$start" count="$size" status=none
# Linux keeps a FAT volume dirty forever once one boot found it dirty, so every shutdown must
# unmount /boot cleanly. grep exits 1 only when it checked every log and found nothing.
rc=0
grep -l 'Volume was not properly unmounted' "$work"/console-*.log >&2 || rc=$?
if [[ $rc -ne 1 ]]; then echo "a boot found the boot partition dirty, or no console log" >&2; exit 1; fi
fsck.fat -n "$work/boot.part"
if mdir -i "$work/boot.part" ::/token.txt >/dev/null 2>&1; then echo "token.txt was not removed"; exit 1; fi
read -r start size < <(part 1)
dd if="$sd" of="$work/perm.part" bs=512 skip="$start" count="$size" status=none
e2fsck -n -f "$work/perm.part"
echo "e2e-raspi3b: OK"
