# Run inside `nix develop`.

guest_target := env("CARGO_TARGET_DIR", "target") / "wasm32-unknown-unknown/release"

default: test

# Build both guests and turn them into components under target/guests/.
guests:
    cargo build --release --target wasm32-unknown-unknown -p capos-guest-probe -p capos-guest-reader
    mkdir -p target/guests
    wasm-tools component new {{quote(guest_target)}}/capos_guest_probe.wasm -o target/guests/probe.wasm
    wasm-tools component new {{quote(guest_target)}}/capos_guest_reader.wasm -o target/guests/reader.wasm

test:
    cargo test

# Run reviewed changes on the host, including real microVM tests.
host-test: check
    #!/bin/bash
    set -euo pipefail
    export CARGO_TARGET_DIR="$PWD/target"
    case "$(uname -sm)" in
        "Darwin arm64")
            just macos
            runner=target/with-vm
            ;;
        Linux\ *)
            cargo build --locked -p capos
            runner=env
            ;;
        *)
            echo "Host tests require Apple Silicon macOS or Linux with KVM" >&2
            exit 1
            ;;
    esac
    guest=$("$runner" target/debug/capos exec -- uname -s)
    if [[ "$guest" != Linux ]]; then
        echo "Expected Linux from the guest, got '$guest'" >&2
        exit 1
    fi
    echo "Linux guest booted. Running host tests with CAPOS_REQUIRE_VM=1."
    CAPOS_REQUIRE_VM=1 "$runner" cargo test --locked --no-fail-fast -- --test-threads=1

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
    CAPOS_REQUIRE_VM=1 target/with-vm cargo test -p capos --test vm -- --nocapture --test-threads=1
    ./probes/macos/check-cli.sh

# Use the Linux devShell's standard image for VM tests and a separate Cargo image.
[linux]
linux-vm-test: check
    bash probes/check-linux-vm.sh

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
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-cargo" bash probes/check-cargo-cache.sh target/debug/capos

# Exercise a private test registry and a separate offline build VM.
[macos]
macos-npm: macos
    nix build .#guest-rootfs-npm --out-link target/guest-rootfs-npm
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-npm" cargo test -p capos --test npm -- --ignored --nocapture --test-threads=1

# Exercise hashed wheel downloads and the two independent offline boots.
[macos]
macos-pip: macos
    nix build .#guest-rootfs-pip --out-link target/guest-rootfs-pip
    target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-pip" cargo test -p capos --test pip -- --ignored --nocapture --test-threads=1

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

# Pin this project's devShell tools and locked crate sources for a private profile.
[macos]
macos-codex-prepare:
    #!/bin/bash
    set -euo pipefail
    umask 077
    config="$HOME/.config/capos"
    mkdir -p "$config"
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    cargo vendor --locked --versioned-dirs "$tmp/vendor" > /dev/null
    vendor=$(nix-store --add "$tmp/vendor")
    nix build .#codex-tools --out-link "$config/codex-tools"
    nix-store --realise "$vendor" --add-root "$config/codex-vendor"

# Verify the filtered Git snapshot and run a build via Codex's real shell tool.
[macos]
macos-codex-tools:
    bundle="$(nix build .#codex-tools --no-link --print-out-paths)" && export CAPOS_CODEX_TOOLS="$bundle" && \
        cargo test -p capos --bin capos -- --ignored --exact --test-threads=1 \
            codex::baseline::tests::git_diff_starts_at_the_filtered_project_copy \
            codex::export::tests::exports_only_commits_after_the_baseline \
            codex::tests::installed_codex_uses_the_approved_development_tools && \
        cargo test -p capos --test codex_profile git_preferences_only_reach_an_approved_opt_in_session -- --ignored --exact && \
        cargo test -p capos --test codex_profile history_ -- --ignored --test-threads=1

# Exercise both direnv hooks and actual Seatbelt sessions on the host.
[macos]
macos-shell:
    cargo build --locked -p capos
    python3 probes/check-shell-hooks.py "{{env("CARGO_TARGET_DIR", "target")}}/debug/capos"
    CAPOS_CODEX_TOOLS="$HOME/.config/capos/codex-tools" cargo test -p capos --test codex_profile interactive_shell_ -- --include-ignored

# Exercise separate PTY and socket sandboxes with the macos-codex-prepare outputs.
[macos]
macos-socket-tests:
    export CAPOS_CODEX_TOOLS="$HOME/.config/capos/codex-tools" CAPOS_CODEX_VENDOR="$HOME/.config/capos/codex-vendor" && \
        cargo test -p capos --offline --bin capos -- --include-ignored --test-threads=1 \
            native::test_broker:: native::test_runner:: native::test_mcp:: && \
        cargo test -p capos --offline --test codex_profile socket_tests -- --include-ignored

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
    cargo build --locked -p capos
    mkdir -p target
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
    cargo build --locked -p capos
    mkdir -p target
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    python3 probes/bench-vm.py --profiles --runs {{quote(runs)}}

# Validate both CSVs and summarize timings without starting a VM.
bench-report runs="30":
    python3 probes/bench-vm.py --verify --runs {{quote(runs)}}

# Compare real cache transfer costs with controlled, guest-only padding.
[macos]
macos-cache-bench runs="5": macos
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    target/with-vm python3 probes/bench-vm.py --cache-sizes --runs {{quote(runs)}}

[linux]
linux-cache-bench runs="5":
    cargo build --locked -p capos
    mkdir -p target
    nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo
    python3 probes/bench-vm.py --cache-sizes --runs {{quote(runs)}}
