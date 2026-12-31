"""Measure offline capos exec with generated inputs only. Run from repo root."""

import argparse
import csv
import json
import math
import os
import random
import re
import subprocess
import sys
import tempfile
import time
from decimal import Decimal, InvalidOperation
from pathlib import Path

CLI = str(Path(os.environ.get("CARGO_TARGET_DIR", "target"), "debug/capos").absolute())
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


def cargo_fixture(project):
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


def fixtures(base):
    project = base / "project"
    cargo_fixture(project)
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


PROFILE_CASES = ("plain", "miss", "hit", "five")


def profile_fixture(base):
    root = base / "sample"
    root.mkdir()
    cargo_fixture(root / "project")
    config = base / "config"
    env = environment(base, "build")
    helper = env.get("CAPOS_VM_HELPER", CLI) if sys.platform == "darwin" else CLI
    catalog = (
        f'helper = {json.dumps(helper)}\n'
        f'libkrun = {json.dumps(env["CAPOS_LIBKRUN"])}\n'
    )
    project = ""
    for app in ("plain", "cached"):
        cache = "true" if app == "cached" else "false"
        catalog += f"""
[apps.{app}]
command = "bench-{app}"
rootfs = {json.dumps(env["CAPOS_ROOTFS"])}
entry = "/bin/cargo"
workspace = "project"
access = "scratch"
arguments = "any"
cargo_cache = {cache}
"""
        project += f"""
[apps.{app}]
cwd = "project"
workspace = {{ project = "scratch" }}
cargo_cache = {cache}
"""
    (config / "catalog.toml").write_text(catalog)
    (root / "capos.toml").write_text(project)
    cli = [CLI, "--config-dir", str(config)]
    plan = subprocess.check_output(cli + ["plan", "--project", str(root)], env=env)
    token = plan.split()[-1].decode()
    subprocess.run(
        cli + ["approve", "--project", str(root), "--fingerprint", token],
        check=True, env=env,
    )


def measure_profile(base, case, *, padded=False):
    root = base / "sample"
    cli = [CLI, "--config-dir", str(base / "config")]
    app = "cached" if case in ("miss", "hit") else "plain"
    options = ["--project", str(root), "--app", app]
    build = ["build", "--offline", "--message-format=json"]
    if case == "five":
        args = cli + ["batch"] + options + ["--step", json.dumps(build)] * 5
    else:
        args = cli + ["exec"] + options + ["--"] + build
    env = environment(base, "build")
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        start = time.monotonic_ns()
        with subprocess.Popen(args, env=env, stdout=out, stderr=err) as child:
            _, status, usage = os.wait4(child.pid, 0)
            elapsed = time.monotonic_ns() - start
            child.returncode = os.waitstatus_to_exitcode(status)
        err.seek(0)
        log = err.read().decode()
        if child.returncode or (app == "cached" and f"capos: Cargo cache {case}" not in log):
            raise RuntimeError(f"{case}: {log}")
        out.seek(0)
        messages = [json.loads(line) for line in out]
    fresh = [m["fresh"] for m in messages if m["reason"] == "compiler-artifact"]
    # Cargo may rebuild again if the staged sources are newer than the
    # guest's first build timestamp. Count that work instead of excluding it.
    count = 5 if case == "five" else 1
    if padded:
        # One build script and one library. Verify both, including on a hit.
        expected = [case == "hit"] * 2
        if fresh != expected:
            raise RuntimeError(f"{case}: expected {expected}, got {fresh}: {log}")
    elif len(fresh) != count or fresh[0] != (case == "hit"):
        raise RuntimeError(f"{case}: unexpected Cargo freshness {fresh}: {log}")
    return {
        "case": case,
        "total_ms": elapsed / 1e6,
        "rebuilds": fresh.count(False),
        "rss_mib": usage.ru_maxrss / (1048576 if sys.platform == "darwin" else 1024),
    }


