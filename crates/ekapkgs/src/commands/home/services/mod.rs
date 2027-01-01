//! `home services`: user services managed as systemd user units, declared
//! in `home-services.toml`.

use yansi::Paint;

use self::apply::cmd_services_apply;
use self::generate::remove_service_gcroot;
use self::runtime::{
    cmd_services_inspect, cmd_services_linger, cmd_services_list, cmd_services_logs,
    cmd_services_restart, cmd_services_status,
};
use self::schema::{cmd_services_schema, cmd_services_update, cmd_services_validate};
use super::home_dir;
use crate::cli::HomeServicesCommand;
use crate::config::TomlFile;
use crate::manifest::{HomeServiceEntry, HomeServices};

mod apply;
mod generate;
mod runtime;
mod schema;

// ---------------------------------------------------------------------------
// Services
// ---------------------------------------------------------------------------

pub(super) fn cmd_services(command: HomeServicesCommand) -> color_eyre::Result<()> {
    match command {
        HomeServicesCommand::Add {
            service,
            template,
            flake,
            sets,
            no_apply,
        } => cmd_services_add(
            &service,
            template.as_deref(),
            flake.as_deref(),
            &sets,
            no_apply,
        ),
        HomeServicesCommand::Remove {
            services,
            no_apply,
            purge,
        } => cmd_services_remove(&services, no_apply, purge),
        HomeServicesCommand::Set {
            service,
            key,
            value,
        } => cmd_services_set(&service, &key, &value),
        HomeServicesCommand::Unset { service, key } => cmd_services_unset(&service, &key),
        HomeServicesCommand::Enable { services } => cmd_services_enable(&services),
        HomeServicesCommand::Disable { services } => cmd_services_disable(&services),
        HomeServicesCommand::Apply { dry_run } => cmd_services_apply(dry_run),
        HomeServicesCommand::Status { service, json } => {
            cmd_services_status(service.as_deref(), json)
        },
        HomeServicesCommand::Logs {
            service,
            follow,
            lines,
            since,
        } => cmd_services_logs(&service, follow, lines, since.as_deref()),
        HomeServicesCommand::Restart { services } => cmd_services_restart(&services),
        HomeServicesCommand::List { json, all } => cmd_services_list(json, all),
        HomeServicesCommand::Inspect { service, json } => cmd_services_inspect(&service, json),
        HomeServicesCommand::Validate { json } => cmd_services_validate(json),
        HomeServicesCommand::Export { output } => cmd_services_export(output.as_deref()),
        HomeServicesCommand::Import { file, merge } => cmd_services_import(&file, merge),
        HomeServicesCommand::Linger { enable, disable } => cmd_services_linger(enable, disable),
        HomeServicesCommand::Schema { service, json } => {
            cmd_services_schema(service.as_deref(), json)
        },
        HomeServicesCommand::Update {
            flake,
            schema_only,
            silent,
        } => cmd_services_update(&flake, schema_only, silent),
    }
}

// --- Manifest mutation commands ---

fn cmd_services_add(
    service: &str,
    template_name: Option<&str>,
    flake: Option<&str>,
    sets: &[String],
    no_apply: bool,
) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomeServices::load_locked()?;

    if manifest.get(service).is_some() {
        return Err(color_eyre::eyre::eyre!(
            "Service '{service}' already exists in the manifest. Use `set` to modify it."
        ));
    }

    let mut entry = HomeServiceEntry {
        name: service.to_owned(),
        enable: true,
        flake: flake.map(str::to_owned),
        config: toml::Table::new(),
    };

    // Apply template defaults if specified.
    if let Some(tmpl_name) = template_name {
        let tmpl = crate::service_templates::find_template(tmpl_name).ok_or_else(|| {
            let available = crate::service_templates::template_names().join(", ");
            color_eyre::eyre::eyre!("Unknown template '{tmpl_name}'. Available: {available}")
        })?;
        crate::service_templates::apply_template(tmpl, &mut entry.config);
    }

    // Apply --set key=value pairs (overrides template defaults).
    for kv in sets {
        let (key, value) = kv.split_once('=').ok_or_else(|| {
            color_eyre::eyre::eyre!("Invalid --set format '{kv}': expected KEY=VALUE")
        })?;
        let toml_value = parse_toml_value(value);
        entry.set_config(key, toml_value);
    }

    // Check for port conflicts before adding.
    check_port_conflicts(&entry.config, &manifest);

    manifest.add(entry);
    manifest.save()?;

    println!(
        "Added service {} to {}",
        service.bold(),
        HomeServices::path().display()
    );

    if !no_apply {
        cmd_services_apply(false)?;
    }

    Ok(())
}

