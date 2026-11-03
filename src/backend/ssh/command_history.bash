# Load the usual login profiles before adding the hook. Bash runs a custom
# init file in non-login mode, which lets us install it after the user's prompt.
if [[ -r /etc/profile ]]; then
    . /etc/profile
fi
for __tinyshell_profile in ~/.bash_profile ~/.bash_login ~/.profile; do
    if [[ -r $__tinyshell_profile ]]; then
        . "$__tinyshell_profile"
        break
    fi
done
builtin unset __tinyshell_profile

if ! (PROMPT_COMMAND=) 2>/dev/null; then
    return
fi

__tinyshell_directory_prompt() {
    local status=$? LC_ALL=C path=${PWD-} encoded= byte escaped index
    if [[ $path == /* && ${#path} -le 4096 ]]; then
        # Encode bytes with Bash builtins so directory reports work even
        # when the external command history tools are unavailable.
        for ((index = 0; index < ${#path}; index++)); do
            byte=${path:index:1}
            case $byte in
                [a-zA-Z0-9/._~-]) encoded+=$byte ;;
                *)
                    builtin printf -v escaped '%%%02X' "'$byte"
                    encoded+=$escaped
                    ;;
            esac
        done
        builtin printf '\033]7;file://%s\007' "$encoded"
    fi
    return "$status"
}

__tinyshell_history_prompt() {
    local status=$? row line encoded
    row=$(HISTTIMEFORMAT= builtin history 1)
    row=${row#"${row%%[! ]*}"}
    # Seed at the first prompt after Bash loads its history. Compare the full
    # entry because ignored commands leave it alone and erasedups can reuse a number.
    if [[ ${__tinyshell_history_seeded-} && $row != "${__tinyshell_history_last-}" && ${row%% *} == +([0-9]) ]]; then
        line=${row#*  }
        if [[ ${#line} -le 4096 ]] && encoded=$(builtin printf '%s' "$line" | command base64 | command tr -d '\r\n'); then
            builtin printf '\033]633;TinyShellHistory;__TINYSHELL_NONCE__;%s\007' "$encoded"
        fi
    fi
    __tinyshell_history_seeded=1
    __tinyshell_history_last=$row
    return "$status"
}

__tinyshell_prompt_prefix=()
if command -v base64 >/dev/null && command -v tr >/dev/null; then
    __tinyshell_prompt_prefix=(__tinyshell_history_prompt)
fi
if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
    PROMPT_COMMAND=("${__tinyshell_prompt_prefix[@]}" "${PROMPT_COMMAND[@]}" __tinyshell_directory_prompt)
else
    PROMPT_COMMAND="${__tinyshell_prompt_prefix[0]-}"$'\n'"${PROMPT_COMMAND-}"$'\n__tinyshell_directory_prompt'
fi
builtin unset __tinyshell_prompt_prefix
