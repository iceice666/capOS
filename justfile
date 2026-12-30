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

# Keep the formatter and its compiler dependencies out of the default image.
[macos]
macos-rustfmt: macos
    nix build .#guest-rootfs-rustfmt --out-link target/guest-rootfs-rustfmt
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-rustfmt" target/debug/capos exec --workspace ws=crates/script/src -- rustfmt --edition 2024 --check ws/lib.rs
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-rustfmt" target/debug/capos run target/guests/probe.wasm --workspace ws=crates/script/src:ro --vm runner --input 'exec runner with ws -- rustfmt --edition 2024 --check ws/lib.rs' | grep -Ex '1 ok exit 0[[:space:]]*'

# Build and exercise the optional Linux toolchain in a disposable workspace.
[macos]
macos-cargo: macos
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-cargo" sh probes/check-cargo.sh target/debug/capos
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-cargo" bash probes/check-cargo-cache.sh

# Exercise a private test registry and a separate offline build VM.
[macos]
macos-npm: macos
    nix build .#guest-rootfs-npm --out-link target/guest-rootfs-npm
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-npm" cargo test -p capos --test npm -- --ignored --nocapture --test-threads=1

# Exercise catalog approval and direnv without changing the user's HOME.
[macos]
macos-profile: macos
    target/with-vm bash probes/check-profile.sh

# Run the installed Codex CLI with an isolated HOME and local Responses stream.
[macos]
macos-codex-native:
    cargo build -p capos
    target/debug/capos codex --native --check --max-requests 1
    target/debug/capos codex --native --subscription --check --max-requests 1
    cargo test -p capos --bin capos codex::tests::installed_codex_executes_a_shell_command_offline -- --ignored --exact
    bash probes/check-codex-profile.sh

# Test the installed macOS client with dummy credentials and no upstream.
[macos]
macos-claude-native:
    cargo build -p capos
    target/debug/capos claude --native --check --max-requests 1

# Supply CAPOS_CLAUDE_BIN or explicitly stage the Linux CLI with
# python3 probes/prepare-claude.py. The check serves a local Messages reply.
[macos]
macos-claude: macos
    nix build .#guest-rootfs-claude --out-link target/guest-rootfs-claude
    target/with-vm target/debug/capos claude --check -- 'Reply with OK'
    target/with-vm target/debug/capos claude --check --subscription --max-requests 1

[linux]
linux-claude:
    cargo build -p capos
    nix build .#guest-rootfs-claude --out-link target/guest-rootfs-claude
    export CAPOS_CLAUDE_ROOTFS="$PWD/target/guest-rootfs-claude" CAPOS_CLAUDE_BIN="${CAPOS_CLAUDE_BIN:-$PWD/target/claude-code/claude}" && \
        target/debug/capos claude --check -- 'Reply with OK' && \
        target/debug/capos claude --check --subscription --max-requests 1

# Compare fresh VMs, a restored Cargo target and five builds in one boot.
[macos]
macos-bench runs="30": macos
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    nix build .#guest-rootfs-rustfmt --out-link target/guest-rootfs-rustfmt
    target/with-vm python3 probes/bench-vm.py --runs {{quote(runs)}}

[linux]
linux-bench runs="30":
    cargo build -p capos
    nix build .#guest-rootfs --out-link target/guest-rootfs
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    nix build .#guest-rootfs-rustfmt --out-link target/guest-rootfs-rustfmt
    python3 probes/bench-vm.py --runs {{quote(runs)}}

# Measure actual profile approval checks, cache transfer and batch execution.
[macos]
macos-profile-bench runs="30": macos
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    target/with-vm python3 probes/bench-vm.py --profiles --runs {{quote(runs)}}

[linux]
linux-profile-bench runs="30":
    cargo build -p capos
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    python3 probes/bench-vm.py --profiles --runs {{quote(runs)}}

# Compare real cache transfer costs with controlled, guest-only padding.
[macos]
macos-cache-bench runs="5": macos
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    target/with-vm python3 probes/bench-vm.py --cache-sizes --runs {{quote(runs)}}

[linux]
linux-cache-bench runs="5":
    cargo build -p capos
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    python3 probes/bench-vm.py --cache-sizes --runs {{quote(runs)}}
