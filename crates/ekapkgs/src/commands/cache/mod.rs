use crate::cli::CacheCommand;
use crate::config::ClientConfig;

mod auth;
mod pull;
mod push;
mod status;

use auth::{cmd_add, cmd_auth, cmd_list, cmd_remove};
use pull::{cmd_pull, cmd_warm};
use push::{cmd_push, cmd_push_sources};
use status::{cmd_history, cmd_status};

/// Warn if a bearer token will be sent over plaintext HTTP.
fn warn_insecure_token(url: &str, token: Option<&str>) {
    if token.is_some()
        && !url.starts_with("https://")
        && !url.starts_with("http://localhost")
        && !url.starts_with("http://127.0.0.1")
        && !url.starts_with("http://[::1]")
    {
        tracing::warn!(
            "Sending bearer token over plaintext HTTP to {url}. Consider using HTTPS to protect \
             credentials."
        );
    }
}

fn require_cache<'a>(
    config: &'a ClientConfig,
    name: &str,
) -> color_eyre::Result<&'a crate::config::CacheConfig> {
    config.resolve_cache(name).ok_or_else(|| {
        color_eyre::eyre::eyre!(
            "cache {name:?} not found — add it with: ekapkgs cache add {name} <url>"
        )
    })
}

/// Resolve cache URL and token for push/pull operations.
///
/// Checks config first, then falls back to `EKAPKGS_CACHE_URL` env var
/// (useful for systemd post-build hooks that don't have a user config).
fn resolve_cache_for_action(
    config: &ClientConfig,
    name: Option<&str>,
) -> color_eyre::Result<(String, Option<String>)> {
    // Explicit cache name/URL provided.
    if let Some(name) = name {
        if let Some(cache) = config.resolve_cache(name) {
            let token = config.push_token(&cache.url);
            return Ok((cache.url.clone(), token));
        }
        // Treat as a raw URL if not a registered name.
        if name.contains("://") {
            let token = config.push_token(name);
            return Ok((name.to_owned(), token));
        }
        return Err(color_eyre::eyre::eyre!(
            "cache {name:?} not found — add it with: ekapkgs cache add {name} <url>"
        ));
    }

    // No cache specified — try env var, then primary cache.
    if let Ok(url) = std::env::var("EKAPKGS_CACHE_URL") {
        if !url.is_empty() {
            let token = config.push_token(&url);
            return Ok((url, token));
        }
    }

    if let Some(cache) = config.primary_cache() {
        let token = config.push_token(&cache.url);
        return Ok((cache.url.clone(), token));
    }

    Err(color_eyre::eyre::eyre!(
        "no cache configured — use --cache, set EKAPKGS_CACHE_URL, or run: ekapkgs cache add \
         <name> <url>"
    ))
}
pub fn execute(command: CacheCommand) -> color_eyre::Result<()> {
    match command {
        CacheCommand::Add { name, url } => cmd_add(&name, &url),
        CacheCommand::Remove { name } => cmd_remove(&name),
        CacheCommand::List => cmd_list(),
        CacheCommand::Push {
            paths,
            cache,
            sources_only,
        } => {
            if sources_only {
                cmd_push_sources(&paths, cache.as_deref())
            } else {
                cmd_push(&paths, cache.as_deref())
            }
        },
        CacheCommand::Pull { paths, cache } => cmd_pull(&paths, cache.as_deref()),
        CacheCommand::Warm {
            installable,
            from_flake_lock_diff,
            old,
            new,
            cache,
        } => cmd_warm(
            &installable,
            from_flake_lock_diff.as_deref(),
            old.as_deref(),
            new.as_deref(),
            cache.as_deref(),
        ),
        CacheCommand::Status { cache } => cmd_status(cache.as_deref()),
        CacheCommand::History { output, cache } => cmd_history(&output, cache.as_deref()),
        CacheCommand::Auth { command } => cmd_auth(command),
    }
}
