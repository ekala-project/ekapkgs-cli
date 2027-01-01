//! `env services`: per-project services run by process-compose.

use std::path::Path;

use yansi::Paint;

use crate::cli::EnvServicesCommand;
use crate::env_manifest::{EnvServiceEntry, EnvServices, check_out_of_tree, resolve_env_root};

/// Discover services from the active dev shell's process-compose.
pub(super) fn discover_env_services() -> Vec<serde_json::Value> {
    pc_status(None)
}

/// The processes `pc status -o json` reports, for the process-compose
/// config `pc_file` (or process-compose's default), or none when `pc`
/// fails or is missing.
pub(crate) fn pc_status(pc_file: Option<&std::path::Path>) -> Vec<serde_json::Value> {
    let mut cmd = std::process::Command::new("pc");
    if let Some(file) = pc_file {
        cmd.arg("-f").arg(file);
    }
    let output = cmd
        .args(["status", "-o", "json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();

    match output {
        Ok(out) if out.status.success() => {
            serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout).unwrap_or_default()
        },
        _ => Vec::new(),
    }
}

/// The shadow-directory process-compose config of the current project's
/// env services, if there is one.
pub(crate) fn env_process_compose_file() -> Option<std::path::PathBuf> {
    let env_root = resolve_env_root().ok()?;
    EnvServices::process_compose_path(&env_root)
        .ok()
        .filter(|path| path.exists())
}

pub(super) fn cmd_services(command: EnvServicesCommand) -> color_eyre::Result<()> {
    match command {
        EnvServicesCommand::Add {
            service,
            template,
            sets,
        } => cmd_services_add(&service, template.as_deref(), &sets),
        EnvServicesCommand::Remove { services } => cmd_services_remove(&services),
        EnvServicesCommand::List { json } => cmd_services_list(json),
        EnvServicesCommand::Status { json } => cmd_services_status(json),
        EnvServicesCommand::Restart { services } => cmd_services_restart(&services),
    }
}

fn cmd_services_add(
    service: &str,
    template_name: Option<&str>,
    sets: &[String],
) -> color_eyre::Result<()> {
    let env_root = resolve_env_root()?;

    // Warn if this shadow dir was created for a different path (out-of-tree).
    if let Some(original) = check_out_of_tree(&env_root) {
        tracing::warn!(
            "This project was previously tracked at {original} — service state may diverge"
        );
    }

    let mut manifest = EnvServices::load(&env_root)?;

    if manifest.services.iter().any(|s| s.name == service) {
        return Err(color_eyre::eyre::eyre!(
            "Service '{service}' already exists"
        ));
    }

    let mut entry = EnvServiceEntry {
        name: service.to_owned(),
        command: String::new(),
        args: String::new(),
        description: String::new(),
        port: None,
        working_dir: None,
        health_check: None,
        stop_signal: None,
    };

    // Apply template defaults.
    if let Some(tmpl_name) = template_name {
        let tmpl = crate::service_templates::find_template(tmpl_name).ok_or_else(|| {
            let available = crate::service_templates::template_names().join(", ");
            color_eyre::eyre::eyre!("Unknown template '{tmpl_name}'. Available: {available}")
        })?;
        entry.command = tmpl.command.to_owned();
        entry.args = tmpl.args.to_owned();
        entry.description = tmpl.description.to_owned();
        entry.port = Some(tmpl.port);
        entry.health_check = tmpl.health_check.map(str::to_owned);
        entry.stop_signal = Some(tmpl.stop_signal.to_owned());
        // Use $PROJECT_ROOT for data — expanded at YAML generation time.
        entry.working_dir = Some(format!("$PROJECT_ROOT/.dev/data/{}", tmpl.data_dir));
    }

    // Apply --set overrides.
    for kv in sets {
        let (key, value) = kv.split_once('=').ok_or_else(|| {
            color_eyre::eyre::eyre!("Invalid --set format '{kv}': expected KEY=VALUE")
        })?;
        match key {
            "command" => entry.command = value.to_owned(),
            "args" => entry.args = value.to_owned(),
            "description" => entry.description = value.to_owned(),
            "port" => {
                entry.port = Some(
                    value
                        .parse()
                        .map_err(|_| color_eyre::eyre::eyre!("Invalid port: {value}"))?,
                );
            },
            "working_dir" => entry.working_dir = Some(value.to_owned()),
            _ => {
                return Err(color_eyre::eyre::eyre!(
                    "Unknown service key '{key}'. Valid: command, args, description, port, \
                     working_dir"
                ));
            },
        }
    }

    if entry.command.is_empty() {
        return Err(color_eyre::eyre::eyre!(
            "Service command is required. Use --template or --set command=<cmd>"
        ));
    }

    // Check for port conflicts with existing env services and system listeners.
    if let Some(port) = entry.port {
        for existing in &manifest.services {
            if existing.port == Some(port) {
                tracing::warn!(
                    "Port {port} conflicts with existing service '{}'",
                    existing.name
                );
            }
        }
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
            tracing::warn!("Port {port} is already in use by another process");
        }
    }

    manifest.add(entry);
    manifest.save(&env_root)?;

    // Generate process-compose config in the shadow directory.
    let pc_path = manifest.write_process_compose(&env_root)?;

    println!("Added service {service}");
    println!("  {}", format!("Config: {}", pc_path.display()).dim());
    println!(
        "  {}",
        format!("Start: pc -f {} up", pc_path.display()).dim()
    );

    Ok(())
}

