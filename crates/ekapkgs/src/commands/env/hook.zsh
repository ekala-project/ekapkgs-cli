# ekapkgs env hook for zsh
# Add to ~/.zshrc:  eval "$(ekapkgs env hook zsh)"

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

    [[ "${_EKAPKGS_ENV_CHILD:-}" == "$found_dir" ]] && return 0

    export _EKAPKGS_ENV_SPAWNING="$found_dir"

    local tmpdir
    tmpdir="$(mktemp -d)"
    local real_zdotdir="${ZDOTDIR:-$HOME}"

    cat > "$tmpdir/.zshrc" <<EKAPKGS_RCEOF
# Source user's zshrc.
[[ -f "$real_zdotdir/.zshrc" ]] && ZDOTDIR="$real_zdotdir" source "$real_zdotdir/.zshrc"

# Source the pre-rendered dev shell environment.
source "$env_script"

# Add profile bin to PATH.
_ekapkgs_profile_bin="\$(ekapkgs env _profile-bin "$found_dir" 2>/dev/null)"
if [[ -n "\$_ekapkgs_profile_bin" && -d "\$_ekapkgs_profile_bin" ]]; then
    export PATH="\$_ekapkgs_profile_bin:\$PATH"
fi
unset _ekapkgs_profile_bin

export EKAPKGS_ENV="$found_dir"
export _EKAPKGS_ENV_CHILD="$found_dir"
export _EKAPKGS_ENV_FINGERPRINT="\$(ekapkgs env _fingerprint "$found_dir" 2>/dev/null)"

_ekapkgs_child_chpwd() {
    case "\$PWD" in
        "$found_dir"|"$found_dir"/*)
            local cur_fp
            cur_fp="\$(ekapkgs env _fingerprint "$found_dir" 2>/dev/null)"
            if [[ -n "\$cur_fp" && "\$cur_fp" != "\${_EKAPKGS_ENV_FINGERPRINT:-}" ]]; then
                echo "ekapkgs: environment changed, reloading..." >&2
                local new_script
                new_script="\$(ekapkgs env _render-env "$found_dir" zsh 2>/dev/null)"
                if [[ -n "\$new_script" && -f "\$new_script" ]]; then
                    source "\$new_script"
                    export _EKAPKGS_ENV_FINGERPRINT="\$cur_fp"
                fi
            fi
            ;;
        *)
            exit 0
            ;;
    esac
}
autoload -Uz add-zsh-hook
add-zsh-hook chpwd _ekapkgs_child_chpwd

echo "ekapkgs: dev shell active for $found_dir" >&2
EKAPKGS_RCEOF

    ZDOTDIR="$tmpdir" zsh
    rm -rf "$tmpdir"

    unset _EKAPKGS_ENV_SPAWNING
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

    local env_script
    env_script="$(ekapkgs env _has-devshell "$found_dir" zsh 2>/dev/null)"

    if [[ -n "$env_script" ]]; then
        _ekapkgs_env_spawn_child "$found_dir" "$env_script"
        return
    fi

    if grep -q '^\[\[flakes\]\]' "$found_dir/.ekapkgs-env.toml" 2>/dev/null; then
        echo "ekapkgs: rendering dev shell (first time, may take a moment)..." >&2
        env_script="$(ekapkgs env _render-env "$found_dir" zsh 2>/dev/null)"
        if [[ -n "$env_script" && -f "$env_script" ]]; then
            _ekapkgs_env_spawn_child "$found_dir" "$env_script"
            return
        fi
    fi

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
    [[ -n "${_EKAPKGS_ENV_CHILD:-}" ]] && return 0
    [[ -n "${_EKAPKGS_ENV_SPAWNING:-}" ]] && return 0

    if [[ -n "${_EKAPKGS_ENV_COOLDOWN:-}" ]]; then
        case "$PWD" in
            "${_EKAPKGS_ENV_COOLDOWN}"|"${_EKAPKGS_ENV_COOLDOWN}"/*) return 0 ;;
            *) unset _EKAPKGS_ENV_COOLDOWN ;;
        esac
    fi

    local manifest_name=".ekapkgs-env.toml"
    local prev_env="${EKAPKGS_ENV:-}"
    local cur_dir="$PWD"

    local check_dir="$cur_dir"
    local found_dir=""
    while true; do
        if [[ -f "$check_dir/$manifest_name" ]]; then
            found_dir="$check_dir"
            break
        fi
        local parent="${check_dir:h}"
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

autoload -Uz add-zsh-hook
add-zsh-hook chpwd _ekapkgs_env_hook
_ekapkgs_env_hook
