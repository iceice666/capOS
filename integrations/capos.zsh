# Source after direnv's zsh hook so chpwd and precmd see the new activation.
autoload -Uz add-zsh-hook
_capos_enter_shell() {
    emulate -L zsh
    [[ -o interactive && $ZSH_SUBSHELL == 0 && -z $CAPOS_SANDBOX ]] || return 0
    [[ -n $CAPOS_SHELL_ACTIVATION && -n $CAPOS_SHELL_PROJECT ]] || return 0
    exec "$HOME/.local/bin/capos" shell zsh --project "$CAPOS_SHELL_PROJECT" \
        --activation "$CAPOS_SHELL_ACTIVATION"
    exit 1
}
add-zsh-hook chpwd _capos_enter_shell
add-zsh-hook precmd _capos_enter_shell
