"""Supervise two disposable VMs, with and without a mapped vsock port."""
import os
from pathlib import Path
import socket
import subprocess

env = {"PATH": "/usr/bin:/bin"}
if os.getenv("PROBE_LIBS"):
    env["DYLD_LIBRARY_PATH"] = os.environ["PROBE_LIBS"]

with open("ws0/file", "rb") as original:
    directory = os.open("ws0", os.O_RDONLY)
    for prefix in ("/proc/self/fd", "/dev/fd"):
        path = f"{prefix}/{directory}/file"
        print(prefix, "resolves child:", os.path.exists(path) and
              os.path.samestat(os.stat(path), os.fstat(original.fileno())), flush=True)
    os.close(directory)


def run(server=None):
    helper = os.getenv("CAPOS_VM_HELPER")
    if helper:
        args = [helper, "vm-helper", "--libkrun", os.environ["PROBE_KRUN"],
                "--rootfs", str(Path.cwd() / "root"),
                "--control", str(Path.cwd() / "control"),
                "--cpus", "1", "--ram-mib", "512", "--mount", "ws0"]
    else:
        args = ["./host"]
    if server:
        Path("control/vsock").touch()
        if helper:
            args.append("--proxy-socket")
        args.append(server.getsockname())
    with subprocess.Popen(args, env=env, stdin=subprocess.DEVNULL) as proc:
        try:
            if server:
                with server.accept()[0] as conn:
                    conn.settimeout(5)
                    if conn.recv(1) != b"V":
                        raise RuntimeError("unexpected vsock payload")
                    conn.sendall(b"K")
            if proc.wait(timeout=30):
                raise RuntimeError(f"VM exited with {proc.returncode}")
        finally:
            if proc.poll() is None:
                proc.kill()
    if Path("ws0/file").read_bytes() != b"A" or Path("ws0/new").exists():
        raise RuntimeError("host input changed")
    result = Path("control/result")
    if result.read_bytes() != b"OK":
        raise RuntimeError("missing guest acknowledgement")
    result.unlink()
    print("OverlayFS and control OK, vsock", "1024 only" if server else "off", flush=True)


run()
with socket.socket(socket.AF_UNIX) as listener:
    listener.bind(str(Path.cwd() / "proxy.sock"))
    listener.listen(1)
    listener.settimeout(15)
    run(listener)
