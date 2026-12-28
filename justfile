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
