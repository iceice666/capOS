# Run inside `nix develop`.

guest_target := "target/wasm32-unknown-unknown/release"

default: test

# Build both guests and turn them into components under target/guests/.
guests:
    cargo build --release --target wasm32-unknown-unknown -p capos-guest-probe -p capos-guest-reader
    mkdir -p target/guests
    wasm-tools component new {{guest_target}}/capos_guest_probe.wasm -o target/guests/probe.wasm
    wasm-tools component new {{guest_target}}/capos_guest_reader.wasm -o target/guests/reader.wasm

test:
    cargo test

fmt:
    cargo fmt --all

check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy --target wasm32-unknown-unknown -p capos-guest-probe -p capos-guest-reader -- -D warnings

# Show the effect manifest of both guests.
inspect: guests
    cargo run -q -- inspect target/guests/probe.wasm
    cargo run -q -- inspect target/guests/reader.wasm

# Sign a separate copy so the normal CLI needs no hypervisor entitlement.
[macos]
macos-helper:
    cargo build -p capos
    cp target/debug/capos target/capos-vm-helper
    codesign --force --sign - --entitlements probes/macos/hv.plist target/capos-vm-helper

# Assemble the arm64 Linux guest on Apple Silicon.
[macos]
macos-vm: macos-helper
    nix build .#guest-rootfs --out-link target/guest-rootfs

# Prepare a project-local CLI, signed helper, rootfs and Wasm guests.
[macos]
macos: macos-vm guests
    ./probes/macos/prepare.sh

# Exercise the same runtime used by target/capos.
[macos]
macos-vm-test: macos
    target/with-vm cargo test -p capos --test vm -- --nocapture --test-threads=1
    ./probes/macos/check-cli.sh
