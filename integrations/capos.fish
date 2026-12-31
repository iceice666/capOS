# Source after direnv's fish hook. direnv removes its PWD handler during
# command execution. Refresh before a chained command can run, using the
# direnv executable found at setup, even when a project later changes PATH.
set -l __capos_direnv (command -s direnv)
function __capos_enter_shell --inherit-variable __capos_direnv --on-variable PWD --on-event fish_prompt
    status is-interactive; or return
    status is-command-substitution; and return
    set -q CAPOS_SANDBOX; and return
    "$__capos_direnv" export fish | source
    test -n "$CAPOS_SHELL_ACTIVATION"; and test -n "$CAPOS_SHELL_PROJECT"; or return
    exec "$HOME/.local/bin/capos" shell fish --project "$CAPOS_SHELL_PROJECT" \
        --activation "$CAPOS_SHELL_ACTIVATION"
    exit 1
end
