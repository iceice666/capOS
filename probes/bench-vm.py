"""Measure offline capos exec with generated inputs only. Run from repo root."""

import argparse
import csv
import math
import os
import random
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

CLI = "target/debug/capos"
CASES = ("empty", "format", "build", "restore", "batch")
# Cache bytes cross the host as an opaque blob. Only the disposable guest
# unpacks them. Normalize source timestamps for this immutable fixture because
# Darwin staging creates new files on every invocation.
BUILD = """
cd project
normalize=$EPOCHREALTIME
touch -t 200001010000 Cargo.toml src/*.rs
build() {
    cargo build --offline --message-format=json > /tmp/messages
    grep -q '"fresh":'"$1" /tmp/messages
}
"""
COMMAND = """
started=$EPOCHREALTIME
case "$1" in
    empty) : ;;
    format) rustfmt --edition 2024 project/lib.rs ;;
    restore)
        tar -C "$CARGO_TARGET_DIR" -xf ../cache/target.tar
        build true ;;
    build|batch) build false ;;
esac
first=$EPOCHREALTIME
if [ "$1" = batch ]; then
    for i in 1 2 3 4; do build true; done
fi
echo "${normalize:-$started} $started $first $EPOCHREALTIME"
df -k /tmp /layers
"""


def fixtures(base):
    project = base / "project"
    src = project / "src"
    src.mkdir(parents=True)
    (project / "Cargo.toml").write_text(
        '[package]\nname="fixture"\nversion="0.1.0"\nedition="2024"\n'
        '[profile.dev]\ndebug=0\nincremental=false\n'
    )
    modules = []
    for n in range(256):
        modules.append(f"pub mod m{n};\n")
        (src / f"m{n}.rs").write_text(f"pub fn value() -> usize {{ {n} }}\n")
    (src / "lib.rs").write_text("".join(modules))
    formatter = base / "formatter"
    formatter.mkdir()
    (formatter / "lib.rs").write_text("pub fn value()->usize{42}\n")
    cache = base / "cache"
    cache.mkdir()
    seed = BUILD + 'build false\ntar -C "$CARGO_TARGET_DIR" -cf - .'
    data = subprocess.check_output(
        [CLI, "exec", "--scratch", f"project={project}", "--", "bash", "-ec", seed],
        env=environment(base, "build"),
    )
    if not 0 < len(data) < 4 * 1024 * 1024:
        raise RuntimeError("unexpected or truncated cache")
    (cache / "target.tar").write_bytes(data)
    print(f"Cache seed: {len(data)} bytes", file=sys.stderr)


def environment(base, case):
    image = {"format": "-rustfmt", "empty": ""}.get(case, "-cargo")
    return dict(
        os.environ,
        TMPDIR=str(base / "temp"),
        CAPOS_ROOTFS=str(Path("target/guest-rootfs" + image).resolve(strict=True)),
    )


def measure(base, case):
    env = environment(base, case)
    cli = [CLI, "--config-dir", str(base / "config")]
    args = cli + ["exec"]
    script = COMMAND
    if case == "format":
        args += ["--review", f"project={base}/formatter", "--defer"]
    elif case != "empty":
        args += ["--scratch", f"project={base}/project"]
        if case == "restore":
            args += ["--workspace", f"cache={base}/cache"]
        script = BUILD + COMMAND
    args += ["--", "bash", "-ec", script, "bench", case]
    # Observe existing protocol files in an otherwise empty TMPDIR. No clock
    # synchronization with the guest or changes to the runtime are required.
    temp = base / "temp"
    control = prepared = ready = finished = None
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        start = time.monotonic_ns()
        with subprocess.Popen(args, env=env, stdout=out, stderr=err) as child:
            while True:
                pid, status, usage = os.wait4(child.pid, os.WNOHANG)
                if pid:
                    end = time.monotonic_ns()
                    child.returncode = os.waitstatus_to_exitcode(status)
                    break
                if prepared is None:
                    for path in temp.glob("*/control/run.sh"):
                        control = path.parent
                        prepared = time.monotonic_ns()
                        break
                if control and ready is None and (control / "stdout").exists():
                    ready = time.monotonic_ns()
                if ready and not finished:
                    try:
                        if (control / "stdout").stat().st_size:
                            finished = time.monotonic_ns()
                    except FileNotFoundError:
                        pass
                time.sleep(0.001)
        err.seek(0)
        log = err.read().decode()
        if child.returncode or not finished:
            raise RuntimeError(
                f"{case}: missing VM result or timing marker "
                f"({prepared=}, {ready=}, {finished=}): {log}"
            )
        out.seek(0)
        times, _, tmp, layers = out.read().decode().splitlines()
    normalize, before, first, last = map(float, times.split())
    diff = 0
    if case == "format":
        receipt = re.search(r"^capos: saved change set ([0-9a-f]{64})$", log, re.M)
        if not receipt:
            raise RuntimeError(log)
        change = receipt[1]
        begin = time.monotonic_ns()
        preview = subprocess.run(cli + ["diff", change], env=env, check=True, capture_output=True)
        diff = time.monotonic_ns() - begin
        if b"+pub fn value() -> usize {" not in preview.stdout:
            raise RuntimeError(preview.stdout)
        subprocess.run(cli + ["discard", change], env=env, check=True)
    if not normalize <= before <= first <= last:
        raise RuntimeError(f"{case}: guest clock moved backwards")
    cargo = case in ("build", "batch", "restore")
    return {
        "case": case,
        "total_ms": (end - start) / 1e6,
        "prepare_ms": (prepared - start) / 1e6,
        "boot_ms": (ready - prepared) / 1e6,
        "normalize_ms": (before - normalize) * 1000 if cargo else None,
        "first_ms": (first - before) * 1000,
        "repeat_ms": (last - first) * 1000 / 4 if case == "batch" else None,
        "finish_ms": (end - finished) / 1e6,
        "diff_ms": diff / 1e6 if diff else None,
        "rss_mib": usage.ru_maxrss / (1048576 if sys.platform == "darwin" else 1024),
        "tmp_mib": sum(int(line.split()[2]) for line in (tmp, layers)) / 1024,
    }


def report(rows):
    print("case metric p50 p95 max")
    for case in CASES:
        for key in list(rows[0])[1:]:
            values = sorted(r[key] for r in rows if r["case"] == case and r[key] is not None)
            if values:
                p50, p95 = (values[math.ceil(p * len(values)) - 1] for p in (0.5, 0.95))
                print(f"{case} {key} {p50:.3f} {p95:.3f} {max(values):.3f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=30)
    options = parser.parse_args()
    if options.runs < 1:
        parser.error("--runs must be positive")
    rows = []
    rng = random.Random(42)
    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory).resolve()
        for name in ("config", "temp"):
            (base / name).mkdir(mode=0o700)
        fixtures(base)
        with open("target/bench-vm.csv", "w", newline="") as stream:
            for trial in range(options.runs):
                for case in rng.sample(CASES, len(CASES)):
                    row = measure(base, case)
                    if not rows:
                        writer = csv.DictWriter(stream, fieldnames=row)
                        writer.writeheader()
                    writer.writerow(row)
                    rows.append(row)
                stream.flush()
                print(f"{trial + 1}/{options.runs}", file=sys.stderr)
    report(rows)


if __name__ == "__main__":
    main()
