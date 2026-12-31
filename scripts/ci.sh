#!/usr/bin/env bash
# Runs the CI checks. CI calls the same jobs, so a local pass predicts a CI pass.
#
# Usage: scripts/ci.sh [job...]   Jobs: fmt clippy test doc deny machete typos cross release e2e raspi3b
# Without jobs, it runs all of them. The e2e jobs need QEMU, see scripts/e2e-*.sh, and release needs goreleaser.
set -euo pipefail
cd "$(dirname "$0")/.."
export RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings"

job() {
    case $1 in
        fmt) cargo fmt --all --check ;;
        clippy) cargo clippy --workspace --all-targets --all-features --locked ;;
        test)
            cargo nextest run --workspace --all-features --locked --no-tests=pass
            cargo test --workspace --all-features --locked --doc
            ;;
        doc) cargo doc --workspace --all-features --no-deps --locked ;;
        deny) cargo deny check ;;
        machete) cargo machete ;;
        typos) typos ;;
        cross)
            for target in ${CROSS_TARGETS:-aarch64-unknown-linux-musl x86_64-unknown-linux-musl}; do
                cargo clippy -p crazy-init --all-targets --locked --target "$target"
                cargo build -p crazy-init --release --locked --target "$target"
            done
            ;;
        e2e) scripts/e2e-qemu.sh ${E2E_KERNEL:+"$E2E_KERNEL" "${E2E_MODULES:?set E2E_MODULES with E2E_KERNEL}"} ;;
        raspi3b) scripts/e2e-raspi3b.sh ;;
        release)
            scripts/release-image.sh images snapshot
            goreleaser check && goreleaser release --snapshot --clean
            ;;
        *) echo "unknown job $1" >&2; exit 2 ;;
    esac
}

for j in "${@:-fmt clippy test doc deny machete typos cross release e2e raspi3b}"; do
    for name in $j; do
        echo "::group::$name"
        job "$name"
        echo "::endgroup::"
    done
done
echo "ci: all jobs passed"