# Vary only the uncompressed target payload. Keep padding inside the VM so
# source staging and the amount of code to compile remain comparable.
PADDING_MIB = (0, 8, 32, 60)
PAD_BUILD = """
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
    std::fs::File::create(path.join("padding")).unwrap().set_len(SIZE).unwrap();
}
"""


def cache_sizes(base, rounds, rng):
    project = base / "sample/project"
    profile_fixture(base)
    rows = []
    cases = ("plain", "miss", "hit")
    with open("target/bench-cache-sizes.csv", "w", newline="") as stream:
        for trial in range(rounds):
            (project / "src/m0.rs").write_text(f"pub fn value() -> usize {{ {trial} }}\n")
            for size in rng.sample(PADDING_MIB, len(PADDING_MIB)):
                (project / "build.rs").write_text(PAD_BUILD.replace("SIZE", str(size << 20)))
                order = list(cases)
                order.insert(rng.randrange(3), order.pop(0))
                for case in order:
                    row = measure_profile(base, case, padded=True)
                    row["case"] = f"{size}MiB-{case}"
                    if case == "plain":
                        row["slot_mib"] = None
                    else:
                        slot, = (base / "config").glob("cargo-*-cached")
                        slot_size = slot.stat().st_size
                        if not (size << 20) < slot_size <= (64 << 20) + 64:
                            raise RuntimeError(f"unexpected cache file size: {slot_size}")
                        row["slot_mib"] = slot_size / 1048576
                    if not rows:
                        writer = csv.DictWriter(stream, fieldnames=row)
                        writer.writeheader()
                    writer.writerow(row)
                    rows.append(row)
                stream.flush()
                print(f"{trial + 1}/{rounds} +{size} MiB", file=sys.stderr)
    report(rows, [f"{n}MiB-{case}" for n in PADDING_MIB for case in cases])


def percentile(values, p):
    return sorted(values)[math.ceil(p * len(values)) - 1]


def read_samples(path, cases, runs):
    # Each shuffled round includes every case once. Validate the sequence too,
    # so a duplicated case cannot compensate for a missing one in another round.
    groups = {case: [] for case in cases}
    with open(path, newline="") as stream:
        reader = csv.DictReader(stream)
        for trial in range(1, runs + 1):
            seen = set()
            for _ in cases:
                row = next(reader, None)
                if not row or None in row or None in row.values():
                    raise ValueError(f"{path} round {trial}: missing or malformed sample")
                case = row.get("case")
                if case not in groups or case in seen:
                    raise ValueError(f"{path} round {trial}: unexpected case {case!r}")
                seen.add(case)
                sample = {}
                metrics = ["total_ms", "rss_mib"]
                if cases == PROFILE_CASES:
                    builds = int(row["rebuilds"])
                    expected = range(1, 6) if case == "five" else [int(case != "hit")]
                    if builds not in expected or (case == "hit" and "miss" not in seen):
                        raise ValueError(f"{path} round {trial}: invalid {case} cache result")
                    sample["rebuilds"] = builds
                else:
                    metrics.extend(["prepare_ms", "boot_ms", "first_ms", "finish_ms", "tmp_mib"])
                    if case in ("build", "restore", "batch"):
                        metrics.append("normalize_ms")
                    if case == "batch":
                        metrics.append("repeat_ms")
                    if case == "format":
                        metrics.append("diff_ms")
                for metric in metrics:
                    try:
                        value = Decimal(row[metric])
                    except (KeyError, InvalidOperation) as error:
                        raise ValueError(f"{path} round {trial}: missing {case} {metric}") from error
                    if not value.is_finite() or value < 0 or (metric == "total_ms" and not value):
                        raise ValueError(f"{path} round {trial}: invalid {case} {metric}")
                    sample[metric] = value
                groups[case].append(sample)
        if next(reader, None) is not None:
            raise ValueError(f"{path}: more than {runs} rounds")
    return groups


