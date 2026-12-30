#!/bin/bash
# Use verified bottles already fetched by Homebrew without installing them.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d /private/tmp/capos-bottles.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
source "$src/runtime.sh"
extract_bottles "$tmp"
export KRUN
export PROBE_LIBS="$KRUN/lib:$firmware:$molten:$epoxy"
if (( $# == 0 )); then
    "$src/run.sh"
else
    helper=${CAPOS_VM_HELPER:-"$src/../../target/capos-vm-helper"}
    export CAPOS_ROOTFS="${CAPOS_ROOTFS:-$src/../../target/guest-rootfs}"
    if [[ ! -x "$helper" || ! -f "$CAPOS_ROOTFS/capos-init" ]]; then
        echo "Build the helper and rootfs with just macos-vm first" >&2
        exit 1
    fi
    write_helper "$tmp/helper" "$PROBE_LIBS" "$helper"
    export CAPOS_VM_HELPER="$tmp/helper"
    export CAPOS_LIBKRUN="$KRUN/lib/libkrun.dylib"
    "$@"
fi
