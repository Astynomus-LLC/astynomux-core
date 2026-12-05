# Non-login bash calls this via --rcfile, after its system bashrc.
# Login bash reads its normal profiles and calls it at its first prompt.
if [[ ${ASTYNOMUX_BASH_RC-} == 1 ]]; then
    unset ASTYNOMUX_BASH_RC
    [[ ! -r ~/.bashrc ]] || builtin source ~/.bashrc
fi
__astyn_prompt_array() {
    [[ $(builtin declare -p PROMPT_COMMAND 2>/dev/null) == 'declare -'*a*' PROMPT_COMMAND='* ]]
}
if [[ ${ASTYNOMUX_BASH_INIT-} ]]; then
    # Login profiles can convert the exported bootstrap into a prompt array
    # (e.g. systemd's OSC integration). Preserve its other commands and order.
    if __astyn_prompt_array; then
        for __astyn_slot in "${!PROMPT_COMMAND[@]}"; do
            PROMPT_COMMAND[__astyn_slot]=${PROMPT_COMMAND[__astyn_slot]//'builtin source "$ASTYNOMUX_BASH_INIT";'/}
        done
        unset __astyn_slot
    else
        PROMPT_COMMAND=${PROMPT_COMMAND//'builtin source "$ASTYNOMUX_BASH_INIT";'/}
    fi
    [[ ! ${ASTYNOMUX_BASH_UNEXPORT-} ]] || builtin export -n PROMPT_COMMAND
    unset ASTYNOMUX_BASH_INIT ASTYNOMUX_BASH_UNEXPORT
fi

__astyn_helper=$ASTYNOMUX_FOREGROUND_HELPER
__astyn_key=$ASTYNOMUX_FOREGROUND_TOKEN
unset ASTYNOMUX_FOREGROUND_HELPER ASTYNOMUX_FOREGROUND_TOKEN ASTYNOMUX_FOREGROUND_DIR

__astyn_on_prompt() {
    # A stopped job also holds live work. Report no idle evidence until
    # every job has gone and the shell returns to the primary prompt.
    if ! builtin jobs %+ >/dev/null 2>&1; then
        builtin printf '\033]777;astynomux;%s\007' "$__astyn_key"
    fi
    if builtin declare -F __astyn_arm >/dev/null; then
        __astyn_arm
    fi
}
if __astyn_prompt_array; then
    PROMPT_COMMAND+=(__astyn_on_prompt)
else
    PROMPT_COMMAND=${PROMPT_COMMAND:+"$PROMPT_COMMAND"$'\n'}'[[ ! ${__astyn_key-} ]] || __astyn_on_prompt'
fi
unset -f __astyn_prompt_array

# Do not steal a user debugger. There is deliberately no alias, permanent
# function, or PATH entry named after a harness. Arm one DEBUG callback
# immediately before the first applicable simple command executes.
# Modern Readline supplies the literal edited line. The hook records, but
# never rewrites, it. No history settings/duplicate suppression are involved.
# On Apple's older bash 3.2 there is no READLINE_LINE: require a fresh whole
# history event, failing open to the ordinary shell if history ignored it.
if (( ! @INTERCEPT@ )) || [[ $(builtin trap -p DEBUG) ]] || ! shopt -q promptvars; then
    __astyn_on_prompt
    return 0
fi
__astyn_readline() {
    __astyn_typed=
    if (( __astyn_primary )) && [[ $READLINE_LINE =~ ^[[:blank:]]*([[:alnum:]_-]+)[[:blank:]]*$ ]]; then
        __astyn_typed=${BASH_REMATCH[1]}
    fi
    __astyn_primary=0
    # A later PROMPT_COMMAND entry must not consume this trap. On modern
    # Bash, arm it at line acceptance, not while the prompt is being drawn.
    case $__astyn_typed in
        @ROUTES@) builtin trap '__astyn_before "$BASH_COMMAND"; builtin trap - DEBUG' DEBUG ;;
    esac
}
if (( BASH_VERSINFO[0] >= 4 )); then
    # Preserve user keybindings. Wrap Return/Linefeed only in maps where
    # they already call accept-line, then dispatch to accept-line itself.
    for __astyn_map in emacs-standard vi-insertion vi-command; do
        __astyn_keys=$(builtin bind -m "$__astyn_map" -q accept-line 2>/dev/null)
        for __astyn_keyseq in '\C-m' '\C-j'; do
            [[ $__astyn_keys == *\""$__astyn_keyseq"\"* ]] || continue
            builtin bind -m "$__astyn_map" -x '"\e[9901~":__astyn_readline'
            builtin bind -m "$__astyn_map" '"\e[9902~":accept-line'
            builtin bind -m "$__astyn_map" "\"$__astyn_keyseq\":\"\\e[9901~\\e[9902~\""
            __astyn_use_readline=1
        done
    done
    unset __astyn_map __astyn_keys __astyn_keyseq
fi
declare -a __astyn_empty=()
__astyn_continuation='${__astyn_empty[__astyn_primary=0]+}'
__astyn_arm() {
    __astyn_primary=1
    # Disarm on a continuation prompt, including one reached via an
    # unwrapped key (e.g. operate-and-get-next). This prints nothing.
    [[ $PS2 == *"$__astyn_continuation"* ]] || PS2+=$__astyn_continuation
    if [[ ${__astyn_use_readline-} ]]; then
        __astyn_typed=
    else
        local HISTTIMEFORMAT=
        __astyn_previous=$(builtin history 1)
        builtin trap '__astyn_before "$BASH_COMMAND"; builtin trap - DEBUG' DEBUG
    fi
}
__astyn_before() {
    case $1 in @ROUTES@) ;; *) return ;; esac
    [[ $BASH_SUBSHELL == 0 ]] || return
    if [[ ${__astyn_use_readline-} ]]; then
        [[ ${__astyn_typed-} == "$1" ]] || return
    else
        (( __astyn_primary )) || return
        local HISTTIMEFORMAT= record re
        record=$(builtin history 1)
        re="^[[:blank:]]*[0-9]+[[:blank:]]+$1[[:blank:]]*$"
        [[ $record != "$__astyn_previous" && $record =~ $re ]] || return
    fi
    [[ $(builtin type -t -- "$1") == file ]] || return
    __astyn_executable=$(builtin type -p -- "$1") || return
    # Only an allowlisted identifier reaches eval. The executable and all env
    # values remain data. Lookup happens *after* DEBUG; erase the temporary
    # definition before running the helper so it can never intercept scripts.
    builtin eval "$1"'() { builtin unset -f -- "${FUNCNAME[0]}"; ASTYNOMUX_FOREGROUND_ROUTES=${FUNCNAME[0]} ASTYNOMUX_FOREGROUND_TOKEN=$__astyn_key "$__astyn_helper" --foreground "${FUNCNAME[0]}" "$__astyn_executable"; }'
}
__astyn_on_prompt
