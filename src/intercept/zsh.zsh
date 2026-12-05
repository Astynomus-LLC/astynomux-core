# Restore ZDOTDIR before any user startup file. zprofile, zshrc, zlogin
# and zlogout will all be read by zsh itself with their ordinary semantics.
if (( ${+ASTYNOMUX_ZDOTDIR} )); then
    export ZDOTDIR=$ASTYNOMUX_ZDOTDIR
    unset ASTYNOMUX_ZDOTDIR
else
    unset ZDOTDIR
fi
__astyn_helper=$ASTYNOMUX_FOREGROUND_HELPER
__astyn_key=$ASTYNOMUX_FOREGROUND_TOKEN
unset ASTYNOMUX_FOREGROUND_HELPER ASTYNOMUX_FOREGROUND_TOKEN ASTYNOMUX_FOREGROUND_DIR
[[ ! -r ${ZDOTDIR-$HOME}/.zshenv ]] || builtin source "${ZDOTDIR-$HOME}/.zshenv"

__astyn_prompt() {
    if ! builtin jobs %+ >/dev/null 2>&1; then
        builtin printf '\033]777;astynomux;%s\007' "$__astyn_key"
    fi
}

__astyn_preexec() {
    emulate -L zsh
    setopt extendedglob
    local name=${1##[[:blank:]]#}
    name=${name%%[[:blank:]]#}
    case $name in @ROUTES@) ;; *) return ;; esac
    case $(builtin whence -w -- "$name") in
        "$name: command"|"$name: hashed") ;;
        *) return ;;
    esac
    __astyn_executable=$(builtin whence -p -- "$name") || return
    functions[$name]="builtin unfunction -- $name; ASTYNOMUX_FOREGROUND_ROUTES=$name ASTYNOMUX_FOREGROUND_TOKEN=\$__astyn_key \"\$__astyn_helper\" --foreground $name \"\$__astyn_executable\""
}
autoload -Uz add-zsh-hook
add-zsh-hook precmd __astyn_prompt
(( ! @INTERCEPT@ )) || add-zsh-hook preexec __astyn_preexec
