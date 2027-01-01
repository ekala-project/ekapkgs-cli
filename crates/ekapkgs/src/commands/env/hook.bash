# ekapkgs env hook for bash
# Add to ~/.bashrc:  eval "$(ekapkgs env hook bash)"

_ekapkgs_env_deactivate() {
    if [[ -n "${_EKAPKGS_ENV_PATH_BACKUP:-}" ]]; then
        export PATH="$_EKAPKGS_ENV_PATH_BACKUP"
        unset _EKAPKGS_ENV_PATH_BACKUP
    fi
    unset EKAPKGS_ENV
    unset _EKAPKGS_ENV_FINGERPRINT
}

_ekapkgs_env_spawn_child() {
    local found_dir="$1"
    local env_script="$2"

    # Prevent recursive spawning for the same directory.
    [[ "${_EKAPKGS_ENV_CHILD:-}" == "$found_dir" ]] && return 0

    export _EKAPKGS_ENV_SPAWNING="$found_dir"

    bash --rcfile <(cat <<EKAPKGS_RCEOF
# Source user's bashrc for aliases/completions/prompt.
[[ -f ~/.bashrc ]] && source ~/.bashrc

# Source the pre-rendered dev shell environment.
source "$env_script"

# Add profile bin to PATH (for packages alongside flakes).
_ekapkgs_profile_bin="\$(ekapkgs env _profile-bin "$found_dir" 2>/dev/null)"
if [[ -n "\$_ekapkgs_profile_bin" && -d "\$_ekapkgs_profile_bin" ]]; then
    export PATH="\$_ekapkgs_profile_bin:\$PATH"
fi
unset _ekapkgs_profile_bin

export EKAPKGS_ENV="$found_dir"
export _EKAPKGS_ENV_CHILD="$found_dir"
export _EKAPKGS_ENV_FINGERPRINT="\$(ekapkgs env _fingerprint "$found_dir" 2>/dev/null)"

_ekapkgs_child_hook() {
    case "\$PWD" in
        "$found_dir"|"$found_dir"/*)
            # Still inside the env directory — check for fingerprint changes.
            local cur_fp
            cur_fp="\$(ekapkgs env _fingerprint "$found_dir" 2>/dev/null)"
            if [[ -n "\$cur_fp" && "\$cur_fp" != "\${_EKAPKGS_ENV_FINGERPRINT:-}" ]]; then
                echo "ekapkgs: environment changed, reloading..." >&2
                local new_script
                new_script="\$(ekapkgs env _render-env "$found_dir" bash 2>/dev/null)"
                if [[ -n "\$new_script" && -f "\$new_script" ]]; then
                    source "\$new_script"
                    export _EKAPKGS_ENV_FINGERPRINT="\$cur_fp"
                fi
            fi
            ;;
        *)
            # Left the directory tree — exit the child shell.
            exit 0
            ;;
    esac
}

if [[ ";\${PROMPT_COMMAND:-};" != *";_ekapkgs_child_hook;"* ]]; then
    PROMPT_COMMAND="_ekapkgs_child_hook\${PROMPT_COMMAND:+;\$PROMPT_COMMAND}"
fi

echo "ekapkgs: dev shell active for $found_dir" >&2
EKAPKGS_RCEOF
)
    local rc=$?

    unset _EKAPKGS_ENV_SPAWNING
    # If child exited while still in the dir (user typed exit), set cooldown.
    case "$PWD" in
        "$found_dir"|"$found_dir"/*) _EKAPKGS_ENV_COOLDOWN="$found_dir" ;;
    esac
}

_ekapkgs_env_activate() {
    local found_dir="$1"

    if ! ekapkgs env _is-trusted "$found_dir" 2>/dev/null; then
        if [[ "${_EKAPKGS_ENV_WARNED:-}" != "$found_dir" ]]; then
            echo "ekapkgs: $found_dir is blocked. Run \`ekapkgs env allow\` to approve." >&2
            _EKAPKGS_ENV_WARNED="$found_dir"
        fi
        return 1
    fi
    unset _EKAPKGS_ENV_WARNED

    # Check for a pre-rendered dev shell (flake-containing manifest).
    local env_script
    env_script="$(ekapkgs env _has-devshell "$found_dir" bash 2>/dev/null)"

    if [[ -n "$env_script" ]]; then
        _ekapkgs_env_spawn_child "$found_dir" "$env_script"
        return
    fi

    # Lazy render: manifest has flakes but no cached script yet.
    if grep -q '^\[\[flakes\]\]' "$found_dir/.ekapkgs-env.toml" 2>/dev/null; then
        echo "ekapkgs: rendering dev shell (first time, may take a moment)..." >&2
        env_script="$(ekapkgs env _render-env "$found_dir" bash 2>/dev/null)"
        if [[ -n "$env_script" && -f "$env_script" ]]; then
            _ekapkgs_env_spawn_child "$found_dir" "$env_script"
            return
        fi
    fi

    # Packages-only mode: PATH modification.
    local profile_bin
    profile_bin="$(ekapkgs env _profile-bin "$found_dir" 2>/dev/null)"
    if [[ -n "$profile_bin" && -d "$profile_bin" ]]; then
        export _EKAPKGS_ENV_PATH_BACKUP="$PATH"
        export PATH="$profile_bin:$PATH"
        export EKAPKGS_ENV="$found_dir"
        export _EKAPKGS_ENV_FINGERPRINT="$(ekapkgs env _fingerprint "$found_dir" 2>/dev/null)"
    fi
}

_ekapkgs_env_hook() {
    # Guards: don't run inside a child shell or during spawning.
    [[ -n "${_EKAPKGS_ENV_CHILD:-}" ]] && return 0
    [[ -n "${_EKAPKGS_ENV_SPAWNING:-}" ]] && return 0

    # Cooldown: user typed 'exit' while in the dir, don't re-spawn.
    if [[ -n "${_EKAPKGS_ENV_COOLDOWN:-}" ]]; then
        case "$PWD" in
            "${_EKAPKGS_ENV_COOLDOWN}"|"${_EKAPKGS_ENV_COOLDOWN}"/*) return 0 ;;
            *) unset _EKAPKGS_ENV_COOLDOWN ;;
        esac
    fi

    local manifest_name=".ekapkgs-env.toml"
    local prev_env="${EKAPKGS_ENV:-}"

    # Walk up to find manifest. This runs on every prompt, so it uses
    # $PWD and parameter expansion rather than forking dirname or pwd.
    local check_dir="$PWD"
    local found_dir=""
    while true; do
        if [[ -f "$check_dir/$manifest_name" ]]; then
            found_dir="$check_dir"
            break
        fi
        local parent="${check_dir%/*}"
        parent="${parent:-/}"
        if [[ "$parent" == "$check_dir" ]]; then
            break
        fi
        check_dir="$parent"
    done

    if [[ -n "$found_dir" ]]; then
        if [[ "$found_dir" != "$prev_env" ]]; then
            _ekapkgs_env_deactivate
            _ekapkgs_env_activate "$found_dir"
        elif [[ -n "$prev_env" ]]; then
            local cur_fp
            cur_fp="$(ekapkgs env _fingerprint "$found_dir" 2>/dev/null)"
            if [[ -n "$cur_fp" && "$cur_fp" != "${_EKAPKGS_ENV_FINGERPRINT:-}" ]]; then
                _ekapkgs_env_deactivate
                local profile_bin
                profile_bin="$(ekapkgs env _reload "$found_dir" 2>/dev/null)"
                if [[ -n "$profile_bin" && -d "$profile_bin" ]]; then
                    export _EKAPKGS_ENV_PATH_BACKUP="$PATH"
                    export PATH="$profile_bin:$PATH"
                    export EKAPKGS_ENV="$found_dir"
                    export _EKAPKGS_ENV_FINGERPRINT="$cur_fp"
                fi
            fi
        fi
    else
        if [[ -n "$prev_env" ]]; then
            _ekapkgs_env_deactivate
        fi
    fi
}

if [[ ";${PROMPT_COMMAND:-};" != *";_ekapkgs_env_hook;"* ]]; then
    PROMPT_COMMAND="_ekapkgs_env_hook${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
fi
