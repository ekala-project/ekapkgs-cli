# Command: `ekapkgs system`

Replaces `nixos-rebuild` for local system configuration. Builds `system.build.toplevel` from the flake, manages `/nix/var/nix/profiles/system`, and activates the new generation (`crates/ekapkgs/src/commands/system/activation.rs`). ekaos toplevels, which declare `ekaos-switch-version`, are switched in-process by the [ekaos-switch](ekaos-switch.md) engine; other toplevels (stock NixOS) run their own `bin/switch-to-configuration` as a child process. Subcommands: `switch`, `boot`, `test`, `build`, `diff`, `list-generations`, `rollback`, `prune-boot-entries`, `update`, `packages`.

- `switch`, `boot`, `test`, `rollback` and `update` must run as root (`sudo ekapkgs system ...`). `activation::prepare` checks this before anything is built and blocks SIGHUP, so a dropped SSH session doesn't stop a switch halfway. Only `rollback --dry-run` skips the root check; `switch --dry-run` still needs it, and `ekaos_switch::switch` refuses to run without root even for `DryActivate`
- If activation fails, `activation::apply` restores the previous profile and re-activates what was running before (`boot` reinstalls the previous boot entry instead). A switch refused with `Locked` (another switch in progress) only restores the profile
- `--install-bootloader` (on `switch`, `boot`) forces bootloader reinstallation: `EKAOS_INSTALL_BOOTLOADER=1` for the engine, `NIXOS_INSTALL_BOOTLOADER=1` for a legacy `switch-to-configuration`
- `--specialisation` / `-c` (on `switch`, `boot`, `test`) activates `<generation>/specialisation/<name>` instead of the generation itself; fails before activation if that path doesn't exist
- `--profile-name` / `-p` (on `switch`, `boot`, `test`, `build`, `list-generations`, `rollback`) uses an alternate profile under `/nix/var/nix/profiles/system-profiles/<name>`; creates the parent directory if needed
- `rollback` accepts an optional generation number to roll back to a specific generation (without it, rolls back one step)
- `prune-boot-entries` removes orphaned BLS entries, kernel/initrd files, and UKI files from the ESP after generations are garbage collected
- `--gc` flag on `prune-boot-entries` runs `nix-collect-garbage -d` first
