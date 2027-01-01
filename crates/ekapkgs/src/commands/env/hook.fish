# ekapkgs env hook for fish
# Add to ~/.config/fish/config.fish:  ekapkgs env hook fish | source

function _ekapkgs_env_deactivate
    if set -q _EKAPKGS_ENV_PATH_BACKUP
        set -gx PATH $_EKAPKGS_ENV_PATH_BACKUP
        set -e _EKAPKGS_ENV_PATH_BACKUP
    end
    set -e EKAPKGS_ENV
    set -e _EKAPKGS_ENV_FINGERPRINT
end

function _ekapkgs_env_spawn_child
    set -l found_dir $argv[1]
    set -l env_script $argv[2]

    if set -q _EKAPKGS_ENV_CHILD
        if test "$_EKAPKGS_ENV_CHILD" = "$found_dir"
            return 0
        end
    end

    set -gx _EKAPKGS_ENV_SPAWNING "$found_dir"

    fish --init-command "
        source '$env_script'

        set -l _ekapkgs_profile_bin (ekapkgs env _profile-bin '$found_dir' 2>/dev/null)
        if test -n \"\$_ekapkgs_profile_bin\"; and test -d \"\$_ekapkgs_profile_bin\"
            set -gx PATH \"\$_ekapkgs_profile_bin\" \$PATH
        end

        set -gx EKAPKGS_ENV '$found_dir'
        set -gx _EKAPKGS_ENV_CHILD '$found_dir'
        set -gx _EKAPKGS_ENV_FINGERPRINT (ekapkgs env _fingerprint '$found_dir' 2>/dev/null)

        function _ekapkgs_child_hook --on-variable PWD
            switch \$PWD
                case '$found_dir' '$found_dir/*'
                    set -l cur_fp (ekapkgs env _fingerprint '$found_dir' 2>/dev/null)
                    if test -n \"\$cur_fp\"; and test \"\$cur_fp\" != \"\$_EKAPKGS_ENV_FINGERPRINT\"
                        echo 'ekapkgs: environment changed, reloading...' >&2
                        set -l new_script (ekapkgs env _render-env '$found_dir' fish 2>/dev/null)
                        if test -n \"\$new_script\"; and test -f \"\$new_script\"
                            source \"\$new_script\"
                            set -gx _EKAPKGS_ENV_FINGERPRINT \"\$cur_fp\"
                        end
                    end
                case '*'
                    exit 0
            end
        end

        echo 'ekapkgs: dev shell active for $found_dir' >&2
    "

    set -e _EKAPKGS_ENV_SPAWNING
    switch (pwd)
        case "$found_dir" "$found_dir/*"
            set -g _EKAPKGS_ENV_COOLDOWN "$found_dir"
    end
end

function _ekapkgs_env_activate
    set -l found_dir $argv[1]

    if not ekapkgs env _is-trusted "$found_dir" 2>/dev/null
        if test "$_EKAPKGS_ENV_WARNED" != "$found_dir"
            echo "ekapkgs: $found_dir is blocked. Run \`ekapkgs env allow\` to approve." >&2
            set -g _EKAPKGS_ENV_WARNED "$found_dir"
        end
        return 1
    end
    set -e _EKAPKGS_ENV_WARNED

    set -l env_script (ekapkgs env _has-devshell "$found_dir" fish 2>/dev/null)

    if test -n "$env_script"
        _ekapkgs_env_spawn_child "$found_dir" "$env_script"
        return
    end

    if grep -q '^\[\[flakes\]\]' "$found_dir/.ekapkgs-env.toml" 2>/dev/null
        echo "ekapkgs: rendering dev shell (first time, may take a moment)..." >&2
        set env_script (ekapkgs env _render-env "$found_dir" fish 2>/dev/null)
        if test -n "$env_script"; and test -f "$env_script"
            _ekapkgs_env_spawn_child "$found_dir" "$env_script"
            return
        end
    end

    set -l profile_bin (ekapkgs env _profile-bin "$found_dir" 2>/dev/null)
    if test -n "$profile_bin"; and test -d "$profile_bin"
        set -gx _EKAPKGS_ENV_PATH_BACKUP $PATH
        set -gx PATH "$profile_bin" $PATH
        set -gx EKAPKGS_ENV "$found_dir"
        set -gx _EKAPKGS_ENV_FINGERPRINT (ekapkgs env _fingerprint "$found_dir" 2>/dev/null)
    end
end

function _ekapkgs_env_hook --on-variable PWD
    if set -q _EKAPKGS_ENV_CHILD
        return 0
    end
    if set -q _EKAPKGS_ENV_SPAWNING
        return 0
    end

    if set -q _EKAPKGS_ENV_COOLDOWN
        switch (pwd)
            case "$_EKAPKGS_ENV_COOLDOWN" "$_EKAPKGS_ENV_COOLDOWN/*"
                return 0
            case '*'
                set -e _EKAPKGS_ENV_COOLDOWN
        end
    end

    set -l manifest_name ".ekapkgs-env.toml"
    set -l prev_env "$EKAPKGS_ENV"

    set -l check_dir $PWD
    set -l found_dir ""
    while true
        if test -f "$check_dir/$manifest_name"
            set found_dir "$check_dir"
            break
        end
        # String ops rather than forking dirname on every directory change.
        set -l parent (string replace -r '/[^/]*$' '' -- "$check_dir")
        test -z "$parent"; and set parent /
        if test "$parent" = "$check_dir"
            break
        end
        set check_dir "$parent"
    end

    if test -n "$found_dir"
        if test "$found_dir" != "$prev_env"
            _ekapkgs_env_deactivate
            _ekapkgs_env_activate "$found_dir"
        else if test -n "$prev_env"
            set -l cur_fp (ekapkgs env _fingerprint "$found_dir" 2>/dev/null)
            if test -n "$cur_fp"; and test "$cur_fp" != "$_EKAPKGS_ENV_FINGERPRINT"
                _ekapkgs_env_deactivate
                set -l profile_bin (ekapkgs env _reload "$found_dir" 2>/dev/null)
                if test -n "$profile_bin"; and test -d "$profile_bin"
                    set -gx _EKAPKGS_ENV_PATH_BACKUP $PATH
                    set -gx PATH "$profile_bin" $PATH
                    set -gx EKAPKGS_ENV "$found_dir"
                    set -gx _EKAPKGS_ENV_FINGERPRINT "$cur_fp"
                end
            end
        end
    else
        if test -n "$prev_env"
            _ekapkgs_env_deactivate
        end
    end
end

# Run on shell start.
_ekapkgs_env_hook