fn cmd_services_remove(services: &[String], no_apply: bool, purge: bool) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomeServices::load_locked()?;
    let mut removed = 0u32;

    for name in services {
        if manifest.remove(name) {
            removed += 1;
        } else {
            tracing::warn!("{name} is not in the manifest, skipping");
        }
    }

    manifest.save()?;

    if removed > 0 {
        // Remove GC roots for removed services so their store paths
        // can be garbage collected.
        for name in services {
            remove_service_gcroot(name);
        }

        println!("Removed {removed} service(s)");
        if !no_apply {
            cmd_services_apply(false)?;
        }
        if purge {
            let home = home_dir()?;
            for name in services {
                let data_dir = home.join(".local/share").join(name);
                if data_dir.exists() {
                    std::fs::remove_dir_all(&data_dir)?;
                    println!("Purged data directory: {}", data_dir.display());
                }
            }
        }
    }

    Ok(())
}

fn cmd_services_set(service: &str, key: &str, value: &str) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomeServices::load_locked()?;

    let entry = manifest.get_mut(service).ok_or_else(|| {
        color_eyre::eyre::eyre!("Service '{service}' not found in manifest. Use `add` first.")
    })?;

    let toml_value = parse_toml_value(value);
    entry.set_config(key, toml_value);
    manifest.save()?;

    println!("Set {service}.{key} = {value}");
    println!(
        "{}",
        "Run `ekapkgs home services apply` to activate changes.".dim()
    );

    Ok(())
}

fn cmd_services_unset(service: &str, key: &str) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomeServices::load_locked()?;

    let entry = manifest
        .get_mut(service)
        .ok_or_else(|| color_eyre::eyre::eyre!("Service '{service}' not found in manifest."))?;

    if entry.unset_config(key) {
        manifest.save()?;
        println!("Unset {service}.{key} (reverted to default)");
        println!(
            "{}",
            "Run `ekapkgs home services apply` to activate changes.".dim()
        );
    } else {
        println!("Key '{key}' not found in {service} config.");
    }

    Ok(())
}

fn cmd_services_enable(services: &[String]) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomeServices::load_locked()?;
    let mut count = 0u32;

    for name in services {
        if let Some(entry) = manifest.get_mut(name) {
            if !entry.enable {
                entry.enable = true;
                count += 1;
            } else {
                tracing::warn!("{name} is already enabled");
            }
        } else {
            tracing::warn!("{name} is not in the manifest");
        }
    }

    manifest.save()?;

    if count > 0 {
        println!("Enabled {count} service(s)");
        println!(
            "{}",
            "Run `ekapkgs home services apply` to activate changes.".dim()
        );
    }

    Ok(())
}

fn cmd_services_disable(services: &[String]) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomeServices::load_locked()?;
    let mut count = 0u32;

    for name in services {
        if let Some(entry) = manifest.get_mut(name) {
            if entry.enable {
                entry.enable = false;
                count += 1;
            } else {
                tracing::warn!("{name} is already disabled");
            }
        } else {
            tracing::warn!("{name} is not in the manifest");
        }
    }

    manifest.save()?;

    if count > 0 {
        println!("Disabled {count} service(s)");
        println!(
            "{}",
            "Run `ekapkgs home services apply` to activate changes.".dim()
        );
    }

    Ok(())
}

// --- Portability ---

fn cmd_services_export(output: Option<&str>) -> color_eyre::Result<()> {
    let manifest = HomeServices::load()?;
    let contents = toml::to_string_pretty(&manifest)?;

    if let Some(path) = output {
        std::fs::write(path, &contents)?;
        println!("Exported {} service(s) to {path}", manifest.services.len());
    } else {
        print!("{contents}");
    }

    Ok(())
}

