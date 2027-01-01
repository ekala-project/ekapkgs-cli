use std::io::Write;

use ekapkgs_nix::installable::Installable;
use ekapkgs_nix::store::{self, PathInfoEntry};
use ekapkgs_nix::{NixCommand, eval, manifest};

use crate::cli::{SbomDiffFormat, SbomFormat};

mod component;
mod csv;
mod cyclonedx;
mod diff;
mod meta;

use component::{SbomComponent, build_component, build_manifest_index, coalesce_components};
use csv::write_csv;
use cyclonedx::write_cyclonedx;
use diff::{compute_diff, write_diff_csv, write_diff_json, write_diff_text};
use meta::{EvalMeta, build_eval_meta_index, eval_closure_meta, eval_package_meta};

pub fn execute(
    installable: &str,
    format: &SbomFormat,
    buildtime: bool,
    output: Option<&str>,
) -> color_eyre::Result<()> {
    let (root_path, components, closure_entries) = build_sbom_components(installable, buildtime)?;

    let writer: Box<dyn Write> = match output {
        Some(path) => Box::new(std::fs::File::create(path)?),
        None => Box::new(std::io::stdout().lock()),
    };

    match format {
        SbomFormat::Cyclonedx => write_cyclonedx(
            writer,
            installable,
            &root_path,
            &components,
            &closure_entries,
        ),
        SbomFormat::Csv => write_csv(writer, &components),
    }
}

pub fn execute_diff(
    old: &str,
    new: &str,
    format: &SbomDiffFormat,
    output: Option<&str>,
) -> color_eyre::Result<()> {
    // Build and evaluate both sides at once; each is dominated by nix.
    let (old_result, new_result) = std::thread::scope(|s| {
        let old_side = s.spawn(|| build_sbom_components(old, false));
        let new_result = build_sbom_components(new, false);
        let old_result = old_side
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (old_result, new_result)
    });
    let (_, old_components, _) = old_result?;
    let (_, new_components, _) = new_result?;

    let diff = compute_diff(&old_components, &new_components);

    let writer: Box<dyn Write> = match output {
        Some(path) => Box::new(std::fs::File::create(path)?),
        None => Box::new(std::io::stdout().lock()),
    };

    match format {
        SbomDiffFormat::Text => write_diff_text(writer, &diff),
        SbomDiffFormat::Json => write_diff_json(writer, &diff),
        SbomDiffFormat::Csv => write_diff_csv(writer, &diff),
    }
}

/// Build and query a closure, returning the root path, component list,
/// and raw closure entries.
fn build_sbom_components(
    installable: &str,
    buildtime: bool,
) -> color_eyre::Result<(String, Vec<SbomComponent>, Vec<PathInfoEntry>)> {
    let inst = Installable::new(installable);

    let outputs: Vec<eval::BuildOutput> = NixCommand::new(&["build"])
        .arg(installable)
        .arg("--json")
        .json()?;

    let root_path = outputs
        .first()
        .and_then(|o| o.out().or_else(|| o.paths().next()))
        .map(str::to_owned)
        .ok_or_else(|| color_eyre::eyre::eyre!("no output path for installable"))?;

    let manifest = manifest::load_manifest(&root_path);
    if manifest.is_some() {
        tracing::info!("Found embedded package manifest");
    }

    // Eval package metadata via nix eval --apply.
    // Use recursive closure walk for both runtime and buildtime — the nix
    // expression traverses buildInputs/propagatedBuildInputs which covers
    // runtime deps too, enriching the entire closure with metadata.
    let eval_spinner = ekapkgs_ui::progress::spinner("Evaluating package metadata...");
    let eval_metas: Vec<EvalMeta> = eval_closure_meta(installable)
        .or_else(|| {
            // Fall back to single-package eval if closure walk fails.
            eval_package_meta(installable).map(|m| vec![m])
        })
        .unwrap_or_default();
    eval_spinner.finish_and_clear();
    let eval_index = build_eval_meta_index(&eval_metas);

    let spinner = ekapkgs_ui::progress::spinner("Querying closure...");
    let closure_entries = if buildtime {
        let paths = eval::derivation_closure_paths(&inst)?;
        paths
            .into_iter()
            .map(|path| PathInfoEntry {
                path,
                nar_size: 0,
                closure_size: 0,
                references: Vec::new(),
            })
            .collect()
    } else {
        store::closure_path_info(&inst)?
    };
    spinner.finish_and_clear();

    let manifest_index = build_manifest_index(manifest.as_ref());
    let raw_components: Vec<SbomComponent> = closure_entries
        .iter()
        .map(|entry| build_component(entry, &manifest_index, &eval_index))
        .collect();
    let components = coalesce_components(raw_components);

    Ok((root_path, components, closure_entries))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The current time as an ISO 8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
fn utc_timestamp() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format() {
        let ts = utc_timestamp();
        // Should match YYYY-MM-DDTHH:MM:SSZ pattern.
        assert!(ts.ends_with('Z'));
        assert_eq!(ts.len(), 20);
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
    }
}
