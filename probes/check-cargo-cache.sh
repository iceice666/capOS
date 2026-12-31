#!/bin/bash
# Resolve the CLI before entering either temporary project.
set -euo pipefail
base=$(mktemp -d)
trap 'rm -rf "$base"' EXIT
private="$base/private"
mkdir -m 700 "$private"
binary=${1:-${CARGO_TARGET_DIR:-target}/debug/capos}
if [[ $binary != /* ]]; then binary="$PWD/$binary"; fi
cli=("$binary" --config-dir "$private")
cat > "$private/catalog.toml" <<CAT
helper = "${CAPOS_VM_HELPER:-$binary}"
libkrun = "$CAPOS_LIBKRUN"
[apps.build]
command = "offline-cargo"
rootfs = "$CAPOS_ROOTFS"
entry = "/bin/cargo"
workspace = "crate"
access = "scratch"
arguments = "any"
cargo_cache = true
CAT

approve() {
    local plan
    plan=$("${cli[@]}" plan)
    grep -q 'private Cargo target cache' <<< "$plan"
    "${cli[@]}" approve --fingerprint "$(awk '/^fingerprint/{print $2}' <<< "$plan")"
}

build() {
    local expected=$1 fresh=false
    shift
    if [ "$expected" = hit ]; then fresh=true; fi
    "${cli[@]}" exec --app build -- build --offline --message-format=json "$@" > "$base/out" 2> "$base/log" || {
        cat "$base/log" >&2
        return 1
    }
    cat "$base/log" >&2
    grep -qx "capos: Cargo cache $expected" "$base/log"
    grep -q "\"fresh\":$fresh" "$base/out"
    test ! -e crate/target
    test ! -e crate/Cargo.lock
}

mkdir -p "$base/first/crate/src"
cd "$base/first"
cat > capos.toml <<'TOML'
[apps.build]
cwd = "crate"
cargo_cache = true
[apps.build.workspace]
crate = "scratch"
TOML
cat > crate/Cargo.toml <<'TOML'
[package]
name = "cached"
version = "0.1.0"
edition = "2024"
TOML
echo 'pub fn value() -> u8 { 1 }' > crate/src/lib.rs
cp -R "$base/first" "$base/second"
approve
build miss
build hit
slots=("$private"/cargo-*-build)
slot=${slots[0]}
test -f "$slot"
if "${cli[@]}" exec --app build -- build --invalid-option; then exit 1; fi
build hit
cd "$base/second"
approve
build miss
cd "$base/first"
build hit
echo 'pub fn value() -> u8 { 2 }' > crate/src/lib.rs
build miss
build hit
build miss --lib
approve
build miss --lib
printf damaged >> "$slot"
build miss --lib
touch -t 200001010000 "$slot"
build miss --lib
"${cli[@]}" revoke
test ! -e "$slot"
approve
build miss --lib
# Oversized archives must not replace a valid slot or fail the build.
cat > crate/build.rs <<'RS'
fn main() {
    let file = std::fs::File::create("/tmp/target/too-large").unwrap();
    file.set_len(65 * 1024 * 1024).unwrap();
}
RS
build miss --lib
grep -q 'Cargo cache not saved: .*64 MiB' "$base/log"
mv crate/build.rs "$base/oversized.rs"
build hit --lib
cd "$base/second"
build hit
echo "Private Cargo cache isolation, invalidation and revocation passed"

# A batch shares one cache slot. Changing only the order must invalidate it.
steps=('["--version"]' '["build","--offline","--message-format=json"]')
for pair in '0 1 miss' '0 1 hit' '1 0 miss'; do
    read -r first second expected <<< "$pair"
    "${cli[@]}" batch --app build --step "${steps[$first]}" --step "${steps[$second]}" \
        >"$base/out" 2>"$base/log"
    grep -qx "capos: Cargo cache $expected" "$base/log"
    grep -q '^cargo ' "$base/out"
    grep -q '"reason":"compiler-artifact"' "$base/out"
done
echo "Batch cache reuse and ordering passed"

# A cold batch should compile once even when the guest RTC starts behind.
"${cli[@]}" batch --app build --step "${steps[1]}" --step "${steps[1]}" \
    >"$base/out" 2>"$base/log"
grep -qx 'capos: Cargo cache miss' "$base/log"
python3 - "$base/out" <<'PY'
import json
import sys

with open(sys.argv[1]) as stream:
    messages = map(json.loads, stream)
    fresh = [m["fresh"] for m in messages if m["reason"] == "compiler-artifact"]
if fresh != [False, True]:
    raise SystemExit(f"expected one compilation followed by reuse, got {fresh}")
PY
echo "Repeated build reused the first step's output"
