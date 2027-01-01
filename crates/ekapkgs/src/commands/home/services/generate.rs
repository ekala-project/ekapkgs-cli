//! Generating unit files and the Nix expression for services, resolving
//! service commands and keeping their GC roots.

use std::collections::HashMap;

use crate::manifest::{HomeServiceEntry, HomeServices};

/// Generate a systemd unit file directly from a service entry's config.
///
/// This avoids Nix evaluation entirely — suitable for services whose config
/// has an explicit `command` (e.g., those added via `--template`).
/// `resolved` holds command paths already resolved this run, by service
/// name.
pub(super) fn generate_direct_unit_file(
    entry: &HomeServiceEntry,
    manifest_flake: &str,
    resolved: &HashMap<String, String>,
) -> color_eyre::Result<String> {
    let command = entry
        .config
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| color_eyre::eyre::eyre!("Service '{}' has no command", entry.name))?;

    let args = entry
        .config
        .get("args")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let description = entry
        .config
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or(&entry.name);

    // Resolve the command to an absolute path. Falls back to nix build
    // to fetch the binary from the store if it's not on PATH. Creates a
    // GC root so the store path survives garbage collection.
    let resolved = match resolved.get(&entry.name) {
        Some(path) => path.clone(),
        None => {
            let flake = entry.flake.as_deref().unwrap_or(manifest_flake);
            resolve_command_path(&entry.name, command, Some(flake), false)
        },
    };
    let exec_start = if args.is_empty() {
        resolved
    } else {
        format!("{resolved} {args}")
    };

    let stop_signal = entry
        .config
        .get("stop_signal")
        .and_then(|v| v.as_str())
        .unwrap_or("SIGTERM");

    let unit = [
        "[Unit]".to_owned(),
        format!("Description={description}"),
        String::new(),
        "[Service]".to_owned(),
        "Type=simple".to_owned(),
        format!("ExecStart={exec_start}"),
        "Restart=on-failure".to_owned(),
        "RestartSec=5".to_owned(),
        format!("KillSignal={stop_signal}"),
        String::new(),
        "[Install]".to_owned(),
        "WantedBy=default.target".to_owned(),
        String::new(),
    ]
    .join("\n");

    Ok(unit)
}

/// Resolve a command name to its absolute path.
///
/// Tries in order: already absolute, PATH lookup, the service's existing
/// GC root (unless `refresh`), nix build from the service's flake (or
/// nixpkgs). The nix build path ensures the binary is in the store even if
/// it's not on the user's PATH, and creates a GC root to prevent it from
/// being garbage collected.
pub(super) fn resolve_command_path(
    service_name: &str,
    command: &str,
    flake: Option<&str>,
    refresh: bool,
) -> String {
    if command.starts_with('/') {
        return command.to_owned();
    }
    if let Ok(path) = which::which(command) {
        return path.to_string_lossy().into_owned();
    }

    if !refresh {
        if let Some(path) = command_in_gcroot(service_name, command) {
            return path;
        }
    }

    let flake_ref = flake.unwrap_or("nixpkgs");

    if let Ok(path) = resolve_command_via_nix(service_name, command, flake_ref) {
        return path;
    }

    command.to_owned()
}

