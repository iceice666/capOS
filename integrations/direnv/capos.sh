# Install under the user's direnv/lib. Only use in trusted .envrc files.
use_capos() {
    local cli="$HOME/.local/bin/capos" config="$HOME/.config/capos" bin
    if ! declare -F require_allowed >/dev/null; then
        log_error "use capos requires direnv with require_allowed"
        return 1
    fi
    require_allowed capos.toml || return 1
    watch_file "$config/catalog.toml"
    bin=$("$cli" --config-dir "$config" activate --project "$PWD") || return 1
    [[ "$bin" = /* && -d "$bin" ]] || return 1
    PATH_add "$bin"
}
