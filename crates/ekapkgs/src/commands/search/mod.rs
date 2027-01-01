use rusqlite::Connection;

use crate::cli::SearchCommand;

mod files;
mod options;
mod packages;

use files::cmd_files;
use options::{cmd_options, generate_option_entries, insert_options};
use packages::{cmd_packages, generate_package_entries, insert_packages};

use crate::index_cache::{db_path, open_db};

pub fn execute(command: SearchCommand) -> color_eyre::Result<()> {
    match command {
        SearchCommand::Packages {
            query,
            flake,
            json,
            names_only,
            limit,
        } => cmd_packages(&query, &flake, json, names_only, limit),
        SearchCommand::Options {
            query,
            flake,
            json,
            limit,
        } => cmd_options(&query, &flake, json, limit),
        SearchCommand::Files {
            query,
            json,
            names_only,
            limit,
        } => cmd_files(&query, json, names_only, limit),
        SearchCommand::Update { flake, remote } => cmd_update(&flake, remote.as_deref()),
    }
}

// ---------------------------------------------------------------------------
// Index cache infrastructure
// ---------------------------------------------------------------------------

/// Open the search database, creating it from nix if it doesn't exist.
fn open_or_generate_db(flake: &str) -> color_eyre::Result<Connection> {
    if let Some(conn) = open_db()? {
        return Ok(conn);
    }

    // Try downloading from configured index_url.
    if let Ok(config) = crate::config::ClientConfig::load() {
        if let Some(url) = &config.defaults.index_url {
            if try_download_db(url).is_ok() {
                if let Some(conn) = open_db()? {
                    return Ok(conn);
                }
            }
        }
    }

    // Generate locally.
    let path = db_path()?;
    generate_local_db(&path, flake)?;
    let conn = Connection::open(&path)?;
    Ok(conn)
}

/// Download `search.db.zst` from a remote URL, decompress, and save.
fn try_download_db(base_url: &str) -> color_eyre::Result<()> {
    let url = format!("{base_url}/search.db.zst");
    let spinner = ekapkgs_ui::progress::spinner("Downloading search index...");
    let rt = tokio::runtime::Runtime::new()?;
    let compressed = rt.block_on(async {
        let resp = reqwest::Client::new().get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(color_eyre::eyre::eyre!("HTTP {} for {url}", resp.status()));
        }
        let bytes = resp.bytes().await?;
        Ok(bytes.to_vec())
    })?;
    spinner.finish_and_clear();

    let data = zstd::decode_all(compressed.as_slice())?;

    let path = db_path()?;
    std::fs::write(&path, &data)?;
    tracing::info!(
        "Downloaded search index to {} ({} bytes)",
        path.display(),
        data.len()
    );
    Ok(())
}

/// Generate a local search.db by running `nix search` and `nix eval`.
fn generate_local_db(path: &std::path::Path, flake: &str) -> color_eyre::Result<()> {
    let conn = Connection::open(path)?;

    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA locking_mode = EXCLUSIVE;
         PRAGMA page_size = 4096;",
    )?;

    create_schema(&conn)?;

    // Generate package entries.
    let spinner = ekapkgs_ui::progress::spinner("Generating package index...");
    let packages = generate_package_entries(flake);
    spinner.finish_and_clear();
    match packages {
        Ok(entries) => {
            println!("Package index: {} entries", entries.len());
            insert_packages(&conn, &entries)?;
        },
        Err(e) => tracing::warn!("Failed to generate package index: {e}"),
    }

    // Generate option entries.
    let spinner = ekapkgs_ui::progress::spinner("Generating option index...");
    let options = generate_option_entries(flake);
    spinner.finish_and_clear();
    match options {
        Ok(entries) => {
            println!("Option index: {} entries", entries.len());
            insert_options(&conn, &entries)?;
        },
        Err(e) => tracing::warn!("Failed to generate option index: {e}"),
    }

    // Optimize FTS indexes.
    conn.execute_batch(
        "INSERT INTO packages_fts(packages_fts) VALUES('optimize');
         INSERT INTO files_fts(files_fts) VALUES('optimize');",
    )?;
    conn.execute_batch("VACUUM;")?;

    println!("Index saved to {}", path.display());
    Ok(())
}

/// Create the SQLite schema (matches eka-ci's search_index crate).
fn create_schema(conn: &Connection) -> color_eyre::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS packages (
            attr         TEXT PRIMARY KEY,
            pname        TEXT NOT NULL,
            version      TEXT NOT NULL,
            description  TEXT,
            outputs      TEXT,
            main_program TEXT
        );

        CREATE TABLE IF NOT EXISTS files (
            file    TEXT NOT NULL,
            package TEXT NOT NULL,
            output  TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_files_file    ON files(file);
        CREATE INDEX IF NOT EXISTS idx_files_package ON files(package);

        CREATE TABLE IF NOT EXISTS options (
            name         TEXT PRIMARY KEY,
            description  TEXT,
            type         TEXT,
            default_val  TEXT,
            example      TEXT,
            declarations TEXT,
            read_only    INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS metadata (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS packages_fts USING fts5(
            attr, pname, description,
            content='packages',
            content_rowid='rowid'
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
            file, package,
            content='files',
            content_rowid='rowid'
        );",
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Update command
// ---------------------------------------------------------------------------

fn cmd_update(flake: &str, remote: Option<&str>) -> color_eyre::Result<()> {
    let remote_url = remote.map(ToOwned::to_owned).or_else(|| {
        crate::config::ClientConfig::load()
            .ok()
            .and_then(|c| c.defaults.index_url)
    });
    if let Some(url) = &remote_url {
        return download_db(url);
    }

    // Generate locally.
    let path = db_path()?;
    // Remove existing DB so we start fresh.
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    generate_local_db(&path, flake)?;
    Ok(())
}

fn download_db(base_url: &str) -> color_eyre::Result<()> {
    try_download_db(base_url)?;
    let path = db_path()?;
    let meta = std::fs::metadata(&path)?;
    println!(
        "Downloaded search index ({:.1} MiB) to {}",
        meta.len() as f64 / 1_048_576.0,
        path.display()
    );
    Ok(())
}
