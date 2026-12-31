#!/bin/bash
# Exercise command selection and revocation with a disposable direnv database.
set -euo pipefail
cli="$PWD/target/debug/capos"
# A caller may already be inside an activated project.
IFS=: read -ra dirs <<< "$PATH"
for dir in "${dirs[@]}"; do
    if [[ ${dir##*/} =~ ^[a-f0-9]{64}-[a-f0-9]{32}$ ]]; then
        PATH=":${PATH}:"
        PATH="${PATH//:$dir:/:}"
        PATH="${PATH#:}"
        PATH="${PATH%:}"
    fi
done
codex=$(command -v codex)
claude=$(command -v claude || :)
base=$(mktemp -d)
trap 'rm -rf "$base"' EXIT
export HOME="$base" XDG_CONFIG_HOME="$base/.config" XDG_DATA_HOME="$base/.local/share"
export XDG_CACHE_HOME="$base/.cache" DIRENV_CONFIG="$base/.config/direnv"
unset DIRENV_DIR DIRENV_FILE DIRENV_DIFF DIRENV_WATCHES DIRENV_REQUIRED
unset OPENAI_API_KEY CODEX_API_KEY CODEX_ACCESS_TOKEN CODEX_HOME
unset CLAUDE_CONFIG_DIR ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN
mkdir -p "$HOME/.local/bin" "$DIRENV_CONFIG/lib" "$HOME/.codex" "$base/project/subdir"
mkdir -m 700 "$HOME/.config/capos"
ln -s "$cli" "$HOME/.local/bin/capos"
cp integrations/direnv/capos.sh "$DIRENV_CONFIG/lib/"
cp .envrc flake.nix flake.lock "$base/project/"
# Exercise both clients without requiring the optional developer tools bundle.
request='[codex]
profile = "review"
inherit_config = true

[claude]
profile = "read"'
printf '%s\n' "$request" > "$base/project/capos.toml"
echo 'model = "gpt-5.5"' > "$HOME/.codex/config.toml"
cat > "$HOME/.config/capos/catalog.toml" <<TOML
[codex.review]
command = "codex"
binary = "$codex"
subscription = true
inherit_config = true
review = true
tty = true
[claude.read]
command = "claude"
binary = "${claude:-/usr/bin/false}"
tty = true
TOML
cd -P "$base/project"
"$cli" approve --fingerprint "$("$cli" plan | awk '/^fingerprint/{print $2}')"
direnv allow
eval "$(direnv export bash)"
if [[ -n "${DIRENV_REQUIRED:-}" ]]; then
    direnv allow
    eval "$(direnv export bash)"
fi
# direnv can continue loading the rest of .envrc after a failed use flake.
test -e .direnv/flake-profile
bin=$("$cli" activate)
cd subdir
test "$(command -v codex)" = "$bin/codex"
test "$(command -v claude)" = "$bin/claude"
codex --check | grep -Fx capos-inference-ok
if [[ -n "$claude" ]]; then
    claude --check | grep -Fx capos-inference-ok
fi
cd ..
# Explicitly exercise the legacy fallback even on newer direnv.
(
    source "$DIRENV_CONFIG/lib/capos.sh"
    log_error() { echo "$*" >&2; }
    watch_file() { :; }
    PATH_add() { test "$1" = "$bin"; }
    use_capos "$request"
    if use_capos 'codex = ["changed"]'; then exit 1; fi
    if use_capos; then exit 1; fi
)
"$cli" revoke
if "$bin/codex" --check 2>"$base/log"; then exit 1; fi
grep -q 'not approved' "$base/log"
cd "$base"
eval "$(direnv export bash)"
test "$(command -v codex)" = "$codex"
test "$(command -v claude || :)" = "$claude"
echo "Native command selection and revocation passed"
