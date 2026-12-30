#!/bin/sh
# Run with CAPOS_ROOTFS pointing at the Cargo image. Only the test project
# is mounted. The build script must see its changes, and the host must not.
set -eu
project=$(mktemp -d)
trap 'rm -rf "$project"' EXIT
mkdir "$project/src"
cat > "$project/Cargo.toml" <<'TOML'
[package]
name = "offline-demo"
version = "0.1.0"
edition = "2024"
TOML
cat > "$project/build.rs" <<'RS'
use std::{env, fs, path::Path};

fn main() {
    fs::write("generated.txt", "built inside VM").unwrap();
    fs::write(Path::new(&env::var_os("HOME").unwrap()).join("state"), "local").unwrap();
    assert!(env::var_os("HTTP_PROXY").is_none());
    assert!(Path::new(&env::var_os("OUT_DIR").unwrap()).starts_with("/tmp/target"));
}
RS
cat > "$project/src/main.rs" <<'RS'
fn main() {
    println!("{}", include_str!("../generated.txt"));
}
RS
output=$("$1" exec --scratch "project=$project" -- sh -ec '
    cd project
    cargo run --offline
    test -f "$HOME/state"
    test -x "$CARGO_TARGET_DIR/debug/offline-demo"
    test ! -e target
')
test "$output" = 'built inside VM'
test ! -e "$project/generated.txt"
test ! -e "$project/Cargo.lock"
test ! -e "$project/target"
echo "Offline Cargo build passed. Generated files stayed in the VM."
