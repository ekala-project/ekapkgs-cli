//! `system prune-boot-entries`: remove boot entries, kernels, initrds and
//! UKIs of generations that no longer exist.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use super::generations::discover_generations;
use super::{SYSTEM_PROFILE, resolve_profile_path};

pub(super) fn cmd_prune_boot_entries(
    boot_mount: &str,
    gc: bool,
    dry_run: bool,
) -> color_eyre::Result<()> {
    if gc {
        tracing::info!("Running garbage collection...");
        let mut cmd = Command::new("sudo");
        cmd.arg("nix-collect-garbage").arg("-d");
        if dry_run {
            cmd.arg("--dry-run");
        }
        crate::process::run_checked(&mut cmd, "failed to run nix-collect-garbage", |code| {
            format!("Garbage collection failed (exit {code})")
        })?;
    }

    // Collect active generations from the system profile and every
    // named profile under system-profiles/.
    let active = collect_active_generations()?;
    if active.is_empty() {
        println!("No active system generations found.");
        return Ok(());
    }

    tracing::info!("Active generations: {:?}", active);

    let removed = prune_boot_dir(Path::new(boot_mount), &active, dry_run)?;

    if removed == 0 {
        println!("No orphaned boot entries found.");
    } else if dry_run {
        println!("Would remove {removed} file(s). Run without --dry-run to delete.");
    } else {
        println!("Removed {removed} orphaned file(s).");
    }

    Ok(())
}

/// Directories (relative to the boot mount) that the systemd-boot builder
/// copies kernels, initrds and devicetrees into. ekaos uses `EFI/ekaos`;
/// `EFI/nixos` is what NixOS's builder uses, left behind on systems that
/// were installed or previously booted by NixOS.
const BOOT_FILE_DIRS: &[&str] = &["EFI/ekaos", "EFI/nixos"];

/// Directory (relative to the boot mount) holding Type #2 UKI files.
const UKI_DIR: &str = "EFI/Linux";

/// A system generation: the named profile (`None` for the main
/// `system` profile) and the generation number.
type GenerationId = (Option<String>, u64);

/// Remove boot entries, kernel/initrd files and UKIs under `boot_path`
/// that belong to generations not in `active`. Returns the number of
/// files removed (or that would be removed in a dry run).
fn prune_boot_dir(
    boot_path: &Path,
    active: &HashSet<GenerationId>,
    dry_run: bool,
) -> color_eyre::Result<u64> {
    let entries_dir = boot_path.join("loader/entries");
    let mut removed = 0u64;

    // Prune BLS entry files (nixos[-profile]-generation-N*.conf).
    if entries_dir.is_dir() {
        let (entry_removed, referenced_files) = prune_entry_files(&entries_dir, active, dry_run)?;
        removed += entry_removed;

        // Prune kernel/initrd files that no surviving entry references.
        // With no references at all, something is off (or every entry is
        // gone) — keep the files rather than risk an unbootable ESP.
        if referenced_files.is_empty() {
            tracing::warn!("No boot entry references any kernel or initrd; not pruning EFI files");
        } else {
            for dir in BOOT_FILE_DIRS {
                let path = boot_path.join(dir);
                if path.is_dir() {
                    removed += prune_efi_files(&path, dir, &referenced_files, dry_run)?;
                }
            }
        }
    }

    // Prune orphaned UKI files (ekaos[-profile]-generation-N*.efi).
    let uki_dir = boot_path.join(UKI_DIR);
    if uki_dir.is_dir() {
        removed += prune_uki_files(&uki_dir, active, dry_run)?;
    }

    Ok(removed)
}

/// Collect the generations that have profile links, for the main system
/// profile and each named profile in `system-profiles/`.
fn collect_active_generations() -> color_eyre::Result<HashSet<GenerationId>> {
    let mut active: HashSet<GenerationId> = discover_generations(SYSTEM_PROFILE)?
        .into_iter()
        .map(|g| (None, g.number))
        .collect();

    let profiles_dir = Path::new("/nix/var/nix/profiles/system-profiles");
    if let Ok(dir) = std::fs::read_dir(profiles_dir) {
        for entry in dir.filter_map(std::result::Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with("-link") {
                continue;
            }
            let profile = resolve_profile_path(Some(&name));
            for g in discover_generations(&profile)? {
                active.insert((Some(name.clone()), g.number));
            }
        }
    }

    Ok(active)
}

