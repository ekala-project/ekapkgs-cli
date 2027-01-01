//! Runtime control and inspection of running services: status, logs,
//! restart, list, inspect and linger.

use std::process::Command;

use yansi::Paint;

use super::apply::{managed_unit_files, strip_unit_suffix};
use super::extract_ports;
use crate::commands::home::home_dir;
use crate::config::TomlFile;
use crate::manifest::HomeServices;
use crate::systemd_user::{self, owned_by};

// --- Runtime control ---

pub(super) fn cmd_services_status(
    service: Option<&str>,
    json_output: bool,
) -> color_eyre::Result<()> {
    let manifest = HomeServices::load()?;

    let names: Vec<&str> = if let Some(name) = service {
        if manifest.get(name).is_none() {
            return Err(color_eyre::eyre::eyre!(
                "Service '{name}' is not in the manifest."
            ));
        }
        vec![name]
    } else {
        manifest
            .services
            .iter()
            .filter(|s| s.enable)
            .map(|s| s.name.as_str())
            .collect()
    };

    if names.is_empty() {
        println!("No enabled services.");
        return Ok(());
    }

    if json_output {
        let mut statuses = Vec::new();
        for name in &names {
            statuses.push(systemd_user::service_status(name));
        }
        println!("{}", serde_json::to_string_pretty(&statuses)?);
        return Ok(());
    }

    println!(
        "{:<24} {:<12} {:<8} {}",
        "SERVICE".bold(),
        "STATUS".bold(),
        "PID".bold(),
        "DESCRIPTION".bold()
    );
    for name in &names {
        let status = systemd_user::service_status(name);
        let pid_str = status.pid.map_or_else(|| "-".to_owned(), |p| p.to_string());
        let desc = manifest
            .get(name)
            .and_then(|e| e.config.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or("-");
        println!("{name:<24} {:<12} {pid_str:<8} {desc}", status.active_state);
    }

    Ok(())
}

pub(super) fn cmd_services_logs(
    service: &str,
    follow: bool,
    lines: u32,
    since: Option<&str>,
) -> color_eyre::Result<()> {
    let mut cmd = std::process::Command::new("journalctl");
    cmd.arg("--user")
        .arg("-u")
        .arg(format!("{service}.service"))
        .arg("-n")
        .arg(lines.to_string());

    if follow {
        cmd.arg("-f");
    }
    if let Some(since_val) = since {
        cmd.arg("--since").arg(since_val);
    }

    crate::process::run_checked(&mut cmd, "Failed to run journalctl", |code| {
        format!("journalctl exited with {code}")
    })
}

pub(super) fn cmd_services_restart(services: &[String]) -> color_eyre::Result<()> {
    let unit_files = managed_unit_files()?;
    for name in services {
        tracing::info!("Restarting {name}...");

        // Collect all unit files belonging to this service
        let mut units_to_restart: Vec<&str> = unit_files
            .iter()
            .map(|(file, _)| file.as_str())
            .filter(|file| owned_by(strip_unit_suffix(file), name))
            .collect();

        // Fallback: just try the .service unit
        let service_unit = format!("{name}.service");
        if units_to_restart.is_empty() {
            units_to_restart.push(&service_unit);
        }

        let mut ok = true;
        for unit in &units_to_restart {
            let status = systemd_user::run_inherited(&["restart", unit])
                .map_err(|e| color_eyre::eyre::eyre!("Failed to run systemctl: {e}"))?;

            if !status.success() {
                ok = false;
                tracing::warn!("Failed to restart {unit}");
            }
        }

        if ok {
            println!("Restarted {}", name.bold());
        }
    }
    Ok(())
}

// --- Inspection ---

pub(super) fn cmd_services_list(json_output: bool, show_all: bool) -> color_eyre::Result<()> {
    let manifest = HomeServices::load()?;

    let entries: Vec<_> = if show_all {
        manifest.services.iter().collect()
    } else {
        manifest.services.iter().filter(|s| s.enable).collect()
    };

    if json_output {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }

    if entries.is_empty() {
        if show_all {
            println!("No services in the manifest.");
        } else {
            println!("No enabled services. Use --all to include disabled.");
        }
        println!(
            "{}",
            "Use `ekapkgs home services add <service>` to add one.".dim()
        );
        return Ok(());
    }

    println!(
        "{:<24} {:<10} {:<20}",
        "SERVICE".bold(),
        "ENABLED".bold(),
        "FLAKE".bold()
    );
    for entry in &entries {
        let enabled = if entry.enable { "yes" } else { "no" };
        let flake = entry.flake.as_deref().unwrap_or(&manifest.flake);
        println!("{:<24} {enabled:<10} {flake:<20}", entry.name);
    }
    println!("\n{} service(s)", entries.len());

    Ok(())
}

pub(super) fn cmd_services_inspect(service: &str, json_output: bool) -> color_eyre::Result<()> {
    let manifest = HomeServices::load()?;

    let entry = manifest
        .get(service)
        .ok_or_else(|| color_eyre::eyre::eyre!("Service '{service}' not found in manifest."))?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(entry)?);
        return Ok(());
    }

    println!("{}", service.bold());
    println!(
        "  {}: {}",
        "Enabled".dim(),
        if entry.enable { "yes" } else { "no" }
    );
    println!(
        "  {}: {}",
        "Flake".dim(),
        entry.flake.as_deref().unwrap_or(&manifest.flake)
    );
    println!("  {}: {}", "Manifest".dim(), HomeServices::path().display());

    // Show runtime status.
    let status = systemd_user::service_status(service);
    println!(
        "  {}: {} {}",
        "Status".dim(),
        status.active_state,
        status.pid.map(|p| format!("(PID {p})")).unwrap_or_default()
    );

    // Show connection info derived from port config and service name.
    let ports = extract_ports(&entry.config);
    if !ports.is_empty() {
        println!();
        println!("  {}:", "Connection".bold());
        for port in &ports {
            let protocol = infer_service_protocol(service);
            let url = format!("{protocol}://127.0.0.1:{port}");
            println!("    {}: {url}", "URL".dim());
        }
    }

    // Show data directory if it exists.
    if let Ok(home) = home_dir() {
        let data_dir = home.join(".local/share").join(service);
        if data_dir.exists() {
            println!("    {}: {}", "Data".dim(), data_dir.display());
        }
    }

    // Show log hint.
    println!("    {}: ekapkgs home services logs {service}", "Logs".dim());

    if !entry.config.is_empty() {
        println!();
        println!("  {}:", "Configuration".bold());
        print_toml_table(&entry.config, 4);
    }

    Ok(())
}

