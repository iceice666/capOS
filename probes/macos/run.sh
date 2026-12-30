#!/bin/bash
set -euo pipefail
if [[ $(uname -sm) != "Darwin arm64" ]]; then
    echo "Requires native Apple Silicon macOS" >&2
    exit 1
fi
src=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d /private/tmp/capos-mac.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
mkdir -p root/{dev,proc,sys,tmp,work,ctl,merged,run,etc} ws0 control
printf A > ws0/file
: "${KRUN:=$(brew --prefix libkrun@1)}"
linker=lib/rustlib/aarch64-apple-darwin/bin/rust-lld
lld="${LLD:-$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/$linker}"
if [[ ! -x "$lld" && -z ${LLD:-} ]]; then
    lld="$(rustc --print sysroot)/$linker"
fi
if [[ ! -x "$lld" ]]; then
    echo "Set LLD to the absolute path of rust-lld" >&2
    exit 1
fi
if [[ -z ${PROBE_LIBS:-} ]]; then
    export PROBE_LIBS="$KRUN/lib:$(brew --prefix libkrunfw@5)/lib"
fi
clang -Wall -Werror --target=aarch64-linux-gnu -O2 -ffreestanding -c "$src/guest.c" -o guest.o
"$lld" -flavor gnu -static -o root/probe guest.o
if [[ -n ${CAPOS_VM_HELPER:-} ]]; then
    mkdir root/bin
    mv root/probe root/bin/sh
    export PROBE_KRUN="$KRUN/lib/libkrun.dylib"
else
    clang -Wall -Werror -I"$KRUN/include" "$src/host.c" -framework Hypervisor -L"$KRUN/lib" -lkrun -o host
    codesign -s - --entitlements "$src/hv.plist" host
fi
python3 "$src/check.py"
