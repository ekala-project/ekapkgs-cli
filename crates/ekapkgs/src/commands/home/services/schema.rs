//! The service options schema: `validate`, `schema` and `update`.

use std::collections::HashMap;

use yansi::Paint;

use super::apply::{cmd_services_apply_quiet, user_unit_dir};
use super::generate::resolve_command_path;
use crate::config::TomlFile;
use crate::manifest::{HomeServiceEntry, HomeServices};

pub(super) fn cmd_services_validate(json_output: bool) -> color_eyre::Result<()> {
    let manifest = HomeServices::load()?;
    let schema = crate::service_schema::load_or_generate(".")?;

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for entry in &manifest.services {
        let options = crate::service_schema::options_for_service(&schema, &entry.name);

        // Check that required options without defaults are set in the config
        for opt in options {
            if opt.required && !has_config_key(&entry.config, &opt.path) {
                errors.push(format!(
                    "{}: required option '{}' is not set",
                    entry.name, opt.path
                ));
            }
        }

        // Warn on empty description
        if !entry.config.contains_key("description") {
            warnings.push(format!("{}: missing 'description'", entry.name));
        }
    }

    if json_output {
        let result = serde_json::json!({
            "services": manifest.services.len(),
            "errors": errors,
            "warnings": warnings,
        });
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    println!("Validating {} service(s)...", manifest.services.len());

    for entry in &manifest.services {
        let entry_errors: Vec<_> = errors
            .iter()
            .filter(|e| e.starts_with(&entry.name))
            .collect();
        let entry_warnings: Vec<_> = warnings
            .iter()
            .filter(|w| w.starts_with(&entry.name))
            .collect();

        if entry_errors.is_empty() && entry_warnings.is_empty() {
            println!("  {}: {}", entry.name, "OK".bold());
        } else {
            println!("  {}:", entry.name);
            for e in entry_errors {
                println!("    {} {e}", "ERROR:".bold());
            }
            for w in entry_warnings {
                println!("    {} {w}", "WARNING:".dim());
            }
        }
    }

    let total_errors = errors.len();
    let total_warnings = warnings.len();
    println!("\n{total_errors} error(s), {total_warnings} warning(s)");

    if total_errors > 0 {
        return Err(color_eyre::eyre::eyre!("Validation failed"));
    }

    Ok(())
}

// --- Schema (existing) ---

pub(super) fn cmd_services_schema(
    service: Option<&str>,
    json_output: bool,
) -> color_eyre::Result<()> {
    let schema = crate::service_schema::load_or_generate(".")?;

    if let Some(name) = service {
        let options = crate::service_schema::options_for_service(&schema, name);

        if json_output {
            if let Some(svc) = schema.services.get(name) {
                println!("{}", serde_json::to_string_pretty(svc)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&schema.base)?);
            }
            return Ok(());
        }

        if let Some(svc) = schema.services.get(name) {
            if !svc.description.is_empty() {
                println!("{}", svc.description);
                println!();
            }
        }

        if options.is_empty() {
            println!("No options found for service '{name}'.");
            return Ok(());
        }

        print_option_defs(options);
    } else {
        if json_output {
            println!("{}", serde_json::to_string_pretty(&schema)?);
            return Ok(());
        }

        if schema.services.is_empty() {
            println!(
                "No services discovered. Run {} to generate the schema.",
                "ekapkgs home services update".bold()
            );
            return Ok(());
        }

        println!("{}", "Discovered services:".bold());
        println!();
        for (name, svc) in &schema.services {
            let desc = if svc.description.is_empty() {
                "(no description)".to_owned()
            } else {
                svc.description.lines().next().unwrap_or("").to_owned()
            };
            let n_opts = svc.options.len();
            println!("  {} {}", name.bold(), format!("({n_opts} options)").dim());
            println!("    {desc}");
        }
        println!();
        println!(
            "{} base options available for any service",
            schema.base.options.len()
        );
    }

    Ok(())
}

