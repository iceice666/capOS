#!/bin/bash
# Prepare a local CLI and VM test runner without changing the user's shell.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
source "$src/runtime.sh"
target=$(cd "$src/../../target" && pwd)
if [[ ! -x "$target/capos-vm-helper" || ! -f "$target/guest-rootfs/capos-init" ]]; then
    echo "Run just macos-vm first" >&2
    exit 1
fi
if [[ "$target" == *:* ]]; then
    echo "The library search path cannot contain a colon" >&2
    exit 1
fi

# Only use the 1.x ABI. Homebrew relocates its linked dependencies, but
# libkrun still opens the firmware by basename at runtime.
tmp=$(mktemp -d "$target/.macos.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
prefix=$(brew --prefix)
krun="$prefix/opt/libkrun@1/lib"
fw="$prefix/opt/libkrunfw@5/lib"
if [[ -f "$krun/libkrun.1.dylib" && -f "$fw/libkrunfw.5.dylib" ]]; then
    echo "Using installed libkrun@1 and libkrunfw@5"
    libs="$krun:$fw"
else
    echo "Using cached Homebrew bottles"
    extract_bottles "$tmp"
    krun="$target/macos-libs"
    mkdir -p "$krun"
    cp -L "$KRUN/lib/libkrun.1.dylib" "$firmware/libkrunfw.5.dylib" \
        "$molten/libMoltenVK.dylib" "$epoxy/libepoxy.0.dylib" "$tmp/"
    mv -f "$tmp"/*.dylib "$krun/"
    libs="$krun"
fi

write_helper "$tmp/macos-helper" "$libs" "$target/capos-vm-helper"
{
    echo '#!/bin/bash'
    printf 'export CAPOS_VM_HELPER=%q\n' "$target/macos-helper"
    printf 'export CAPOS_LIBKRUN=%q\n' "$krun/libkrun.1.dylib"
    printf 'export CAPOS_ROOTFS=%q\n' "$target/guest-rootfs"
    cat <<'EOF'
if [[ -z ${CAPOS_CLAUDE_ROOTFS:-} && -f "${CAPOS_ROOTFS}-claude/capos-init" ]]; then
    export CAPOS_CLAUDE_ROOTFS="${CAPOS_ROOTFS}-claude"
fi
if [[ -z ${CAPOS_CLAUDE_BIN:-} && -f "${CAPOS_ROOTFS%/*}/claude-code/claude" ]]; then
    export CAPOS_CLAUDE_BIN="${CAPOS_ROOTFS%/*}/claude-code/claude"
fi
EOF
    echo 'exec "$@"'
} > "$tmp/with-vm"
{
    echo '#!/bin/bash'
    printf 'exec %q %q "$@"\n' "$target/with-vm" "$target/debug/capos"
} > "$tmp/capos"
chmod 700 "$tmp/with-vm" "$tmp/capos"
mv -f "$tmp/macos-helper" "$tmp/with-vm" "$tmp/capos" "$target/"