/// Infer the connection protocol for a service based on its name.
fn infer_service_protocol(service: &str) -> &'static str {
    match service {
        "redis" | "valkey" => "redis",
        "postgres" | "postgresql" => "postgresql",
        "mysql" | "mariadb" => "mysql",
        "mongodb" | "mongod" => "mongodb",
        "nats" => "nats",
        "rabbitmq" => "amqp",
        _ => "tcp",
    }
}

// --- Linger ---

pub(super) fn cmd_services_linger(enable: bool, disable: bool) -> color_eyre::Result<()> {
    if enable {
        crate::process::run_checked(
            Command::new("loginctl").arg("enable-linger"),
            "Failed to run loginctl",
            |_| "Failed to enable linger".to_owned(),
        )?;
        println!("Linger enabled for current user.");
    } else if disable {
        crate::process::run_checked(
            Command::new("loginctl").arg("disable-linger"),
            "Failed to run loginctl",
            |_| "Failed to disable linger".to_owned(),
        )?;
        println!("Linger disabled for current user.");
    } else {
        // Show status
        let user = std::env::var("USER").unwrap_or_else(|_| "unknown".into());
        let linger_path = format!("/var/lib/systemd/linger/{user}");
        if std::path::Path::new(&linger_path).exists() {
            println!("Linger is {} for {user}", "enabled".bold());
        } else {
            println!("Linger is {} for {user}", "disabled".bold());
            println!(
                "{}",
                "Enable with `ekapkgs home services linger --enable` for services to persist \
                 beyond login."
                    .dim()
            );
        }
    }

    Ok(())
}

/// Print a TOML table with indentation.
fn print_toml_table(table: &toml::Table, indent: usize) {
    let pad = " ".repeat(indent);
    for (key, value) in table {
        match value {
            toml::Value::Table(sub) => {
                println!("{pad}{key}:");
                print_toml_table(sub, indent + 2);
            },
            _ => {
                println!("{pad}{}: {}", key.bold(), value);
            },
        }
    }
}