def verify(directory, runs):
    vm = read_samples(directory / "bench-vm.csv", CASES, runs)
    profiles = read_samples(directory / "bench-profiles.csv", PROFILE_CASES, runs)
    print("| case | n | p50 ms | p95 ms | max ms | RSS p50 MiB | tmp p50 MiB |")
    print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    medians = {}
    for case, rows in (vm | profiles).items():
        times = [r["total_ms"] for r in rows]
        medians[case] = percentile(times, 0.5)
        rss = percentile([r["rss_mib"] for r in rows], 0.5)
        tmp = f'{percentile([r["tmp_mib"] for r in rows], 0.5):.3f}' if case in vm else "—"
        print(f"| {case} | {len(rows)} | {medians[case]:.3f} | {percentile(times, 0.95):.3f} "
              f"| {max(times):.3f} | {rss:.3f} | {tmp} |")

    builds = [r["rebuilds"] for r in profiles["five"]]
    print(f"Batch compilations: {sum(builds)}/{5 * runs}, "
          f"{sum(n > 1 for n in builds)} rounds with extra builds.")
    plain = medians["plain"]
    saving = plain - medians["hit"]
    if saving > 0:
        cost = max(0, medians["miss"] - plain)
        print(f"Estimated further hits to break even: {math.ceil(cost / saving)}.")
    else:
        print("Cache hits do not save time at p50.")
    batch = medians["five"]
    print(f"Estimated savings vs 5 × plain p50: {5 * plain - batch:.3f} ms "
          f"({(1 - batch / (5 * plain)):.1%}).")


def report(rows, cases):
    print("case metric p50 p95 max")
    for case in cases:
        for key in list(rows[0])[1:]:
            values = [r[key] for r in rows if r["case"] == case and r[key] is not None]
            if values:
                p50, p95 = (percentile(values, p) for p in (0.5, 0.95))
                print(f"{case} {key} {p50:.3f} {p95:.3f} {max(values):.3f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=30)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--verify", action="store_true",
                      help="validate and summarize the two existing benchmark CSVs offline")
    mode.add_argument("--profiles", action="store_true",
                      help="measure approved Cargo apps and batch execution")
    mode.add_argument("--cache-sizes", action="store_true",
                      help="compare cold, publish and restore costs at four cache sizes")
    options = parser.parse_args()
    if options.runs < 1:
        parser.error("--runs must be positive")
    if options.verify:
        try:
            return verify(Path("target"), options.runs)
        except (OSError, ValueError, KeyError, csv.Error) as error:
            parser.error(f"invalid benchmark data: {error}")
    rows = []
    rng = random.Random(42)
    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory).resolve()
        for name in ("config", "temp"):
            (base / name).mkdir(mode=0o700)
        if options.cache_sizes:
            return cache_sizes(base, options.runs, rng)
        if options.profiles:
            profile_fixture(base)
            cases, run, output = PROFILE_CASES, measure_profile, "target/bench-profiles.csv"
        else:
            fixtures(base)
            cases, run, output = CASES, measure, "target/bench-vm.csv"
        with open(output, "w", newline="") as stream:
            for trial in range(options.runs):
                order = rng.sample(cases, len(cases))
                if options.profiles:
                    # Force a real miss without touching the private cache.
                    (base / "sample/project/src/m0.rs").write_text(
                        f"pub fn value() -> usize {{ {trial} }}\n"
                    )
                    if order.index("miss") > order.index("hit"):
                        order.reverse()
                for case in order:
                    row = run(base, case)
                    if not rows:
                        writer = csv.DictWriter(stream, fieldnames=row)
                        writer.writeheader()
                    writer.writerow(row)
                    rows.append(row)
                stream.flush()
                print(f"{trial + 1}/{options.runs}", file=sys.stderr)
    report(rows, cases)


if __name__ == "__main__":
    main()