pub(super) fn cmd_services_update(
    flake: &str,
    schema_only: bool,
    silent: bool,
) -> color_eyre::Result<()> {
    if schema_only {
        // Schema-only mode: regenerate the options schema cache.
        let spinner = ekapkgs_ui::progress::spinner("Generating service options schema...");
        let schema = crate::service_schema::generate(flake)?;
        spinner.finish_and_clear();
        crate::service_schema::write_cache(&schema)?;
        if !silent {
            println!(
                "Service schema: {} base options, {} services",
                schema.base.options.len(),
                schema.services.len(),
            );
        }
        return Ok(());
    }

    // Optionally refresh schema, but don't fail if the flake doesn't
    // have a services infrastructure.
    if !silent {
        let spinner = ekapkgs_ui::progress::spinner("Refreshing service schema...");
        match crate::service_schema::generate(flake) {
            Ok(schema) => {
                spinner.finish_and_clear();
                let _ = crate::service_schema::write_cache(&schema);
            },
            Err(_) => {
                spinner.finish_and_clear();
            },
        }
    }

    // Re-resolve binaries and re-apply all enabled services.
    let manifest = HomeServices::load()?;
    let direct_services: Vec<&HomeServiceEntry> = manifest
        .services
        .iter()
        .filter(|e| e.enable && e.config.get("command").and_then(|v| v.as_str()).is_some())
        .collect();

    if direct_services.is_empty() && manifest.services.iter().all(|s| !s.enable) {
        if !silent {
            println!("No enabled services to update.");
        }
        return Ok(());
    }

    // Re-resolve each service binary, bypassing existing GC roots, and
    // collect change info. Apply reuses these paths rather than resolving
    // again.
    let mut changes: Vec<(&str, Option<String>)> = Vec::new();
    let mut resolved: HashMap<String, String> = HashMap::new();
    for entry in &direct_services {
        let command = entry
            .config
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap();
        let svc_flake = entry.flake.as_deref().unwrap_or(&manifest.flake);
        let old_path = read_current_exec_start(&entry.name);
        let new_path = resolve_command_path(&entry.name, command, Some(svc_flake), true);
        changes.push((&entry.name, old_path));
        resolved.insert(entry.name.clone(), new_path);
    }

    if !silent {
        println!("Re-resolving service binaries...");
        for (name, old_path) in &changes {
            let new_path = &resolved[*name];
            if let Some(old) = old_path {
                if old == new_path {
                    println!("  {name} — unchanged");
                } else {
                    println!(
                        "  {name} — {} → {}",
                        abbreviate_store_path(old),
                        abbreviate_store_path(new_path)
                    );
                }
            } else {
                println!("  {name} — resolved to {}", abbreviate_store_path(new_path));
            }
        }
        println!();
    }

    // Re-apply to regenerate unit files and restart.
    cmd_services_apply_quiet(false, silent, &resolved)
}

/// Read the ExecStart path from a currently installed unit file.
fn read_current_exec_start(service_name: &str) -> Option<String> {
    let unit_dir = user_unit_dir().ok()?;
    let unit_path = unit_dir.join(format!("{service_name}.service"));
    let contents = std::fs::read_to_string(unit_path).ok()?;
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ExecStart=") {
            // ExecStart may have arguments — return just the binary path.
            return Some(rest.split_whitespace().next().unwrap_or(rest).to_owned());
        }
    }
    None
}

/// Abbreviate a nix store path for display: /nix/store/abc...xyz-name-1.0 → name-1.0
fn abbreviate_store_path(path: &str) -> &str {
    // Store paths look like /nix/store/<hash>-<name>
    // Strip the /nix/store/<hash>- prefix.
    if let Some(rest) = path.strip_prefix("/nix/store/") {
        if let Some(pos) = rest.find('-') {
            return &rest[pos + 1..];
        }
    }
    path
}

/// Check if a dot-separated key exists in a TOML table.
fn has_config_key(table: &toml::Table, key: &str) -> bool {
    let segments: Vec<&str> = key.split('.').collect();
    let mut current = table;
    for (i, seg) in segments.iter().enumerate() {
        if i == segments.len() - 1 {
            return current.contains_key(*seg);
        }
        match current.get(*seg).and_then(|v| v.as_table()) {
            Some(t) => current = t,
            None => return false,
        }
    }
    false
}

/// Print option definitions from the schema.
fn print_option_defs(options: &[crate::service_schema::OptionDef]) {
    for opt in options {
        let type_name = opt.option_type.display_name();
        let req = if opt.required { " (required)" } else { "" };
        println!(
            "  {} {}{req}",
            opt.path.bold(),
            format!("[{type_name}]").dim(),
        );
        if !opt.description.is_empty() {
            if let Some(first_line) = opt.description.lines().next() {
                let line = first_line.trim();
                if !line.is_empty() {
                    println!("    {line}");
                }
            }
        }
        if let Some(default) = &opt.default {
            if default.len() <= 60 {
                println!("    {}: {default}", "Default".dim());
            }
        }
    }
}
