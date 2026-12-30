"""Stage a pinned, optional Linux Claude Code CLI for the private guest."""

import argparse
import base64
import hashlib
import platform
import shutil
import tarfile
import tempfile
import urllib.request
from pathlib import Path

VERSION = "2.1.355"
# dist.integrity of the official @anthropic-ai/claude-code-linux-* archives.
SHA512 = {
    "arm64": "gNPofWp8akdE9/EkbIW+KE+Ib1lLcmmFZ0DatuU1LU4JxlPlVY8omN4Oxq/JfhqzUgCao64spdrxzQCP3jqxag==",
    "x64": "CSrXimA9mQr3AwlocgHq2Z0lIgEx23ISql434RXyrbVCVShcg5UWKJc0whjK9r5rrqsnTHjNV8lUPGOm6u+tjQ==",
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, help="use the matching local npm .tgz offline")
    args = parser.parse_args()
    arch = {"aarch64": "arm64", "arm64": "arm64", "x86_64": "x64"}.get(platform.machine())
    if not arch:
        parser.error(f"unsupported guest architecture for {platform.machine()}")

    target = Path(__file__).resolve().parents[1] / "target"
    target.mkdir(exist_ok=True)
    package = f"claude-code-linux-{arch}"
    url = f"https://registry.npmjs.org/@anthropic-ai/{package}/-/{package}-{VERSION}.tgz"
    with tempfile.TemporaryDirectory(dir=target) as scratch:
        archive = args.archive or Path(scratch) / "claude.tgz"
        if not args.archive:
            with urllib.request.urlopen(url, timeout=60) as response, archive.open("xb") as out:
                shutil.copyfileobj(response, out)
        # Verify the bytes we unpack, even when the caller supplies the archive.
        with archive.open("rb") as source:
            if hashlib.file_digest(source, "sha512").digest() != base64.b64decode(SHA512[arch]):
                parser.error(f"SHA-512 mismatch for {package}@{VERSION}")
            source.seek(0)
            binary = Path(scratch) / "claude"
            with tarfile.open(fileobj=source, mode="r:gz") as tar:
                with tar.extractfile("package/claude") as data, binary.open("xb") as out:
                    shutil.copyfileobj(data, out)
        binary.chmod(0o500)
        destination = target / "claude-code"
        destination.mkdir(mode=0o700, exist_ok=True)
        binary.replace(destination / "claude")
    print(destination / "claude")


if __name__ == "__main__":
    main()
