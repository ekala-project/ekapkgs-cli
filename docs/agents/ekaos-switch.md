# ekaos-switch

`crates/ekaos-switch` switches a running ekaos system to a new toplevel. It
is a library with two users:

- `ekapkgs system switch|boot|test|rollback|update` link it and call it
  in-process (`crates/ekapkgs/src/commands/system/activation.rs`).
- The ekaos system build uses it to make the toplevel's
  `bin/switch-to-configuration`, so a system can be switched without
  ekapkgs. That binary is built outside this repo.

For an ekaos toplevel, the CLI calls the engine linked into ekapkgs, not
the toplevel's `bin/switch-to-configuration`. So the ekapkgs build must
support the toplevel's contract version (see below). Changes to the
engine reach both users, so keep their behaviour the same.

It is a port of nixpkgs' switch-to-configuration-ng. Units are classified
with the same keys and jobs are queued in the same order, so a unit
behaves the same on an ekaos switch as on NixOS. When you change
behaviour, check what switch-to-configuration-ng does first. A difference
from it is a bug unless it is deliberate and commented.

## Who switches what

`activation::switcher_for` reads `$toplevel/ekaos-switch-version`:

- File missing (`Error::NotSwitchable`): a legacy toplevel, e.g. stock
  NixOS. ekapkgs runs its `bin/switch-to-configuration ACTION` as a child
  process.
- A version in `contract::SUPPORTED_VERSIONS` (currently `[1]`): the
  engine switches it.
- Any other version (`Error::UnsupportedContract`): refused before
  anything changes. Never guess at an unknown contract. If a contract
  changes, add a new version and keep the old one working.

## The contract (version 1)

The engine reads these from the toplevel:

| Path | Used for |
|---|---|
| `ekaos-switch-version` | The contract version |
| `init-interface-version` | Compared with `/run/current-system`. If it differs, nothing is activated and `Outcome::reboot_required` is set (exit code 100) |
| `bin/install-bootloader TOPLEVEL` | Run for `switch` and `boot`. `EKAOS_INSTALL_BOOTLOADER=1` forces a reinstall |
| `activate ACTION` | The activation script, with `EKAOS_ACTION` set. It may be missing |
| `etc/systemd/system/` | The new generation's units, compared with `/etc/systemd/system` |
| `etc/fstab` | Compared with `/etc/fstab` to stop, restart or reload mounts and turn off swap |
| `etc/systemd/system.conf`, `systemd/lib/systemd/systemd` | Decide whether pid 1 must re-execute |
| `systemd/bin/systemctl`, `sw/bin/swapoff` | Re-executing user managers, turning off swap |

## Modules

| File | Role |
|---|---|
| `lib.rs` | `switch()`: root check, contract check, the `/run/ekaos/switch.lock` flock (`Error::Locked`), bootloader, then `switch::activate`. `Outcome::exit_code` uses switch-to-configuration's exit codes (0, 2, 4, 100) |
| `contract.rs` | Reads and checks `ekaos-switch-version` |
| `switch.rs` | `activate()`: the switch, step by step. `Paths` puts everything under a root, so tests run against a fake tree |
| `plan.rs` | `Planner` decides what to stop, start, restart, reload and skip. `Journal` saves the pending lists |
| `unit.rs` | Unit file parsing (drop-ins in glob order, an empty assignment clears the key, `[Install]` ignored) and `compare()` |
| `fstab.rs` | fstab parsing and systemd mount unit names (`systemd-escape -p`) |
| `manager.rs` | The `Manager` trait and `DbusManager`: systemd and logind over the **system bus** via zbus |

## Order of a switch

`switch::activate` does these steps in this order:

1. Refuse if `init-interface-version` changed (needs a reboot).
2. Plan: classify active units, then diff fstab.
3. For `dry-activate`, print the plan and stop here.
4. Turn off swap devices that were removed.
5. Stop units and wait.
6. Run `activate`, then read the `activation-restart-list` and
   `activation-reload-list` it may write in `/run/ekaos/`.
7. Re-execute pid 1 if systemd or `system.conf` changed. Then
   `reset-failed` and `daemon-reload`.
