# Apple Silicon microVM probe

This standalone probe tests the [proposed Darwin backend](../../docs/general-purpose-execution.md)
without sharing the checkout or starting the capOS runtime.

## Run from the repository root

```sh
brew fetch --deps libkrun@1
./probes/macos/from-cache.sh
```

The cache script expects the exact bottle versions listed below. Skip the
fetch if already cached. Homebrew may resolve newer versions over time.
This script extracts temporary copies and leaves Homebrew installations alone.
For an installed libkrun@1 and libkrunfw@5, use `./probes/macos/run.sh` directly.
The installed layout has not been tested here. The unversioned 2.x API differs.

Requires Xcode command line tools, Python 3 and rust-lld (set LLD to its
absolute path if needed). The script ad hoc signs a temporary host executable
with the hypervisor entitlement. Only generated directories are shared. The
guest is a static Linux arm64 ELF built locally with clang and rust-lld.

A successful run exits with status zero and prints both lines among the VM logs.

```text
OverlayFS and control OK, vsock off
OverlayFS and control OK, vsock 1024 only
```

The directory descriptor checks are diagnostic. A `False` result means the
Linux path-based handoff needs a Darwin alternative.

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
  For the first Darwin backend, stage a private input copy from the granted
  directory handle. Do not reopen the original host pathname.

This test does not boot the Nix rootfs or exercise guest/init.sh, tar export,
HTTP proxying or complete network isolation. Next build the aarch64-linux
closure on Linux and repeat with the actual init and a signed helper.