fn cmd_services_import(file: &str, merge: bool) -> color_eyre::Result<()> {
    let contents = std::fs::read_to_string(file)?;
    let imported: HomeServices = toml::from_str(&contents)?;
    let (current, _lock) = HomeServices::load_locked()?;

    let manifest = if merge {
        let mut current = current;
        current.merge(imported.services);
        current
    } else {
        imported
    };

    manifest.save()?;

    println!("Imported {} service(s)", manifest.services.len());
    println!("{}", "Run `ekapkgs home services apply` to activate.".dim());

    Ok(())
}

// --- Service helpers ---

/// Extract port numbers from a service config's `ports` table.
pub(crate) fn extract_ports(config: &toml::Table) -> Vec<u16> {
    let mut ports = Vec::new();
    if let Some(toml::Value::Table(ports_table)) = config.get("ports") {
        for (_name, value) in ports_table {
            if let Some(table) = value.as_table() {
                if let Some(port) = table.get("port").and_then(toml::Value::as_integer) {
                    if let Ok(p) = u16::try_from(port) {
                        ports.push(p);
                    }
                }
            }
        }
    }
    // Also check a top-level `port` key (common in simple configs).
    if let Some(port) = config.get("port").and_then(toml::Value::as_integer) {
        if let Ok(p) = u16::try_from(port) {
            ports.push(p);
        }
    }
    ports
}

/// Check if any ports in the new service config conflict with existing
/// ekapkgs services or system listeners. Emits warnings but does not block.
fn check_port_conflicts(new_config: &toml::Table, manifest: &HomeServices) {
    let new_ports = extract_ports(new_config);
    if new_ports.is_empty() {
        return;
    }

    // Check against other ekapkgs-managed services.
    for existing in &manifest.services {
        let existing_ports = extract_ports(&existing.config);
        for port in &new_ports {
            if existing_ports.contains(port) {
                tracing::warn!(
                    "Port {port} conflicts with existing service '{}'",
                    existing.name
                );
            }
        }
    }

    // Check if any port is already bound on the system.
    for port in &new_ports {
        if is_port_in_use(*port) {
            tracing::warn!("Port {port} is already in use by another process");
        }
    }
}

/// Check if a TCP port is currently in use by attempting to bind it.
fn is_port_in_use(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_err()
}

/// Parse a string value into a TOML value, inferring the type.
fn parse_toml_value(s: &str) -> toml::Value {
    // Try bool
    if s == "true" {
        return toml::Value::Boolean(true);
    }
    if s == "false" {
        return toml::Value::Boolean(false);
    }

    // Try integer
    if let Ok(n) = s.parse::<i64>() {
        return toml::Value::Integer(n);
    }

    // Try float (but not if it looks like an integer)
    if s.contains('.') {
        if let Ok(f) = s.parse::<f64>() {
            return toml::Value::Float(f);
        }
    }

    // Try JSON array → TOML array (for --set 'args=["a","b"]')
    if s.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(s) {
            let toml_arr: Vec<toml::Value> =
                arr.into_iter().filter_map(|v| json_to_toml(&v)).collect();
            return toml::Value::Array(toml_arr);
        }
    }

    // Default: string
    toml::Value::String(s.to_owned())
}

/// Convert a JSON value to a TOML value.
fn json_to_toml(v: &serde_json::Value) -> Option<toml::Value> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(toml::Value::Boolean(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(toml::Value::Integer(i))
            } else {
                n.as_f64().map(toml::Value::Float)
            }
        },
        serde_json::Value::String(s) => Some(toml::Value::String(s.clone())),
        serde_json::Value::Array(arr) => {
            let items: Vec<toml::Value> = arr.iter().filter_map(json_to_toml).collect();
            Some(toml::Value::Array(items))
        },
        serde_json::Value::Object(map) => {
            let mut table = toml::Table::new();
            for (k, val) in map {
                if let Some(tv) = json_to_toml(val) {
                    table.insert(k.clone(), tv);
                }
            }
            Some(toml::Value::Table(table))
        },
    }
}
