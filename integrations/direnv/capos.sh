# Install under the user's direnv/lib. Only use in trusted .envrc files.
use_capos() {
    local cli="$HOME/.local/bin/capos" config="$HOME/.config/capos" bin
    if declare -F require_allowed >/dev/null; then
        require_allowed capos.toml || return 1
    else
        # On older direnv, a trusted .envrc can pin the exact request.
        # Never interpret project data as shell or silently skip approval.
        watch_file capos.toml
        if [[ $# != 1 || ! -f capos.toml || -L capos.toml ]] ||
            ! printf '%s\n' "$1" | cmp -s - capos.toml; then
            log_error "use capos requires direnv with require_allowed or an exact capos.toml literal in .envrc"
            return 1
        fi
    fi
    watch_file "$config/catalog.toml"
    # Keep activate's diagnostic (e.g. stale approval) visible on stderr.
    if ! bin=$("$cli" --config-dir "$config" activate --project "$PWD") ||
        [[ "$bin" != /* || ! -d "$bin" ]]; then
        log_error "WARNING: capOS activation failed. Commands may run directly on the host outside the sandbox."
        return 1
    fi
    # Only a host-created activation can opt in. The shell command checks
    # the token, project, current directory and grant again before launch.
    if [[ -f "$bin/.auto-shell" ]]; then
        export CAPOS_SHELL_PROJECT="$PWD" CAPOS_SHELL_ACTIVATION="${bin##*/}"
    fi
    PATH_add "$bin"
}