/// Directory for service GC root symlinks. Each symlink points to a nix
/// store path used by a managed service, preventing garbage collection.
fn service_gcroots_dir() -> color_eyre::Result<std::path::PathBuf> {
    let dir = crate::dirs::config_dir().join("service-roots");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// `command` in the store path a service's GC root already points to.
fn command_in_gcroot(service_name: &str, command: &str) -> Option<String> {
    let root = std::fs::canonicalize(service_gcroots_dir().ok()?.join(service_name)).ok()?;
    binary_in(&root.to_string_lossy(), command)
}

/// The path of `command` under `store_path`'s `bin` or `sbin`, if it exists.
fn binary_in(store_path: &str, command: &str) -> Option<String> {
    ["bin", "sbin"]
        .into_iter()
        .map(|dir| format!("{store_path}/{dir}/{command}"))
        .find(|path| std::path::Path::new(path).exists())
}

/// The package that provides `command`: the template whose service command
/// or health check runs it, else a package named like the command.
fn package_for_command(command: &str) -> &str {
    // Commands without a template of their own.
    if matches!(command, "redis-server" | "redis-cli") {
        return "redis";
    }
    crate::service_templates::all_templates()
        .iter()
        .find(|t| {
            t.command == command
                || t.health_check
                    .and_then(|h| h.split_whitespace().next())
                    .is_some_and(|c| c == command)
        })
        .map_or(command, |t| t.package)
}

/// Build a package via nix and return the absolute path to its binary.
///
/// Creates a GC root symlink in the service-roots directory so the store
/// path is not garbage collected while the service is configured.
fn resolve_command_via_nix(
    service_name: &str,
    command: &str,
    flake: &str,
) -> color_eyre::Result<String> {
    let gcroot_path = service_gcroots_dir()?.join(service_name);
    let installable = format!("{flake}#{}", package_for_command(command));
    tracing::info!("Resolving {command} via {installable}...");

    // Use --out-link to create a GC root symlink that prevents the
    // store path from being garbage collected.
    let out_link = gcroot_path.to_str().unwrap_or("result");
    if let Ok(Some(store_path)) =
        ekapkgs_nix::eval::build_out(&installable, &["--out-link", out_link])
    {
        if let Some(path) = binary_in(&store_path, command) {
            return Ok(path);
        }
    }

    Err(color_eyre::eyre::eyre!(
        "Could not resolve command '{command}' from {flake}"
    ))
}

/// Remove the GC root for a service, allowing its store paths to be
/// garbage collected.
pub(super) fn remove_service_gcroot(service_name: &str) {
    if let Ok(gcroots) = service_gcroots_dir() {
        let gcroot_path = gcroots.join(service_name);
        if gcroot_path.exists() || gcroot_path.is_symlink() {
            let _ = std::fs::remove_file(&gcroot_path);
            tracing::debug!("Removed GC root for {service_name}");
        }
    }
}

/// Build the nix expression that produces a derivation containing all service
/// unit files. The expression imports the service infrastructure from the
/// manifest's flake and passes the TOML config as a nix attrset.
pub(super) fn build_services_nix_expr(manifest: &HomeServices) -> color_eyre::Result<String> {
    // The infrastructure flake provides the service builders. Use the first
    // enabled entry's flake override, falling back to the manifest default.
    let infra_flake = manifest
        .services
        .iter()
        .filter(|s| s.enable)
        .find_map(|s| s.flake.as_deref())
        .unwrap_or(&manifest.flake);
    let flake_ref = resolve_flake_ref(infra_flake)?;

    // Convert each enabled service entry's config to a nix attrset literal
    let mut service_defs = Vec::new();
    for entry in &manifest.services {
        if !entry.enable {
            continue;
        }
        let nix_config = toml_table_to_nix(&entry.config);
        let escaped_name = escape_nix_string(&entry.name);
        service_defs.push(format!(
            r#"    "{escaped_name}" = {{ enable = true; {config} }};"#,
            config = nix_config,
        ));
    }
    let services_attrset = service_defs.join("\n");

    let escaped_flake_ref = escape_nix_string(&flake_ref);
    let expr = format!(
        r#"
let
  flake = builtins.getFlake "{escaped_flake_ref}";
  system = builtins.currentSystem;
  pkgs = flake.legacyPackages.${{system}}
         or flake.pkgs.${{system}}
         or (import <nixpkgs> {{}});
  services = import (flake.outPath + "/services/default.nix") {{ inherit pkgs; }};

  serviceConfig = {{
{services_attrset}
  }};

  units = services.buildSystemdUserServices serviceConfig;

  # Merge all unit file derivations into a single output directory
  merged = pkgs.runCommand "ekapkgs-user-services" {{}} ''
    mkdir -p $out
    {copy_commands}
  '';
in merged
"#,
        copy_commands = {
            let mut cmds = Vec::new();
            for entry in &manifest.services {
                if !entry.enable {
                    continue;
                }
                let escaped_name = escape_nix_string(&entry.name);
                // Copy all unit files (.service, .socket, .timer) produced
                // by the service builder rather than hardcoding a single
                // .service file. This supports socket-activated and
                // timer-triggered services.
                cmds.push(format!(
                    r#"    for f in ${{units."{escaped_name}"}}/*; do
      case "$f" in
        *.service|*.socket|*.timer) cp "$f" "$out/$(basename "$f")" ;;
      esac
    done"#,
                ));
            }
            cmds.join("\n")
        },
    );

    Ok(expr)
}

/// Convert a TOML table to a nix attrset string (inline).
fn toml_table_to_nix(table: &toml::Table) -> String {
    let mut parts = Vec::new();
    for (key, value) in table {
        let nix_key = escape_nix_key(key);
        let nix_val = toml_value_to_nix(value);
        parts.push(format!("{nix_key} = {nix_val};"));
    }
    parts.join(" ")
}

/// Convert a TOML value to a nix expression string.
fn toml_value_to_nix(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => format!("\"{}\"", escape_nix_string(s)),
        toml::Value::Integer(n) => n.to_string(),
        toml::Value::Float(f) => {
            // Nix floats must have a decimal point
            let s = f.to_string();
            if s.contains('.') { s } else { format!("{s}.0") }
        },
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(toml_value_to_nix).collect();
            format!("[ {} ]", items.join(" "))
        },
        toml::Value::Table(table) => {
            let inner = toml_table_to_nix(table);
            format!("{{ {inner} }}")
        },
        toml::Value::Datetime(dt) => format!("\"{}\"", dt),
    }
}

/// Escape a nix attribute key (quote if it contains special characters).
fn escape_nix_key(key: &str) -> String {
    if key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        key.to_owned()
    } else {
        format!("\"{}\"", escape_nix_string(key))
    }
}

/// Escape a string for use inside nix double quotes.
fn escape_nix_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace("${", "\\${")
}

/// Resolve a flake reference to an absolute path if it's local.
fn resolve_flake_ref(flake: &str) -> color_eyre::Result<String> {
    if flake == "." || flake.starts_with("./") || flake.starts_with('/') {
        let path = std::path::Path::new(flake);
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        Ok(abs
            .canonicalize()
            .unwrap_or(abs)
            .to_string_lossy()
            .into_owned())
    } else {
        Ok(flake.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_unit_file_has_one_directive_per_line() {
        let mut config = toml::Table::new();
        config.insert("command".into(), "/bin/sleep".into());
        config.insert("args".into(), "60".into());
        let entry = HomeServiceEntry {
            name: "napper".to_owned(),
            enable: true,
            flake: None,
            config,
        };
        let unit = generate_direct_unit_file(&entry, "nixpkgs", &HashMap::new()).unwrap();
        let expected = [
            "[Unit]",
            "Description=napper",
            "",
            "[Service]",
            "Type=simple",
            "ExecStart=/bin/sleep 60",
            "Restart=on-failure",
            "RestartSec=5",
            "KillSignal=SIGTERM",
            "",
            "[Install]",
            "WantedBy=default.target",
            "",
        ]
        .join("\n");
        assert_eq!(unit, expected);
        assert!(!unit.contains('\\'));
    }
}
