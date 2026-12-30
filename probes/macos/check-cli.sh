#!/bin/bash
# Run from outside the checkout with a workspace path containing spaces.
set -euo pipefail
target=$(cd "$(dirname "$0")/../../target" && pwd)
tmp=$(mktemp -d /private/tmp/capos-cli.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
mkdir 'sample project'
echo 'workspace reached' > 'sample project/message'
report=$("$target/capos" run "$target/guests/probe.wasm" \
    --workspace 'ws=sample project:ro' --vm runner \
    --input 'exec runner with ws -- cat /work/ws/message')
echo "$report"
grep -Fxq '1 ok exit 0 workspace reached' <<< "$report"

direct=$("$target/capos" exec --workspace 'ws=sample project' -- sed 's/reached/checked/' ws/message)
test "$direct" = 'workspace checked'
