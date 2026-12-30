# Apple Silicon microVM

## Build and run from the repository root

Use native Apple Silicon macOS with Nix, Homebrew and Xcode command line
tools. If you already have Homebrew's `libkrun@1` and `libkrunfw@5` installed
or the bottles listed below cached, skip the fetch.

```sh
brew fetch --deps libkrun@1
nix develop -c just macos
target/capos run target/guests/probe.wasm \
    --vm runner --input 'exec runner -- uname -sm'
```

Expect `exit 0 Linux aarch64`. The launcher works outside the Nix shell.
Run `just macos` inside `nix develop` again after changing the host, guests,
rootfs or checkout location. The launcher records absolute paths at build
time and preserves the current working directory for workspace arguments.

The build prefers the versioned Homebrew libraries under `brew --prefix`.
Otherwise it copies four dylibs from cached bottles into `target/macos-libs`.
This avoids extracting archives on each run. The unversioned 2.x API
differs. Only the signed helper receives the library search path.
The full suite used cached bottles. The installed layout was tested
with a temporary Homebrew prefix populated from those same libraries.
A real Homebrew installation remains unverified.

## Standalone probe

To test the hypervisor with a tiny Linux executable and a C host, run

```sh
./probes/macos/from-cache.sh
```

The cache script expects the exact bottle versions listed below. Skip the
fetch if already cached. Homebrew may resolve newer versions over time.
This script extracts temporary copies and leaves Homebrew installations alone.
For an installed libkrun@1 and libkrunfw@5, use `./probes/macos/run.sh` directly.

Requires Xcode command line tools, Python 3 and rust-lld (set LLD to its
absolute path if needed). By default the script ad hoc signs a temporary C host executable
with the hypervisor entitlement. Only generated directories are shared. The
guest is a static Linux arm64 ELF built locally with clang and rust-lld.

A successful run exits with status zero and prints both lines among the VM logs.

```text
OverlayFS and control OK, vsock off
OverlayFS and control OK, vsock 1024 only
```

The directory descriptor checks are diagnostic. A `False` result means the
Linux path-based handoff needs a Darwin alternative.

## Run the Rust helper on Apple Silicon

From the repository root inside `nix develop`, build and sign a separate
copy of the CLI. Repeat after changing the helper.

```sh
just macos-helper
export CAPOS_VM_HELPER="$PWD/target/capos-vm-helper"
./probes/macos/from-cache.sh
```

With this variable set, the probe invokes the Rust helper directly with
a generated `ws0` fixture. The small Linux test executable occupies
`/bin/sh` in the disposable root. It ignores the init argument. Unset
`CAPOS_VM_HELPER` to repeat the standalone C test.

## Full VM tests (experimental)

Inside `nix develop` on Apple Silicon, run

```sh
just macos-vm-test
```

This builds and signs the helper, builds `target/guest-rootfs` and runs
the VM integration suite serially. It also runs the CLI outside the
checkout with a relative workspace path containing spaces. Darwin build tools assemble the Linux
closure using cached aarch64-linux packages. A Linux builder is needed
only if a Linux dependency cannot be substituted. The helper resolves the
Nix result link before passing the root directory to libkrun.

For a single test after building, use the same configuration as the CLI.

```sh
target/with-vm cargo test -p capos --test vm a_command_runs -- --nocapture
```

To force temporary bottle extraction even if Homebrew libraries are
installed, prefix a command with `./probes/macos/from-cache.sh` after
building the helper and rootfs with `just macos-vm`.

## Observations on macOS 26.7.2 arm64

- libkrun 1.19.8, libkrunfw 5.6.5, MoltenVK 1.4.2 and libepoxy 1.5.10.
- Hypervisor.framework VM creation and both Linux boots succeeded with one
  vCPU and 512 MiB. Creating a file in the root failed as expected.
- A writable host fixture shared read-only via virtiofs refused opening an
  existing file for writing and creating a new one. OverlayFS copied the
  modified byte to tmpfs. The host verified the original and received the
  result via the separate writable control mount.
- With implicit vsock disabled, ports 1024 and 1025 failed to connect.
  With an explicit device (TSI flags zero), port 1024 exchanged bytes with
  a local Unix socket and 1025 failed. This samples two ports only.
  Logs included a timesync bind error without vsock and a deferred proxy
  removal warning with vsock. Neither prevented completion.
- Neither /proc/self/fd nor /dev/fd resolved the child of an open directory.
  The Darwin executor stages a private copy from the granted directory
  handle before invoking the helper.

The separate full VM suite ran all 22 tests with the Nix rootfs and
`guest/init.sh`, including tar export, reviewed changes, HTTP proxying
and credential injection. These tests cover specific isolation cases.
