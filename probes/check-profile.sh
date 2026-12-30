#!/bin/bash
# Run via target/with-vm from the repo root. Use an isolated direnv database
# and a known .envrc, never an existing project's shell hooks.
set -euo pipefail
base=$(mktemp -d)
trap 'rm -rf "$base"' EXIT
export HOME="$base"
export XDG_CONFIG_HOME="$base/.config" XDG_DATA_HOME="$base/.local/share"
export XDG_CACHE_HOME="$base/.cache" DIRENV_CONFIG="$base/.config/direnv"
unset DIRENV_DIR DIRENV_FILE DIRENV_DIFF DIRENV_WATCHES DIRENV_REQUIRED
mkdir -p "$base/.config/capos" "$base/.config/direnv/lib" "$base/.local/bin" "$base/project/src"
chmod 700 "$base/.config/capos"
cli="$base/.local/bin/capos"
ln -s "$PWD/target/debug/capos" "$cli"
cp integrations/direnv/capos.sh "$base/.config/direnv/lib"
cat > "$base/.config/capos/catalog.toml" <<CAT
helper = "$CAPOS_VM_HELPER"
libkrun = "$CAPOS_LIBKRUN"
[apps.show]
command = "my-vm-cat"
rootfs = "$CAPOS_ROOTFS"
entry = "/bin/cat"
workspace = "src"
access = "ro"
arguments = "paths"
[apps.edit]
command = "my-vm-sed"
rootfs = "$CAPOS_ROOTFS"
entry = "/bin/sed"
workspace = "src"
access = "review"
arguments = "any"
CAT
# A profile must not inherit ambient VM configuration.
export CAPOS_VM_HELPER=/missing CAPOS_ROOTFS=/missing CAPOS_LIBKRUN=/missing
cd -P "$base/project"
echo bar > 'src/my file'
cat > capos.toml <<'TOML'
[apps.show]
cwd = "src"
[apps.show.workspace]
src = "ro"
[apps.edit]
cwd = "src"
[apps.edit.workspace]
src = "review"
TOML
"$cli" approve --fingerprint "$("$cli" plan | awk '/^fingerprint/{print $2}')"
test "$("$cli" exec --app show -- 'my file')" = bar
# Literal shell syntax is part of the filename. Both calls run in order.
echo literal > 'src/$(false)'
test "$("$cli" batch --app show --step '["my file"]' --step '["$(false)"]')" = $'bar\nliteral'
# The first edit stays private on failure. The third step must never run.
status=0
"$cli" batch --app edit --defer --step '["-i","s/bar/baz/","my file"]' \
    --step '["p","missing"]' --step '["p","my file"]' >"$base/output" 2>"$base/failed" || status=$?
test "$status" -eq 2
test ! -s "$base/output"
grep -q 'missing' "$base/failed"
if grep -q 'saved change set' "$base/failed"; then exit 1; fi
test "$(cat 'src/my file')" = bar
# The second edit must see the first, with just one combined review.
"$cli" batch --app edit --defer --step '["-i","s/bar/baz/","my file"]' \
    --step '["-i","s/baz/final/","my file"]' 2>"$base/batch"
batch_id=$(awk '/^capos: saved change set /{print $NF}' "$base/batch")
"$cli" diff "$batch_id" | grep -F '+final'
"$cli" discard "$batch_id"
test "$(cat 'src/my file')" = bar
bin=$("$cli" activate)
test "$("$bin/my-vm-cat" 'my file')" = bar
echo "use capos" > .envrc
direnv allow
eval "$(direnv export bash)"
test -n "${DIRENV_REQUIRED:-}"
direnv allow
test "$(direnv exec . my-vm-cat 'my file')" = bar
if "$cli" exec --app show --defer -- 'my file'; then exit 1; fi
"$cli" exec --app edit --defer -- -i 's/bar/baz/' 'my file' 2>"$base/receipt"
id=$(awk '/^capos: saved change set /{print $NF}' "$base/receipt")
test "$(cat 'src/my file')" = bar
"$cli" diff "$id" | grep -F '+baz'
"$cli" revoke
if "$cli" diff "$id"; then exit 1; fi
"$cli" approve --fingerprint "$("$cli" plan | awk '/^fingerprint/{print $2}')"
if "$cli" diff "$id"; then exit 1; fi
"$cli" discard "$id"
"$cli" revoke
if "$bin/my-vm-cat" 'my file'; then exit 1; fi
echo "Profile activation and revocation passed"
