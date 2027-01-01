#!/usr/bin/env bash
# Linux host acceptance. Run from the repository root in the devShell.
set -euo pipefail
if [[ $(uname -sm) != 'Linux x86_64' ]]; then
    echo "Linux VM acceptance requires x86_64 Linux" >&2
    exit 1
fi
: "${CAPOS_LIBKRUN:?set CAPOS_LIBKRUN to the libkrun shared library}"
: "${CAPOS_ROOTFS:?set CAPOS_ROOTFS to the standard guest image}"
if [[ ! -c /dev/kvm ]] || ! (exec 3<>/dev/kvm); then
    echo "Cannot open /dev/kvm for reading and writing" >&2
    exit 1
fi
unset CAPOS_VM_HELPER
cargo build --locked -p capos
cli=$(cd "${CARGO_TARGET_DIR:-target}/debug" && pwd -P)/capos
guest=$("$cli" exec -- uname -s)
if [[ $guest != Linux ]]; then
    echo "Expected Linux from the guest, got '$guest'" >&2
    exit 1
fi
echo "Booted Linux with $cli, $CAPOS_LIBKRUN and $CAPOS_ROOTFS"
export CAPOS_REQUIRE_VM=1
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Test counts are per case, not per VM boot. Keep pre-boot refusals separate.
run_suite() {
    local suite=$1
    shift
    cargo test --locked -p capos --test "$suite" -- --test-threads=1 --color never --nocapture "$@" 2>&1 | tee "$tmp/log"
    if grep -Fq 'skipped:' "$tmp/log" || ! grep -Eq '^test result: ok\. [1-9][0-9]* passed; 0 failed; 0 ignored;' "$tmp/log"; then
        echo "Missing, ignored or skipped required tests in $suite" >&2
        exit 1
    fi
}

preboot=(grants_the_vm_cannot_honour_stop_the_call claude_rejects_extra_grants_or_missing_credentials_before_boot)
echo '=== Real VM tests ==='
run_suite vm --exact --skip "${preboot[0]}" --skip "${preboot[1]}"
echo '=== Pre-boot refusals (no VM) ==='
run_suite vm --exact "${preboot[@]}"
echo '=== Profile policy and simulated helpers (no VM) ==='
run_suite profile
echo '=== Structured exec results (no VM) ==='
run_suite exec_result

# A missing prerequisite permits an ordinary skip. A broken image never does.
probe=(cargo test --locked -p capos --test vm -- --exact a_command_runs_and_its_output_and_exit_code_come_back --nocapture)
expect_result() {
    local expected=$1 pattern=$2 result=success
    shift 2
    "$@" "${probe[@]}" >"$tmp/log" 2>&1 || result=failure
    if [[ $result != "$expected" ]] || ! grep -Fq "$pattern" "$tmp/log"; then
        cat "$tmp/log" >&2
        echo "Expected $expected and '$pattern'" >&2
        exit 1
    fi
    echo "Verified $* -> $expected with '$pattern'"
}
echo '=== Negative controls (intentional skips and failures) ==='
for var in CAPOS_LIBKRUN CAPOS_ROOTFS; do
    expect_result success "skipped: $var is not set" env -u "$var" CAPOS_REQUIRE_VM=0
    expect_result failure "VM required: $var is not set" env -u "$var"
done
mkdir "$tmp/empty"
for strict in 0 1; do
    expect_result failure 'microVM:' env CAPOS_ROOTFS="$tmp/empty" CAPOS_REQUIRE_VM="$strict"
done

if [[ -z ${CAPOS_CARGO_ROOTFS:-} ]]; then
    mkdir -p target
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    CAPOS_CARGO_ROOTFS="$PWD/target/guest-rootfs-cargo"
fi
CAPOS_CARGO_ROOTFS=$(cd "$CAPOS_CARGO_ROOTFS" && pwd -P)
if [[ $CAPOS_CARGO_ROOTFS -ef $CAPOS_ROOTFS ]]; then
    echo 'Use a separate Cargo image for CAPOS_CARGO_ROOTFS' >&2
    exit 1
fi
echo "=== Offline Cargo VM probes with $CAPOS_CARGO_ROOTFS ==="
CAPOS_ROOTFS="$CAPOS_CARGO_ROOTFS" sh probes/check-cargo.sh "$cli"
CAPOS_ROOTFS="$CAPOS_CARGO_ROOTFS" bash probes/check-cargo-cache.sh "$cli"
echo 'Linux VM acceptance passed. Required tests skipped: 0.'
