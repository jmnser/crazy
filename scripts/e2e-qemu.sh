#!/usr/bin/env bash
# Boots a fresh appliance built without a token in QEMU, pairs it with the code from its
# console, checks that it applied its sysctl, pushes an A/B update and checks that it is
# committed, then pushes a broken update and checks that the device rolls back.
#
# Usage: scripts/e2e-qemu.sh [kernel-image] [modules-dir]
# Without arguments, it uses the newest kernel in /usr/lib/modules or /boot.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
port=${CRAZY_E2E_PORT:-18080}
qemu_pid=
cleanup() {
    if [[ -n $qemu_pid ]]; then
        pkill -P "$qemu_pid" 2>/dev/null || true
        kill "$qemu_pid" 2>/dev/null || true
    fi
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
printf '\n[sysctl]\n"net.ipv4.ip_forward" = "1"\n' >> crazy.toml
# Short trial windows keep the rollback case fast.
sed -i 's/^board = .*/&\ncommit_after_secs = 5\ntrial_deadline_secs = 40/' crazy.toml

"$crazy" build --no-token
"$crazy" run --port "$port" > "$work/console.log" 2>&1 < /dev/null &
qemu_pid=$!

for _ in $(seq 120); do
    code=$(grep -o 'pairing code [A-Z0-9]\{4\}-[A-Z0-9]\{4\}' "$work/console.log" | tail -1 | cut -d' ' -f3 || true)
    # The API is up and locked once it answers 401.
    [[ -n $code && $(curl -s -o /dev/null -w '%{http_code}' "http://localhost:$port/") == 401 ]] && break
    sleep 1
done
[[ -n $code ]] || { echo "no pairing code on the console"; cat "$work/console.log"; exit 1; }
wrong=$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'content-type: application/json' \
    -d '{"code":"AAAA-AAAA","token_sha256":"'"$(printf '0%.0s' {1..64})"'"}' "http://localhost:$port/api/pair")
[[ $wrong == 403 ]] || { echo "a wrong pairing code got HTTP $wrong"; exit 1; }
# After a wrong code the device takes no attempt for a second.
sleep 2
"$crazy" pair -a "localhost:$port" "$code"

for _ in $(seq 120); do
    if "$crazy" status -a "localhost:$port" > "$work/status" 2>/dev/null \
        && grep -q 'hello .*running' "$work/status"; then
        break
    fi
    sleep 1
done
cat "$work/status" || { cat "$work/console.log"; exit 1; }
grep -q 'hello .*running' "$work/status" || { cat "$work/console.log"; exit 1; }
"$crazy" logs -a "localhost:$port" | grep -q 'sysctl net.ipv4.ip_forward = "1"'
(cd / && CRAZY_TOKEN=$(cat "$work/demo/.crazy/token") "$crazy" status -a "localhost:$port" | grep -q 'hello .*running')

"$crazy" update -a "localhost:$port"
"$crazy" status -a "localhost:$port" | tee "$work/status"
grep -q '^slot b ' "$work/status"

"$crazy" logs hello -a "localhost:$port" | grep -q 'listening on port'
curl -fs -o /dev/null "http://localhost:$port/" && { echo "status page accepted a request without token"; exit 1; }

# Port 443 needs CAP_NET_BIND_SERVICE, so the service crash-loops as uid 1000.
sed -i 's/"--port", "8081"/"--port", "443"/' crazy.toml
if "$crazy" update -a "localhost:$port" 2>&1 | tee "$work/update.log"; then
    echo "broken update was committed"; exit 1
fi
grep -q 'rolled back' "$work/update.log"
"$crazy" status -a "localhost:$port" | tee "$work/status"
grep -q '^slot b ' "$work/status"
grep -q 'slot a failed its last trial boot' "$work/status"
echo "e2e: OK"