/// Parse the profile and generation from a file name written by the
/// systemd-boot builder.
///
/// `prefix` is `nixos` for BLS entries and `ekaos` for UKIs; `ext` is
/// `.conf` or `.efi`. Matches names like:
///   nixos-generation-42.conf
///   nixos-generation-42-specialisation-foo.conf
///   nixos-myprofile-generation-42.conf
///   nixos-generation-42+3-0.conf         (boot counting: tries left, done)
///   nixos-generation-42+2.conf           (boot counting: tries left)
///   ekaos-generation-42-specialisation-foo.efi
fn parse_boot_file_name(filename: &str, prefix: &str, ext: &str) -> Option<GenerationId> {
    let stem = filename.strip_suffix(ext)?;
    let rest = stem.strip_prefix(prefix)?;
    let stem = strip_boot_counter(rest);

    // Use the last "-generation-<digits>" that is followed by the end of
    // the name or a specialisation, like the builder's greedy regex.
    let marker = "-generation-";
    let mut found = None;
    for (idx, _) in stem.match_indices(marker) {
        let after = &stem[idx + marker.len()..];
        let digits = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        if digits == 0 {
            continue;
        }
        let tail = &after[digits..];
        if !(tail.is_empty() || tail.starts_with("-specialisation-")) {
            continue;
        }
        let Ok(number) = after[..digits].parse() else {
            continue;
        };
        let profile = match &stem[..idx] {
            "" => None,
            p => Some(p.strip_prefix('-')?.to_owned()),
        };
        found = Some((profile, number));
    }
    found
}

/// Strip a systemd boot counting suffix (`+LEFT` or `+LEFT-DONE`).
fn strip_boot_counter(stem: &str) -> &str {
    let Some((base, counter)) = stem.rsplit_once('+') else {
        return stem;
    };
    let mut parts = counter.splitn(2, '-');
    let is_num = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let left_ok = parts.next().is_some_and(is_num);
    let done_ok = parts.next().is_none_or(is_num);
    if left_ok && done_ok { base } else { stem }
}

/// Remove orphaned .conf entry files. Returns (count_removed, set of
/// boot files still referenced by surviving entries, as lowercase paths
/// relative to the boot mount).
fn prune_entry_files(
    entries_dir: &Path,
    active: &HashSet<GenerationId>,
    dry_run: bool,
) -> color_eyre::Result<(u64, HashSet<String>)> {
    let mut removed = 0u64;
    let mut referenced_files = HashSet::new();

    for entry in std::fs::read_dir(entries_dir)?.filter_map(std::result::Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".conf") {
            continue;
        }

        let orphaned = parse_boot_file_name(&name, "nixos", ".conf")
            .is_some_and(|generation| !active.contains(&generation));

        if orphaned {
            if dry_run {
                println!("  Would remove entry: {name}");
            } else {
                std::fs::remove_file(entry.path())?;
                println!("  Removed entry: {name}");
            }
            removed += 1;
        } else if let Ok(contents) = std::fs::read_to_string(entry.path()) {
            // Every surviving entry (ours or not) keeps its files alive.
            collect_efi_refs(&contents, &mut referenced_files);
        }
    }

    Ok((removed, referenced_files))
}

/// Extract the files referenced by a boot entry's linux/initrd/devicetree
/// lines, as lowercase paths relative to the boot mount (the ESP is FAT,
/// so names are case-insensitive).
fn collect_efi_refs(contents: &str, refs: &mut HashSet<String>) {
    for line in contents.lines() {
        let mut words = line.split_whitespace();
        let (Some(key), Some(path)) = (words.next(), words.next()) else {
            continue;
        };
        if matches!(key, "linux" | "initrd" | "devicetree" | "efi") {
            // Path is like /EFI/ekaos/hash-name.efi.
            refs.insert(path.trim_start_matches('/').to_lowercase());
        }
    }
}

