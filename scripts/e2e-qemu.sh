#!/usr/bin/env bash
# Boots a fresh appliance in QEMU, pushes an A/B update and checks that it is committed.
#
# Usage: scripts/e2e-qemu.sh [kernel-image] [modules-dir]
# Without arguments, it uses the newest kernel in /usr/lib/modules or /boot.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
port=${CRAZY_E2E_PORT:-18080}
qemu_pid=
cleanup() {
    [[ -n $qemu_pid ]] && kill "$qemu_pid" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

kernel=${1:-}
modules=${2:-}
if [[ -z $kernel ]]; then
    release=$(ls /usr/lib/modules | sort -V | tail -1)
    modules=/usr/lib/modules/$release
    kernel=$modules/vmlinuz
    [[ -r $kernel ]] || kernel=/boot/vmlinuz-$release
fi

cargo build --release --locked -p crazy-cli --manifest-path "$repo/Cargo.toml"
crazy=$repo/target/release/crazy

"$crazy" new "$work/demo" >/dev/null
cd "$work/demo"
sed -i "s|^image = .*|image = \"$kernel\"|; s|^modules_dir = .*|modules_dir = \"$modules\"|" crazy.toml
printf '\n[init]\npath = "%s"\n' "$repo" >> crazy.toml
# Keeps the trial window short. The health check still needs two consecutive passes.
sed -i 's/^board = .*/&\ncommit_after_secs = 5/' crazy.toml

"$crazy" build
"$crazy" run --port "$port" > "$work/console.log" 2>&1 < /dev/null &
qemu_pid=$!

for _ in $(seq 120); do
    if "$crazy" status -a "localhost:$port" > "$work/status" 2>/dev/null \
        && grep -q 'hello .*running' "$work/status"; then
        break
    fi
    sleep 1
done
cat "$work/status" || { cat "$work/console.log"; exit 1; }
grep -q 'hello .*running' "$work/status" || { cat "$work/console.log"; exit 1; }

"$crazy" update -a "localhost:$port"
"$crazy" status -a "localhost:$port" | tee "$work/status"
grep -q '^slot b ' "$work/status"

"$crazy" logs hello -a "localhost:$port" | grep -q 'listening on port'
curl -fs -o /dev/null "http://localhost:$port/" && { echo "status page accepted a request without token"; exit 1; }
echo "e2e: OK"
