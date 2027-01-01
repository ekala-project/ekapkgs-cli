use ekapkgs_nix::NixCommand;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use rusqlite::Connection;
use yansi::Paint;

use super::open_or_generate_db;

// ---------------------------------------------------------------------------
// Package search
// ---------------------------------------------------------------------------

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(super) struct PackageSearchEntry {
    attr: String,
    pname: String,
    version: String,
    description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    main_program: Option<String>,
}

/// Load a PackageSearchEntry from a SQLite row.
fn row_to_package(row: &rusqlite::Row<'_>) -> rusqlite::Result<PackageSearchEntry> {
    let outputs_json: Option<String> = row.get(4)?;
    let outputs: Vec<String> = outputs_json
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    Ok(PackageSearchEntry {
        attr: row.get(0)?,
        pname: row.get(1)?,
        version: row.get(2)?,
        description: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        outputs,
        main_program: row.get(5)?,
    })
}

const PKG_SELECT: &str =
    "SELECT attr, pname, version, description, outputs, main_program FROM packages";

fn query_all_packages(conn: &Connection) -> color_eyre::Result<Vec<PackageSearchEntry>> {
    let mut stmt = conn.prepare(&format!("{PKG_SELECT} ORDER BY pname"))?;
    let entries = stmt
        .query_map([], row_to_package)?
        .filter_map(Result::ok)
        .collect();
    Ok(entries)
}

fn query_packages_matching(
    conn: &Connection,
    query: &str,
) -> color_eyre::Result<Vec<(u8, PackageSearchEntry)>> {
    let query_lower = query.to_lowercase();
    let like_pattern = format!("%{query_lower}%");

    let mut stmt = conn.prepare(&format!(
        "{PKG_SELECT} WHERE LOWER(pname) LIKE ?1 OR LOWER(attr) LIKE ?1 OR LOWER(description) \
         LIKE ?1"
    ))?;

    let entries: Vec<PackageSearchEntry> = stmt
        .query_map([&like_pattern], row_to_package)?
        .filter_map(Result::ok)
        .collect();

    let mut results: Vec<(u8, PackageSearchEntry)> = entries
        .into_iter()
        .map(|e| {
            let pname_lower = e.pname.to_lowercase();
            let attr_lower = e.attr.to_lowercase();
            let desc_lower = e.description.to_lowercase();
            let score = if pname_lower == query_lower {
                0
            } else if pname_lower.starts_with(&query_lower) {
                1
            } else if attr_lower.contains(&query_lower) || pname_lower.contains(&query_lower) {
                2
            } else if desc_lower.contains(&query_lower) {
                3
            } else {
                4
            };
            (score, e)
        })
        .collect();

    sort_by_score_then_pname(&mut results);
    Ok(results)
}

/// Sort search results by score, then package name, without cloning names.
fn sort_by_score_then_pname(results: &mut [(u8, PackageSearchEntry)]) {
    results.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.pname.cmp(&b.1.pname)));
}

