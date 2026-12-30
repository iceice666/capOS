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

# Force both clock-skew directions without changing the host clock. The
# helper wrapper adjusts only the VM's disposable copies. A project mtime
# even further in the future must never become the guest clock source.
ln -s "$target/macos-helper" "$tmp/clock-helper.real"
cat > "$tmp/clock-helper" <<'HELPER'
#!/bin/bash
set -eu
args=("$@")
while [ "$1" != --control ]; do shift; done
/usr/bin/touch -r "$0.marker" "$2/run.sh"
/usr/bin/touch -r "$0.source" "$2/../ws0/message"
exec "$0.real" "${args[@]}"
HELPER
chmod 700 "$tmp/clock-helper"
touch -t "$(/bin/date -v+1d +%Y%m%d%H%M.%S)" "$tmp/clock-helper.source"
for offset in +5M -5M; do
    touch -t "$(/bin/date -v"$offset" +%Y%m%d%H%M.%S)" "$tmp/clock-helper.marker"
    earliest=$(date +%s)
    "$target/with-vm" env CAPOS_VM_HELPER="$tmp/clock-helper" "$target/debug/capos" exec \
        --workspace 'ws=sample project' -- sh -ec '
            touch /tmp/output
            test ! /ctl/run.sh -nt /tmp/output
            test ws/message -nt /tmp/output
            test "$(date +%s)" -ge "$1"
        ' sh "$earliest"
done
