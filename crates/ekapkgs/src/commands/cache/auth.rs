use super::require_cache;
use crate::cli::AuthCommand;
use crate::config::ClientConfig;

// --- cache management ---

pub(super) fn cmd_add(name: &str, url: &str) -> color_eyre::Result<()> {
    let mut config = ClientConfig::load()?;

    if config.resolve_cache(name).is_some() {
        return Err(color_eyre::eyre::eyre!("cache {name:?} already exists"));
    }

    let base = url.trim_end_matches('/');

    // Try to discover the public signing key from the server.
    let trusted_key = match fetch_public_key(base) {
        Ok(key) => {
            tracing::info!("Discovered public key: {key}");
            Some(key)
        },
        Err(e) => {
            tracing::debug!("Could not discover public key: {e}");
            None
        },
    };

    config.caches.push(crate::config::CacheConfig {
        name: name.to_owned(),
        url: base.to_owned(),
        trusted_key,
        trust_root: None,
        token: None,
        priority: 10,
        protocol: crate::config::CacheProtocol::Auto,
    });

    config.save()?;
    tracing::info!("Cache {name:?} added ({base})");
    Ok(())
}

/// Fetch the public signing key from a cache server's API.
fn fetch_public_key(base_url: &str) -> color_eyre::Result<String> {
    let url = format!("{base_url}/api/v1/cache-info");
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let resp = reqwest::Client::new().get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(color_eyre::eyre::eyre!(
                "cache-info returned {}",
                resp.status()
            ));
        }
        let body: serde_json::Value = resp.json().await?;
        body.get("public_key")
            .and_then(|k| k.as_str())
            .map(str::to_owned)
            .ok_or_else(|| color_eyre::eyre::eyre!("no public_key in response"))
    })
}

pub(super) fn cmd_remove(name: &str) -> color_eyre::Result<()> {
    let mut config = ClientConfig::load()?;
    let before = config.caches.len();
    config.caches.retain(|c| c.name != name);
    if config.caches.len() == before {
        tracing::info!("No cache found for {name:?}");
    } else {
        config.save()?;
        tracing::info!("Cache {name:?} removed");
    }
    Ok(())
}

pub(super) fn cmd_list() -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    if config.caches.is_empty() {
        tracing::info!("No caches configured");
        return Ok(());
    }

    for cache in &config.caches {
        let auth_status = if cache.token.is_some() {
            "authenticated"
        } else {
            "no token"
        };
        let protocol = format!("{:?}", cache.protocol).to_lowercase();
        tracing::info!(
            "{} → {} (priority={}, protocol={}, {})",
            cache.name,
            cache.url,
            cache.priority,
            protocol,
            auth_status,
        );
    }

    Ok(())
}

// --- auth ---

pub(super) fn cmd_auth(command: AuthCommand) -> color_eyre::Result<()> {
    match command {
        AuthCommand::Login { cache, token } => {
            let mut config = ClientConfig::load()?;
            let entry = config.resolve_cache_mut(&cache).ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "cache {cache:?} not found — add it with: ekapkgs cache add {cache} <url>"
                )
            })?;
            entry.token = Some(token);
            config.save()?;
            tracing::info!("Token saved for {cache}");
            Ok(())
        },

        AuthCommand::Logout { cache } => {
            let mut config = ClientConfig::load()?;
            if let Some(entry) = config.resolve_cache_mut(&cache) {
                entry.token = None;
                config.save()?;
                tracing::info!("Token removed for {cache}");
            } else {
                tracing::info!("No cache found for {cache:?}");
            }
            Ok(())
        },

        AuthCommand::Status => cmd_list(),

        AuthCommand::Token {
            cache,
            admin_token,
            name,
        } => {
            let config = ClientConfig::load()?;
            let cache_entry = require_cache(&config, &cache)?;
            let cache_url = cache_entry.url.clone();

            let name = name.unwrap_or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unnamed".to_owned())
            });

            let rt = tokio::runtime::Runtime::new()?;
            let token_value =
                rt.block_on(async { mint_token_http(&cache_url, &admin_token, &name).await })?;

            let mut config = ClientConfig::load()?;
            let entry = config
                .resolve_cache_mut(&cache)
                .ok_or_else(|| color_eyre::eyre::eyre!("cache {cache:?} not found"))?;
            entry.token = Some(token_value.clone());
            config.save()?;
            tracing::info!("Token minted and saved for {cache}");
            Ok(())
        },
    }
}

async fn mint_token_http(
    cache_url: &str,
    admin_token: &str,
    name: &str,
) -> color_eyre::Result<String> {
    let url = format!("{}/api/v1/tokens", cache_url.trim_end_matches('/'));
    let body = serde_json::json!({ "name": name });

    let resp = reqwest::Client::new()
        .post(&url)
        .bearer_auth(admin_token)
        .json(&body)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(color_eyre::eyre::eyre!("server error: {status} {text}"));
    }

    let parsed: serde_json::Value = resp.json().await?;
    parsed
        .get("token")
        .and_then(|t| t.as_str())
        .map(str::to_owned)
        .ok_or_else(|| color_eyre::eyre::eyre!("no token in server response"))
}