pub(super) fn cmd_packages(
    query: &str,
    flake: &str,
    json_output: bool,
    names_only: bool,
    limit: usize,
) -> color_eyre::Result<()> {
    let conn = open_or_generate_db(flake)?;

    let effective_limit = if query.is_empty() { 0 } else { limit };

    let mut results: Vec<(u8, PackageSearchEntry)> = if query.is_empty() {
        query_all_packages(&conn)?
            .into_iter()
            .map(|e| (0u8, e))
            .collect()
    } else {
        query_packages_matching(&conn, query)?
    };

    // If substring matching found few results, add fuzzy matches as tier 4.
    if !query.is_empty() && results.len() < effective_limit.max(1) {
        let all_entries = query_all_packages(&conn)?;
        let fuzzy = fuzzy_match_entries(&all_entries, query, effective_limit);
        for (_, e) in fuzzy {
            if !results.iter().any(|(_, r)| r.attr == e.attr) {
                results.push((4, e.clone()));
            }
        }
    }

    sort_by_score_then_pname(&mut results);
    if effective_limit > 0 {
        results.truncate(effective_limit);
    }

    if json_output {
        let out: Vec<&PackageSearchEntry> = results.iter().map(|(_, e)| e).collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if names_only {
        for (_, entry) in &results {
            println!("{}", entry.attr);
        }
        return Ok(());
    }

    if results.is_empty() {
        println!("No packages matching '{query}'.");
        return Ok(());
    }

    for (_, entry) in &results {
        let attr_display = highlight_match(&entry.attr, query);
        let mut version_info = format!("({})", entry.version);
        if !entry.outputs.is_empty() && entry.outputs != ["out"] {
            version_info.push_str(&format!(" [{}]", entry.outputs.join(", ")));
        }
        println!(
            "{} {}",
            format!("* {attr_display}").bold(),
            version_info.dim()
        );
        if !entry.description.is_empty() {
            let desc_display = highlight_match(&entry.description, query);
            println!("  {desc_display}");
        }
    }
    println!();
    println!("{} result(s)", results.len());

    Ok(())
}

/// Fuzzy match package entries by pname using nucleo-matcher.
fn fuzzy_match_entries<'a>(
    entries: &'a [PackageSearchEntry],
    query: &str,
    max_results: usize,
) -> Vec<(u32, &'a PackageSearchEntry)> {
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);

    let mut scored: Vec<(u32, &PackageSearchEntry)> = entries
        .iter()
        .filter_map(|entry| {
            let mut buf = Vec::new();
            let haystack = Utf32Str::new(&entry.pname, &mut buf);
            let score = pattern.score(haystack, &mut matcher)?;
            Some((score, entry))
        })
        .collect();

    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.truncate(max_results);
    scored
}

/// Highlight the first occurrence of `query` (case-insensitive) in `text`.
fn highlight_match(text: &str, query: &str) -> String {
    if query.is_empty() {
        return text.to_owned();
    }
    let lower = text.to_lowercase();
    let query_lower = query.to_lowercase();
    if let Some(pos) = lower.find(&query_lower) {
        let before = &text[..pos];
        let matched = &text[pos..pos + query.len()];
        let after = &text[pos + query.len()..];
        format!("{before}{}{after}", matched.underline())
    } else {
        text.to_owned()
    }
}

// ---------------------------------------------------------------------------
// Local generation helpers
// ---------------------------------------------------------------------------

/// Raw shape of each entry returned by `nix search --json`.
#[derive(serde::Deserialize)]
struct NixSearchEntry {
    #[serde(default)]
    pname: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    description: String,
}

pub(super) fn generate_package_entries(flake: &str) -> color_eyre::Result<Vec<PackageSearchEntry>> {
    let output = NixCommand::new(&["search"])
        .arg(flake)
        .arg("--json")
        .arg("^")
        .output()?;
    let map: std::collections::HashMap<String, NixSearchEntry> =
        serde_json::from_slice(&output.stdout)?;
    let entries: Vec<PackageSearchEntry> = map
        .into_iter()
        .map(|(attr, entry)| PackageSearchEntry {
            attr,
            pname: entry.pname,
            version: entry.version,
            description: entry.description,
            outputs: Vec::new(),
            main_program: None,
        })
        .collect();
    Ok(entries)
}

pub(super) fn insert_packages(
    conn: &Connection,
    entries: &[PackageSearchEntry],
) -> color_eyre::Result<()> {
    let tx = conn.unchecked_transaction()?;
    insert_packages_in(&tx, entries)?;
    tx.commit()?;
    Ok(())
}

fn insert_packages_in(conn: &Connection, entries: &[PackageSearchEntry]) -> color_eyre::Result<()> {
    let mut stmt = conn.prepare(
        "INSERT OR REPLACE INTO packages (attr, pname, version, description, outputs, \
         main_program)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut fts_stmt = conn.prepare(
        "INSERT INTO packages_fts (rowid, attr, pname, description)
         VALUES (?1, ?2, ?3, ?4)",
    )?;

    for pkg in entries {
        let outputs = if pkg.outputs.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&pkg.outputs).unwrap_or_default())
        };
        let desc = if pkg.description.is_empty() {
            None
        } else {
            Some(&pkg.description)
        };

        let rowid = stmt.insert(rusqlite::params![
            pkg.attr,
            pkg.pname,
            pkg.version,
            desc,
            outputs,
            pkg.main_program,
        ])?;

        fts_stmt.execute(rusqlite::params![
            rowid,
            pkg.attr,
            pkg.pname,
            pkg.description,
        ])?;
    }
    Ok(())
}
