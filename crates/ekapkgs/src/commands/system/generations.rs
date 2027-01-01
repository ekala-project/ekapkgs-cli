//! Reading and listing the generations of a system profile.

use std::path::{Path, PathBuf};

use jiff::Timestamp;

pub(super) struct Generation {
    pub(super) number: u64,
    pub(super) path: PathBuf,
    pub(super) created: Timestamp,
}

pub(super) fn discover_generations(profile_path: &str) -> color_eyre::Result<Vec<Generation>> {
    let profile = Path::new(profile_path);
    let profile_dir = profile.parent().unwrap_or(Path::new("/"));
    let profile_base = profile.file_name().unwrap_or_default().to_string_lossy();
    let gen_prefix = format!("{profile_base}-");

    let mut generations: Vec<Generation> = std::fs::read_dir(profile_dir)?
        .filter_map(std::result::Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let number: u64 = name
                .strip_prefix(&gen_prefix)?
                .strip_suffix("-link")?
                .parse()
                .ok()?;
            let path = std::fs::read_link(e.path()).ok()?;
            let modified = e.metadata().ok()?.modified().ok()?;
            let created = Timestamp::try_from(modified).ok()?;
            Some(Generation {
                number,
                path,
                created,
            })
        })
        .collect();
    generations.sort_by_key(|g| g.number);
    Ok(generations)
}

/// The number of the generation `profile` points at.
///
/// nix-env points a profile at its generation link (`system-2-link`), so
/// the generation is read from the link name; several generations can
/// hold the same store path. A profile set some other way is matched by
/// its store path.
pub(super) fn current_generation(profile: &str, generations: &[Generation]) -> Option<u64> {
    let target = std::fs::read_link(profile).ok()?;
    let base = Path::new(profile).file_name()?.to_string_lossy();
    let by_link = target
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(&format!("{base}-")))
        .and_then(|rest| rest.strip_suffix("-link"))
        .and_then(|n| n.parse().ok())
        .filter(|n| generations.iter().any(|g| g.number == *n));
    by_link.or_else(|| {
        let path = std::fs::canonicalize(profile).ok()?;
        generations
            .iter()
            .rev()
            .find(|g| std::fs::canonicalize(&g.path).ok().as_ref() == Some(&path))
            .map(|g| g.number)
    })
}

pub(super) fn cmd_list_generations(json_output: bool, profile: &str) -> color_eyre::Result<()> {
    let generations = discover_generations(profile)?;

    if generations.is_empty() {
        if json_output {
            println!("[]");
        } else {
            println!("No system generations found.");
        }
        return Ok(());
    }

    let current = current_generation(profile, &generations);

    if json_output {
        let entries: Vec<serde_json::Value> = generations
            .iter()
            .map(|g| {
                serde_json::json!({
                    "number": g.number,
                    "path": g.path.to_string_lossy(),
                    "created_at": g.created.to_string(),
                    "current": current == Some(g.number),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else {
        for g in &generations {
            let marker = if current == Some(g.number) {
                " (current)"
            } else {
                ""
            };
            println!("{:>4}  {}{marker}", g.number, g.path.display());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generation(number: u64, path: &Path) -> Generation {
        Generation {
            number,
            path: path.to_owned(),
            created: Timestamp::UNIX_EPOCH,
        }
    }

    #[test]
    fn the_current_generation_is_read_from_the_profile_link() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        // Generations 1 and 3 hold the same system
        for (n, target) in [(1, &a), (2, &b), (3, &a)] {
            std::os::unix::fs::symlink(target, dir.path().join(format!("system-{n}-link")))
                .unwrap();
        }
        let profile = dir.path().join("system");
        std::os::unix::fs::symlink("system-1-link", &profile).unwrap();
        let profile = profile.to_str().unwrap();

        let gens = discover_generations(profile).unwrap();
        assert_eq!(current_generation(profile, &gens), Some(1));

        std::fs::remove_file(profile).unwrap();
        std::os::unix::fs::symlink("system-3-link", profile).unwrap();
        assert_eq!(current_generation(profile, &gens), Some(3));

        // Not a generation link: matched by store path, newest first
        std::fs::remove_file(profile).unwrap();
        std::os::unix::fs::symlink(&a, profile).unwrap();
        assert_eq!(
            current_generation(profile, &[generation(1, &a), generation(3, &a)]),
            Some(3)
        );
    }
}
