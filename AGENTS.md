# Repository Guidelines

## Project Structure

- `crates/host/` contains the `capos` CLI, Wasmtime runtime, and manifest inspection code. Capability handlers live in `src/handlers/` within this crate.
- `crates/script/` defines the command language shared by the probe guest and the host’s capability predictor. Keep permission checks in host handlers. Predictions only inform the person granting access.
- `wit/capos.wit` defines the host–guest interface. The WebAssembly components live in `guests/probe/` and `guests/reader/`. The separate `guest/init.sh` starts the Linux microVM environment.

## Build and Development

Run `nix develop` from the repository root to load Rust, the `wasm32-unknown-unknown` target, `wasm-tools`, and `just`.

- `cargo build` builds the host and script crates by default.
- `just guests` builds both release components under `target/guests/`.
- `just inspect` builds the guests and runs the CLI to display their effect manifests.
- `just test` runs `cargo test`. Integration test helpers build the guest components as needed.
- `just fmt` formats the Rust workspace. Run `just check` before submitting changes to verify formatting and run Clippy with warnings treated as errors for the workspace and Wasm guests.

## Coding Style and Naming

Use Rust 2024 and rustfmt’s four-space indentation. Use `snake_case` for modules and functions, `UpperCamelCase` for types and traits, and `SCREAMING_SNAKE_CASE` for constants.

## Testing Guidelines

Use Rust’s built-in `#[test]` framework. Keep unit tests beside the implementation and integration tests in `crates/host/tests/`. Reuse fixtures from `common/mod.rs`. Name tests after observable behavior, such as `read_only_workspace_rejects_writes`. Run `cargo test -p capos --test sandbox` for focused end-to-end checks.

MicroVM tests run only on Linux. Use `cargo test -p capos --test vm -- --nocapture` to see skip messages. Tests can pass without booting a VM when KVM, `CAPOS_LIBKRUN`, or `CAPOS_ROOTFS` is unavailable.

## Commits and Pull Requests

Follow the history’s `type(scope): imperative summary` pattern, for example `feat(host/sandbox): add capability-based sandbox`. In pull requests, describe behavior and permission changes, link relevant issues, and list checks run. Flag any skipped VM tests.
