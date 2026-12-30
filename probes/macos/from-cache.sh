#!/bin/bash
# Use verified bottles already fetched by Homebrew without installing them.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d /private/tmp/capos-bottles.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
cache=$(brew --cache)
cd "$tmp"
for package in libkrun@1--1.19.8 libkrunfw@5--5.6.5 molten-vk--1.4.2 libepoxy--1.5.10; do
    tar -xf "$cache/$package"
done
export KRUN="$tmp/libkrun@1/1.19.8"
export PROBE_LIBS="$KRUN/lib:$tmp/libkrunfw@5/5.6.5/lib:$tmp/molten-vk/1.4.2/lib:$tmp/libepoxy/1.5.10/lib"
"$src/run.sh"
