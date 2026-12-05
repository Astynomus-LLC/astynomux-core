# --init-command runs after the user's normal fish startup configuration.
set -g __astyn_helper $ASTYNOMUX_FOREGROUND_HELPER
set -g __astyn_key $ASTYNOMUX_FOREGROUND_TOKEN
set -e ASTYNOMUX_FISH_INIT ASTYNOMUX_FOREGROUND_HELPER ASTYNOMUX_FOREGROUND_TOKEN ASTYNOMUX_FOREGROUND_DIR
function __astyn_prompt --on-event fish_prompt
    jobs -q; or builtin printf '\033]777;astynomux;%s\007' "$__astyn_key"
end
if test @INTERCEPT@ = 0
    return
end

function __astyn_preexec --on-event fish_preexec
    set -l name (string replace -r '^[ \t]+' '' -- "$argv[1]" | string replace -r '[ \t]+$' '' | string collect)
    contains -- "$name" @ROUTES@; or return
    test (type -t -- "$name") = file; or return
    set -l exe (command -s -- "$name"); or return
    function $name --inherit-variable name --inherit-variable exe
        functions --erase -- "$name"
        set -lx ASTYNOMUX_FOREGROUND_ROUTES $name
        set -lx ASTYNOMUX_FOREGROUND_TOKEN $__astyn_key
        "$__astyn_helper" --foreground "$name" "$exe"
    end
end