8. `daemon-reexec` the user manager of every logind user.
9. Restart `sysinit-reactivation.target`.
10. A unit queued for reload that is no longer active is started instead,
    unless it only starts manually.
11. Reload, then restart, then start, waiting after each batch.
12. Wait for the bus to go quiet, then collect failed units (including
    services in `auto-restart` after a failed run) and new units.

## How units are classified

`Planner::classify_active` looks at units that are `active` or
`activating` and have a file in the running generation's
`/etc/systemd/system`. It skips units loaded from directories that take
precedence over it (`system.control`, `transient`, `generator.early`).
systemd reports many units at their resolved store path, e.g.
`multi-user.target`, so don't filter on `fragment_path` being under
`/etc`.

- **Removed** (new file missing or linked to `/dev/null`): stopped unless
  `X-StopOnRemoval=false`.
- **Active target**: started again, unless it is a sleep target or has
  `RefuseManualStart`/`X-OnlyManualStart`. It is also stopped first when
  `X-StopOnReconfiguration=true`. Targets are hidden from the output
  unless `show_all_units` is set.
- **Changed** (`unit::compare`; changes to some `[Unit]` keys are
  ignored, and a change to `X-Reload-Triggers` or to a mount's `Options`
  means reload): handled by `handle_modified`, which follows
  `handle_modified_unit`:
  - `sysinit`/`basic`/`multi-user`/`graphical.target`, slices and sockets
    are left alone.
  - Mounts are restarted. `-.mount` and `nix.mount` are reloaded, because
    they can't be unmounted.
  - `X-ReloadIfChanged=true`: reload.
  - `X-RestartIfChanged=false`, `RefuseManualStop` or `X-OnlyManualStart`:
    skip (reported as "NOT restarting").
  - `X-StopIfChanged=false`, or not a service: restart.
  - Otherwise stop, then start. If the service has active sockets, they
    are stopped with it and started instead of it, unless
    `X-NotSocketActivated=true`.

Requests from the activation script use restart instead of stop and
start, because units were already stopped by the time it runs.

## Invariants

- **An interrupted switch is finished by the next one.** Planned units go
  into `/run/ekaos/{start,restart,reload}-list` as soon as they are
  planned (`Journal::record`). Each list is cleared only after its batch
  ran, and `Planner::new` reads the lists back first. Keep this when you
  add or reorder steps.
- **Losing the terminal doesn't stop a switch.** Progress goes through the
  `say!` macro, which ignores write errors, so never use `eprintln!` in
  this crate. The CLI also blocks SIGHUP (`activation::prepare`) before
  starting any thread. A switch that stops halfway leaves units stopped.
- **Use the system bus.** systemd's private socket was tried and reverted:
  systemd uses `org.freedesktop.systemd1` as the sender there, and zbus
  only accepts unique names, so every reply was rejected. dbus stays up
  during a switch because ekaos reloads `dbus.service` rather than
  restarting it.
- **One switch at a time.** The flock is taken before the bootloader is
  touched. `activation::apply` treats `Error::Locked` as "nothing
  happened" and only restores the profile.

## Rollback (in the CLI, not the engine)

`activation::apply` sets the profile for `switch` and `boot`, then runs
the switcher. If that fails, it restores the previous profile and
re-activates what was running before (`/run/current-system`; for `boot`,
the previous profile's boot entry). The previous toplevel goes through
`switcher_for` too, so rolling back from ekaos to a legacy generation
works.

## Testing

- Unit tests: `cargo test -p ekaos-switch`. `switch.rs` drives
  `activate()` with a `FakeManager` that records the jobs it is given,
  against a temporary tree through `Paths`. Planner and parser tests are
  in their own modules.
- VM test: `nix build .#checks.x86_64-linux.ekaos-switch`
  (`nix/tests/ekaos-switch.nix`). It boots an ekaos VM on generation A
  and switches between A, B (changed, added and removed units and `/etc`
  files) and a copy of B with an unknown contract. Run it after changing
  job order, classification or D-Bus handling: the unit tests can't catch
  systemd behaviour.