fn cmd_services_remove(services: &[String]) -> color_eyre::Result<()> {
    let env_root = resolve_env_root()?;
    let mut manifest = EnvServices::load(&env_root)?;
    let mut removed = 0u32;

    for name in services {
        if manifest.remove(name) {
            removed += 1;
        } else {
            tracing::warn!("{name} is not in the services manifest");
        }
    }

    manifest.save(&env_root)?;

    if removed > 0 {
        if manifest.services.is_empty() {
            let pc_path = EnvServices::process_compose_path(&env_root)?;
            if pc_path.exists() {
                let _ = std::fs::remove_file(&pc_path);
            }
        } else {
            manifest.write_process_compose(&env_root)?;
        }

        println!("Removed {removed} service(s)");
    }

    Ok(())
}

fn cmd_services_list(json_output: bool) -> color_eyre::Result<()> {
    let env_root = resolve_env_root()?;
    let manifest = EnvServices::load(&env_root)?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&manifest.services)?);
        return Ok(());
    }

    if manifest.services.is_empty() {
        println!("No services in this environment.");
        println!("{}", "Use `ekapkgs env services add` to add one.".dim());
        return Ok(());
    }

    println!(
        "{:<24} {:<8} {}",
        "SERVICE".bold(),
        "PORT".bold(),
        "COMMAND".bold()
    );
    for svc in &manifest.services {
        let port_str = svc.port.map_or("-".to_owned(), |p| p.to_string());
        let cmd = if svc.args.is_empty() {
            svc.command.clone()
        } else {
            format!("{} {}", svc.command, svc.args)
        };
        // Truncate long commands.
        let cmd_display = if cmd.len() > 50 {
            format!("{}...", &cmd[..47])
        } else {
            cmd
        };
        println!("{:<24} {port_str:<8} {cmd_display}", svc.name);
    }
    println!("\n{} service(s)", manifest.services.len());

    Ok(())
}

fn cmd_services_status(json_output: bool) -> color_eyre::Result<()> {
    let env_root = resolve_env_root()?;
    let pc_path = EnvServices::process_compose_path(&env_root)?;

    if !pc_path.exists() {
        println!("No services configured.");
        println!("{}", "Use `ekapkgs env services add` to add one.".dim());
        return Ok(());
    }

    // Delegate to process-compose status with our config file.
    let output = std::process::Command::new("pc")
        .arg("-f")
        .arg(&pc_path)
        .arg("status")
        .arg("-o")
        .arg(if json_output { "json" } else { "table" })
        .status();

    match output {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => {
            println!("No process-compose services running.");
            println!(
                "  {}",
                format!("Start: pc -f {} up", pc_path.display()).dim()
            );
            Ok(())
        },
        Err(_) => {
            println!("process-compose (pc) not found.");
            println!(
                "{}",
                "Install it or use `ekapkgs home services` for systemd-managed services.".dim()
            );
            Ok(())
        },
    }
}

fn cmd_services_restart(services: &[String]) -> color_eyre::Result<()> {
    let env_root = resolve_env_root()?;
    let pc_path = EnvServices::process_compose_path(&env_root)?;

    for name in services {
        tracing::info!("Restarting {name}...");
        let status = std::process::Command::new("pc")
            .arg("-f")
            .arg(&pc_path)
            .arg("restart")
            .arg(name)
            .status();

        match status {
            Ok(s) if s.success() => println!("Restarted {}", name.bold()),
            Ok(_) => tracing::warn!("Failed to restart {name}"),
            Err(e) => tracing::warn!("Failed to restart {name}: {e}"),
        }
    }
    Ok(())
}

impl EnvServices {
    /// Generate a process-compose YAML config from the services.
    pub fn to_process_compose_yaml(&self, env_root: &Path) -> String {
        let root_str = env_root.to_string_lossy();
        let mut lines = Vec::new();
        lines.push("version: \"0.5\"".to_owned());
        lines.push("processes:".to_owned());
        for svc in &self.services {
            lines.push(format!("  {}:", svc.name));
            let cmd = if svc.args.is_empty() {
                svc.command.clone()
            } else {
                format!("{} {}", svc.command, svc.args)
            };
            // Expand $PROJECT_ROOT so paths are relative to the git root.
            let cmd = cmd.replace("$PROJECT_ROOT", &root_str);
            lines.push(format!("    command: \"{}\"", cmd.replace('"', "\\\"")));
            let working_dir = svc
                .working_dir
                .as_deref()
                .unwrap_or(&root_str)
                .replace("$PROJECT_ROOT", &root_str);
            lines.push(format!("    working_dir: \"{}\"", working_dir));
            lines.push("    restart: on_failure".to_owned());
            if let Some(ref hc) = svc.health_check {
                let hc = hc.replace("$PROJECT_ROOT", &root_str);
                lines.push("    readiness_probe:".to_owned());
                lines.push(format!(
                    "      exec:
        command: \"{}\"",
                    hc.replace('"', "\\\"")
                ));
                lines.push("      initial_delay_seconds: 2".to_owned());
                lines.push("      period_seconds: 5".to_owned());
            }
            if let Some(ref sig) = svc.stop_signal {
                // Map signal names to numeric values for process-compose.
                let sig_num = match sig.as_str() {
                    "SIGTERM" => "15",
                    "SIGINT" => "2",
                    "SIGQUIT" => "3",
                    "SIGHUP" => "1",
                    "SIGKILL" => "9",
                    other => other,
                };
                lines.push("    shutdown:".to_owned());
                lines.push(format!("      signal: {sig_num}"));
            }
        }
        lines.join("\n")
    }
}
