use rusqlite::Connection;
use yansi::Paint;

use super::try_download_db;
use crate::index_cache::open_db;

// ---------------------------------------------------------------------------
// File search
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize, serde::Serialize)]
struct FileSearchEntry {
    file: String,
    package: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<String>,
}

fn print_file_results(
    results: &[FileSearchEntry],
    query: &str,
    json_output: bool,
    names_only: bool,
) -> color_eyre::Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(results)?);
    } else if names_only {
        for entry in results {
            println!("{}", entry.package);
        }
    } else if results.is_empty() {
        println!("No files matching '{query}'.");
    } else {
        for entry in results {
            let pkg_info = if let Some(out) = &entry.output {
                format!("{}.{out}", entry.package)
            } else {
                entry.package.clone()
            };
            println!("{}  {}", entry.file, format!("({pkg_info})").dim());
        }
        println!();
        println!("{} result(s)", results.len());
    }
    Ok(())
}

/// Files whose path contains `query` (case-insensitively), at most `limit`.
fn query_files(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> color_eyre::Result<Vec<FileSearchEntry>> {
    let like_pattern = format!("%{}%", query.to_lowercase());
    let mut stmt =
        conn.prepare("SELECT file, package, output FROM files WHERE LOWER(file) LIKE ?1 LIMIT ?2")?;
    let results = stmt
        .query_map(rusqlite::params![like_pattern, limit as i64], |row| {
            Ok(FileSearchEntry {
                file: row.get(0)?,
                package: row.get(1)?,
                output: row.get::<_, Option<String>>(2)?,
            })
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(results)
}

pub(super) fn cmd_files(
    query: &str,
    json_output: bool,
    names_only: bool,
    limit: usize,
) -> color_eyre::Result<()> {
    // Try SQLite database first.
    if let Some(conn) = open_db()? {
        let has_files: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM files LIMIT 1)", [], |row| {
                row.get(0)
            })
            .unwrap_or(false);

        if has_files {
            let results = query_files(&conn, query, limit)?;
            return print_file_results(&results, query, json_output, names_only);
        }
    }

    // Try downloading database from remote if configured.
    if let Ok(config) = crate::config::ClientConfig::load() {
        if let Some(url) = &config.defaults.index_url {
            if try_download_db(url).is_ok() {
                if let Some(conn) = open_db()? {
                    let results = query_files(&conn, query, limit)?;
                    return print_file_results(&results, query, json_output, names_only);
                }
            }
        }
    }

    // Fallback: try nix-locate.
    if let Ok(results) = search_via_nix_locate(query, limit) {
        return print_file_results(&results, query, json_output, names_only);
    }

    Err(color_eyre::eyre::eyre!(
        "No file index available. Run `ekapkgs search update` or install nix-index (`nix-locate`)."
    ))
}

fn search_via_nix_locate(query: &str, limit: usize) -> color_eyre::Result<Vec<FileSearchEntry>> {
    let output = std::process::Command::new("nix-locate")
        .arg("--top-level")
        .arg("--minimal")
        .arg("--whole-name")
        .arg(query)
        .output();

    let output = match output {
        Ok(o) if o.status.success() && !o.stdout.is_empty() => o,
        _ => {
            let o = std::process::Command::new("nix-locate")
                .arg("--top-level")
                .arg("--minimal")
                .arg(query)
                .output()
                .map_err(|e| color_eyre::eyre::eyre!("nix-locate not found: {e}"))?;
            if !o.status.success() {
                return Err(color_eyre::eyre::eyre!("nix-locate failed"));
            }
            o
        },
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let results: Vec<FileSearchEntry> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(limit)
        .map(|line| {
            let (package, output) = match line.rsplit_once('.') {
                Some((attr, out)) => (attr.to_owned(), Some(out.to_owned())),
                None => (line.to_owned(), None),
            };
            FileSearchEntry {
                file: query.to_owned(),
                package,
                output,
            }
        })
        .collect();

    Ok(results)
}