/// Remove files in `dir` (`rel_dir` relative to the boot mount) that
/// aren't referenced by any surviving boot entry.
fn prune_efi_files(
    dir: &Path,
    rel_dir: &str,
    referenced: &HashSet<String>,
    dry_run: bool,
) -> color_eyre::Result<u64> {
    let mut removed = 0u64;

    for entry in std::fs::read_dir(dir)?.filter_map(std::result::Result::ok) {
        if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(true) {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{rel_dir}/{name}").to_lowercase();
        if !referenced.contains(&rel) {
            if dry_run {
                println!("  Would remove EFI file: {rel_dir}/{name}");
            } else {
                std::fs::remove_file(entry.path())?;
                println!("  Removed EFI file: {rel_dir}/{name}");
            }
            removed += 1;
        }
    }

    Ok(removed)
}

/// Remove UKI files for generations that no longer exist.
fn prune_uki_files(
    uki_dir: &Path,
    active: &HashSet<GenerationId>,
    dry_run: bool,
) -> color_eyre::Result<u64> {
    let mut removed = 0u64;

    for entry in std::fs::read_dir(uki_dir)?.filter_map(std::result::Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(generation) = parse_boot_file_name(&name, "ekaos", ".efi") else {
            continue;
        };

        if !active.contains(&generation) {
            if dry_run {
                println!("  Would remove UKI: {name}");
            } else {
                std::fs::remove_file(entry.path())?;
                println!("  Removed UKI: {name}");
            }
            removed += 1;
        }
    }

    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(gens: &[(Option<&str>, u64)]) -> HashSet<GenerationId> {
        gens.iter()
            .map(|(p, n)| (p.map(str::to_owned), *n))
            .collect()
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn entry(kernel: &str, initrd: &str) -> String {
        format!(
            "title ekaos\nsort-key nixos\nversion Generation 1\nlinux /{kernel}\ninitrd \
             /{initrd}\noptions init=/nix/store/x/init\n"
        )
    }

    #[test]
    fn boot_file_names_are_parsed_like_the_builder_writes_them() {
        let parse = |n| parse_boot_file_name(n, "nixos", ".conf");
        assert_eq!(parse("nixos-generation-42.conf"), Some((None, 42)));
        assert_eq!(
            parse("nixos-generation-42-specialisation-foo.conf"),
            Some((None, 42))
        );
        assert_eq!(
            parse("nixos-myprofile-generation-7.conf"),
            Some((Some("myprofile".to_owned()), 7))
        );
        assert_eq!(
            parse("nixos-my-profile-generation-7-specialisation-a-b.conf"),
            Some((Some("my-profile".to_owned()), 7))
        );
        // Boot counting suffixes
        assert_eq!(parse("nixos-generation-42+3-0.conf"), Some((None, 42)));
        assert_eq!(parse("nixos-generation-42+2.conf"), Some((None, 42)));
        assert_eq!(
            parse("nixos-generation-42-specialisation-foo+0-3.conf"),
            Some((None, 42))
        );
        // Not ours
        assert_eq!(parse("arch.conf"), None);
        assert_eq!(parse("nixos-generation-.conf"), None);
        assert_eq!(parse("nixos-generation-42.efi"), None);

        let uki = |n| parse_boot_file_name(n, "ekaos", ".efi");
        assert_eq!(uki("ekaos-generation-5.efi"), Some((None, 5)));
        assert_eq!(
            uki("ekaos-generation-5-specialisation-x.efi"),
            Some((None, 5))
        );
        assert_eq!(
            uki("ekaos-work-generation-5.efi"),
            Some((Some("work".to_owned()), 5))
        );
        assert_eq!(uki("other-generation-5.efi"), None);
    }

    #[test]
    fn prune_removes_orphans_from_an_ekaos_esp() {
        let dir = tempfile::tempdir().unwrap();
        let esp = dir.path();
        // Generation 1 is gone; 2 is live with boot counting; 3 is live.
        write(
            esp,
            "loader/entries/nixos-generation-1.conf",
            &entry(
                "EFI/ekaos/aaa-linux-6.1-bzImage.efi",
                "EFI/ekaos/bbb-initrd-initrd.efi",
            ),
        );
        write(
            esp,
            "loader/entries/nixos-generation-1-specialisation-x.conf",
            &entry(
                "EFI/ekaos/aaa-linux-6.1-bzImage.efi",
                "EFI/ekaos/ccc-initrd-initrd.efi",
            ),
        );
        write(
            esp,
            "loader/entries/nixos-generation-2+3-0.conf",
            &entry(
                "EFI/ekaos/ddd-linux-6.6-bzImage.efi",
                "EFI/ekaos/eee-initrd-initrd.efi",
            ),
        );
        write(
            esp,
            "loader/entries/nixos-generation-3.conf",
            &entry(
                "EFI/ekaos/ddd-linux-6.6-bzImage.efi",
                "EFI/ekaos/fff-initrd-initrd.efi",
            ),
        );
        // A profile entry whose number collides with a dead system generation
        write(
            esp,
            "loader/entries/nixos-work-generation-1.conf",
            &entry(
                "EFI/ekaos/ggg-linux-6.6-bzImage.efi",
                "EFI/ekaos/hhh-initrd-initrd.efi",
            ),
        );
        // A foreign entry is left alone, and so are the files it uses
        write(
            esp,
            "loader/entries/windows.conf",
            "title Windows\nefi /EFI/Microsoft/Boot/bootmgfw.efi\n",
        );
        for f in [
            "aaa-linux-6.1-bzImage.efi",
            "bbb-initrd-initrd.efi",
            "ccc-initrd-initrd.efi",
            "ddd-linux-6.6-bzImage.efi",
            "eee-initrd-initrd.efi",
            "fff-initrd-initrd.efi",
            "ggg-linux-6.6-bzImage.efi",
            "hhh-initrd-initrd.efi",
        ] {
            write(esp, &format!("EFI/ekaos/{f}"), "");
        }
        // Leftovers from a NixOS install that no entry references
        write(esp, "EFI/nixos/old-linux-bzImage.efi", "");
        // UKIs
        for f in [
            "ekaos-generation-1.efi",
            "ekaos-generation-1-specialisation-x.efi",
            "ekaos-generation-3.efi",
            "ekaos-work-generation-1.efi",
            "ekaos-work-generation-9.efi",
            "other-distro.efi",
        ] {
            write(esp, &format!("EFI/Linux/{f}"), "");
        }

        let live = active(&[(None, 2), (None, 3), (Some("work"), 1)]);

        // A dry run counts but removes nothing
        let before = std::fs::read_dir(esp.join("EFI/ekaos")).unwrap().count();
        let would = prune_boot_dir(esp, &live, true).unwrap();
        assert_eq!(
            std::fs::read_dir(esp.join("EFI/ekaos")).unwrap().count(),
            before
        );

        let removed = prune_boot_dir(esp, &live, false).unwrap();
        assert_eq!(removed, would);

        let names = |rel: &str| -> HashSet<String> {
            std::fs::read_dir(esp.join(rel))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        let set = |v: &[&str]| -> HashSet<String> { v.iter().map(|s| (*s).to_owned()).collect() };

        assert_eq!(
            names("loader/entries"),
            set(&[
                "nixos-generation-2+3-0.conf",
                "nixos-generation-3.conf",
                "nixos-work-generation-1.conf",
                "windows.conf",
            ])
        );
        assert_eq!(
            names("EFI/ekaos"),
            set(&[
                "ddd-linux-6.6-bzImage.efi",
                "eee-initrd-initrd.efi",
                "fff-initrd-initrd.efi",
                "ggg-linux-6.6-bzImage.efi",
                "hhh-initrd-initrd.efi",
            ])
        );
        assert!(names("EFI/nixos").is_empty());
        assert_eq!(
            names("EFI/Linux"),
            set(&[
                "ekaos-generation-3.efi",
                "ekaos-work-generation-1.efi",
                "other-distro.efi",
            ])
        );
        // 2 entries + 3 ekaos files + 1 nixos file + 3 UKIs
        assert_eq!(removed, 9);
    }

    #[test]
    fn prune_keeps_files_still_used_by_a_nixos_built_entry() {
        let dir = tempfile::tempdir().unwrap();
        let esp = dir.path();
        write(
            esp,
            "loader/entries/nixos-generation-4.conf",
            &entry(
                "EFI/nixos/kkk-linux-bzImage.efi",
                "EFI/nixos/lll-initrd-initrd.efi",
            ),
        );
        write(esp, "EFI/nixos/kkk-linux-bzImage.efi", "");
        write(esp, "EFI/nixos/lll-initrd-initrd.efi", "");
        write(esp, "EFI/nixos/mmm-initrd-initrd.efi", "");

        let removed = prune_boot_dir(esp, &active(&[(None, 4)]), false).unwrap();
        assert_eq!(removed, 1);
        assert!(esp.join("EFI/nixos/kkk-linux-bzImage.efi").exists());
        assert!(esp.join("EFI/nixos/lll-initrd-initrd.efi").exists());
        assert!(!esp.join("EFI/nixos/mmm-initrd-initrd.efi").exists());
    }

    #[test]
    fn prune_keeps_kernels_when_no_entry_references_any() {
        let dir = tempfile::tempdir().unwrap();
        let esp = dir.path();
        write(
            esp,
            "loader/entries/nixos-generation-1.conf",
            &entry("EFI/ekaos/aaa.efi", "EFI/ekaos/bbb.efi"),
        );
        write(esp, "EFI/ekaos/aaa.efi", "");
        write(esp, "EFI/ekaos/bbb.efi", "");

        // Only the entry goes; with nothing left referencing the kernel
        // files, they are kept.
        let removed = prune_boot_dir(esp, &active(&[(None, 2)]), false).unwrap();
        assert_eq!(removed, 1);
        assert!(esp.join("EFI/ekaos/aaa.efi").exists());
        assert!(esp.join("EFI/ekaos/bbb.efi").exists());
    }
}
