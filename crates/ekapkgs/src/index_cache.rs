//! Locations and loaders for the cached search/soname indexes in
//! `~/.cache/ekapkgs/indexes/`.

use std::path::PathBuf;

use rusqlite::Connection;

/// Path to the search database.
pub(crate) fn db_path() -> color_eyre::Result<PathBuf> {
    Ok(crate::dirs::index_cache_dir()?.join("search.db"))
}

/// Open the search database, returning `None` if it doesn't exist.
pub(crate) fn open_db() -> color_eyre::Result<Option<Connection>> {
    let path = db_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open(&path)?;
    Ok(Some(conn))
}

// ---------------------------------------------------------------------------
// JSON index helpers (kept for sonames, which remain json.zst)
// ---------------------------------------------------------------------------

pub(crate) fn index_path(name: &str) -> color_eyre::Result<PathBuf> {
    Ok(crate::dirs::index_cache_dir()?.join(format!("{name}.json.zst")))
}

pub(crate) fn read_index(name: &str) -> color_eyre::Result<Option<Vec<u8>>> {
    let path = index_path(name)?;
    if !path.exists() {
        return Ok(None);
    }
    let compressed = std::fs::read(&path)?;
    Ok(Some(zstd::decode_all(compressed.as_slice())?))
}

pub(crate) fn try_download_index(base_url: &str, name: &str) -> color_eyre::Result<Vec<u8>> {
    let url = format!("{base_url}/{name}.json.zst");
    let spinner = ekapkgs_ui::progress::spinner(&format!("Downloading {name} index..."));
    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(async {
        let resp = reqwest::Client::new().get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(color_eyre::eyre::eyre!("HTTP {} for {url}", resp.status()));
        }
        let bytes = resp.bytes().await?;
        Ok(bytes.to_vec())
    });
    spinner.finish_and_clear();

    let compressed = result?;
    let dir = crate::dirs::index_cache_dir()?;
    let path = dir.join(format!("{name}.json.zst"));
    std::fs::write(&path, &compressed)?;

    Ok(zstd::decode_all(compressed.as_slice())?)
}
