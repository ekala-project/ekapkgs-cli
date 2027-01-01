use yansi::Paint;

use crate::cli::StatusCommand;
use crate::config::TomlFile;
use crate::env_manifest::ENV_MANIFEST_NAME;
use crate::manifest::HomeServices;

pub fn execute(command: &StatusCommand) -> color_eyre::Result<()> {
    match command {
        StatusCommand::Services { json } => cmd_services(*json),
    }
}

/// A unified service entry with scope information.
#[derive(serde::Serialize)]
struct UnifiedService {
    scope: String,
    name: String,
    status: String,
    port: Option<u16>,
    source: String,
}

fn cmd_services(json_output: bool) -> color_eyre::Result<()> {
    let mut services: Vec<UnifiedService> = Vec::new();

    // 1. Home services (from home-services.toml + systemd).
    if let Ok(manifest) = HomeServices::load() {
        for entry in &manifest.services {
            if !entry.enable {
                continue;
            }
            let status = crate::systemd_user::service_status(&entry.name);
            let port = super::home::extract_ports(&entry.config).first().copied();
            services.push(UnifiedService {
                scope: "home".to_owned(),
                name: entry.name.clone(),
                status: status.active_state,
                port,
                source: "ekapkgs home services".to_owned(),
            });
        }
    }

    // 2. Env services (check $EKAPKGS_ENV for active dev shell with process-compose).
    if let Ok(env_dir) = std::env::var("EKAPKGS_ENV") {
        let env_path = std::path::Path::new(&env_dir);
        let manifest_path = env_path.join(ENV_MANIFEST_NAME);
        // Env services run under process-compose with the config that
        // `ekapkgs env services` writes to the project's shadow directory.
        let pc_file = manifest_path
            .exists()
            .then(super::env::services::env_process_compose_file)
            .flatten();
        if let Some(pc_file) = pc_file {
            for proc in super::env::services::pc_status(Some(&pc_file)) {
                let name = proc["name"].as_str().unwrap_or("unknown");
                let status = proc["status"].as_str().unwrap_or("unknown");
                services.push(UnifiedService {
                    scope: format!(
                        "env:{}",
                        env_path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    name: name.to_owned(),
                    status: status.to_owned(),
                    port: None,
                    source: manifest_path.to_string_lossy().into_owned(),
                });
            }
        }
    }

    if json_output {
        println!("{}", serde_json::to_string_pretty(&services)?);
        return Ok(());
    }

    if services.is_empty() {
        println!("No managed services found.");
        println!("{}", "Use `ekapkgs home services add` to add one.".dim());
        return Ok(());
    }

    println!(
        "{:<12} {:<24} {:<12} {:<8} {}",
        "SCOPE".bold(),
        "SERVICE".bold(),
        "STATUS".bold(),
        "PORT".bold(),
        "SOURCE".bold()
    );
    for svc in &services {
        let port_str = svc.port.map_or_else(|| "-".to_owned(), |p| p.to_string());
        println!(
            "{:<12} {:<24} {:<12} {port_str:<8} {}",
            svc.scope, svc.name, svc.status, svc.source
        );
    }

    Ok(())
}
